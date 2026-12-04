use crate::config::GrafanaConfig;
use crate::reconcile::instant;
use anyhow::{bail, Context, Result};
use ledger::telemetry::{Counter, TelemetryStore, WorkSegment};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::process::Command;
use std::sync::{Arc, Mutex};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

const FACTORY: &str = "armada";
const CONTRACT_VERSION: &str = "2.2";
/// The contract's review-bot lanes, `[grafana.reviewers]`' only values.
pub const BOT_LANES: [&str; 9] =
    ["reviewbot1_principal", "reviewbot1_lens", "reviewbot2_scout", "armada_lookout", "reviewbot3", "conductor_reviewer", "reviewbot4_review", "ci_ai_reviewer", "bot_other"];
/// The bot lanes `feedback_source` admits on Mimir; any other bot is `other`, every human `human`.
const FEEDBACK_SOURCES: [&str; 7] = ["reviewbot1_principal", "reviewbot1_lens", "reviewbot2_scout", "armada_lookout", "reviewbot3", "conductor_reviewer", "reviewbot4_review"];
const WINDOW: Duration = Duration::minutes(15);
const SETTLE: Duration = Duration::minutes(5);
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const REGIONS: [&str; 4] = ["us.", "eu.", "ap.", "global."];
const LIVE_HORIZON: Duration = Duration::hours(24);
const BATCH: usize = 200;
const POST_TIMEOUT_SECS: u64 = 30;
const UNSENT_WARN: Duration = Duration::minutes(15);
const CSV_COLUMNS: [&str; 60] = [
    "repo", "iid", "segment_id", "source_user", "category", "reviewer_lane", "provider", "model", "effort", "started_at",
    "finished_at", "input_tokens", "cached_tokens", "output_tokens", "cost_usd", "turns", "repair_deliveries", "agent_role",
    "session_id", "head_sha", "attribution", "cost_basis", "schema_version", "factory", "ticket_key", "epic_key",
    "cache_read_tokens", "cache_write_tokens", "reasoning_tokens", "outcome",
    "contract_version", "round_outcome", "round_class", "wasted_cost_usd", "waste_reason", "failure_class", "attempt_number",
    "is_retry", "trigger_source", "published", "fast_mode_cost_usd", "cache_rebuild_cost_usd", "rejected_tool_cost_usd",
    "compaction_cost_usd", "failed_compaction_cost_usd", "compactions", "tool_calls", "tool_failures", "api_retries", "api_errors",
    "findings_must_fix", "findings_should_fix", "findings_nit", "findings_held", "dispositions_fixed", "dispositions_already_satisfied",
    "dispositions_refuted", "dispositions_declined", "dispositions_blocked", "dispositions_deferred",
];
const DURATION_BOUNDS: [f64; 8] = [15.0, 60.0, 180.0, 600.0, 1800.0, 3600.0, 7200.0, 14400.0];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentWorkSegment {
    pub schema_version: u8,
    pub contract_version: &'static str,
    pub factory: &'static str,
    pub source_user: String,
    pub repo: String,
    pub segment_id: String,
    pub session_id: String,
    pub iid: Option<i64>,
    pub ticket_key: Option<String>,
    pub epic_key: Option<String>,
    pub head_sha: String,
    pub category: &'static str,
    pub agent_role: String,
    pub reviewer_lane: &'static str,
    pub provider: &'static str,
    pub model: String,
    pub effort: String,
    pub started_at: String,
    pub finished_at: String,
    pub input_tokens: i64,
    pub cached_tokens: i64,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_usd: f64,
    pub turns: i64,
    pub repair_deliveries: i64,
    pub outcome: &'static str,
    pub attribution: &'static str,
    pub cost_basis: &'static str,
    pub round_outcome: &'static str,
    pub round_class: &'static str,
    pub wasted_cost_usd: f64,
    pub waste_reason: &'static str,
    pub failure_class: &'static str,
    pub attempt_number: i64,
    pub is_retry: bool,
    pub trigger_source: &'static str,
    pub published: Option<bool>,
    pub fast_mode_cost_usd: f64,
    pub cache_rebuild_cost_usd: f64,
    pub rejected_tool_cost_usd: f64,
    pub compaction_cost_usd: f64,
    pub failed_compaction_cost_usd: f64,
    pub compactions: i64,
    pub tool_calls: i64,
    pub tool_failures: i64,
    pub api_retries: i64,
    pub api_errors: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings_must_fix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings_should_fix: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings_nit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub findings_held: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispositions_fixed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispositions_already_satisfied: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispositions_refuted: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispositions_declined: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispositions_blocked: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispositions_deferred: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reviewer_dispositions: Vec<ReviewerDispositions>,
}

/// One reviewer's threads a sailor settled, by disposition: a bot by its lane, a human by username.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ReviewerDispositions {
    pub reviewer: String,
    pub reviewer_type: &'static str,
    pub fixed: i64,
    pub already_satisfied: i64,
    pub refuted: i64,
    pub declined: i64,
    pub blocked: i64,
    pub deferred: i64,
}

/// How a segment's run went and what of its spend was waste, from what the ledger knows of its cog
/// (contract §3.D): one rule per case, each tested.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Classified {
    pub outcome: &'static str,
    pub round_outcome: &'static str,
    pub round_class: &'static str,
    pub waste_reason: &'static str,
    pub wasted_cost_usd: f64,
    pub failure_class: &'static str,
    pub published: Option<bool>,
}

pub fn classify(w: &WorkSegment) -> Classified {
    let f = &w.facts;
    let report = f.report.as_deref().unwrap_or("");
    let found: i64 = f.outcomes.iter().filter(|(k, _, _)| k == "finding").count() as i64;
    let must = f.outcomes.iter().any(|(k, b, _)| k == "finding" && b == "must_fix");
    let (outcome, failure_class) = match (report, f.ended.as_deref()) {
        ("escalated", _) | ("anchored", _) => ("blocked", ""),
        (_, Some("sink")) => ("cancelled", "cancelled"),
        _ if f.superseded => ("cancelled", "superseded"),
        ("done" | "sleeping" | "reviewed" | "concluded", _) => ("done", ""),
        (_, Some("stand_down")) if w.ended_at.is_some() => ("failed", "other"),
        _ => ("unknown", ""),
    };
    let published = (w.role == "lookout").then_some(f.posted || report == "reviewed");
    let round_outcome = match w.role.as_str() {
        "worker" | "hand" => match outcome {
            "done" => "draft_mr_created",
            "blocked" | "cancelled" => "blocked",
            _ => "partial",
        },
        "lookout" => match (published, outcome) {
            (Some(false), _) | (_, "cancelled") => "aborted",
            _ if must => "request_changes",
            _ if found > 0 => "follow_up_required",
            _ => "clean",
        },
        "sailor" => match outcome {
            "blocked" => "blocked",
            "cancelled" if failure_class == "superseded" => "superseded",
            _ if f.ship_changed == Some(false) && f.outcomes.is_empty() => "noop",
            "done" => "settled",
            _ => "partial",
        },
        _ => "",
    };
    let (round_class, waste_reason, wasted) = if f.superseded {
        ("wasted", "superseded", w.cost_usd)
    } else if outcome == "failed" {
        ("wasted", "failed", w.cost_usd)
    } else if outcome == "cancelled" {
        ("wasted", "aborted", w.cost_usd)
    } else if published == Some(false) {
        ("wasted", "unposted_stale", w.cost_usd)
    } else if round_outcome == "noop" || (w.role == "captain" && f.last_action.as_deref().is_some_and(|a| a.starts_with("idle"))) {
        ("wasted", "noop", w.cost_usd)
    } else {
        let productive = match w.role.as_str() {
            "worker" | "hand" => outcome == "done",
            "lookout" => found > 0,
            "sailor" => round_outcome == "settled",
            _ => false,
        };
        let turn = (w.rejected_tool_cost_usd).min(w.cost_usd);
        (if productive { "productive" } else { "maintenance" }, "", turn)
    };
    Classified { outcome, round_outcome, round_class, waste_reason, wasted_cost_usd: wasted.clamp(0.0, w.cost_usd), failure_class, published }
}

fn trigger_source(w: &WorkSegment) -> &'static str {
    match w.role.as_str() {
        "hand" | "admiral" | "interactive" => "manual",
        _ if w.facts.relaunched => "retry",
        _ => "automation",
    }
}

fn reviewer(lanes: &BTreeMap<String, String>, opener: &Option<String>) -> (String, &'static str) {
    match opener {
        Some(user) => match lanes.get(user) {
            Some(lane) => (lane.clone(), "bot"),
            None => (user.to_lowercase(), "human"),
        },
        None => ("bot_other".into(), "bot"),
    }
}

fn counted<'a>(outcomes: &'a [(String, String, Option<String>)], kind: &'a str) -> impl Fn(&str) -> i64 + 'a {
    move |bucket| outcomes.iter().filter(|(k, b, _)| k == kind && b == bucket).count() as i64
}

pub fn segments(work: Vec<WorkSegment>, cfg: &GrafanaConfig, now: OffsetDateTime) -> Vec<AgentWorkSegment> {
    work.into_iter().filter(|w| finished(w, now)).map(|w| segment(w, cfg)).collect()
}

fn finished(w: &WorkSegment, now: OffsetDateTime) -> bool {
    let closed = match &w.window {
        Some(start) => instant(start).map(|t| t + WINDOW),
        None => w.ended_at.as_deref().and_then(instant),
    };
    closed.is_some_and(|t| t + SETTLE <= now)
}

fn segment(w: WorkSegment, cfg: &GrafanaConfig) -> AgentWorkSegment {
    let model = model(&w.model);
    let effort = w.effort.clone().filter(|e| EFFORTS.contains(&e.as_str())).unwrap_or_else(|| "unspecified".into());
    let mut segment_id = format!("{FACTORY}:{}:{}:{}:{model}:{effort}", cfg.repo, w.session_id, w.role);
    if let Some(start) = &w.window {
        segment_id.push_str(&format!(":{start}"));
    }
    let c = classify(&w);
    let trigger = trigger_source(&w);
    let lookout = w.role == "lookout";
    let sailor = w.role == "sailor";
    let finding = counted(&w.facts.outcomes, "finding");
    let disposed = counted(&w.facts.outcomes, "disposition");
    let mut by_reviewer: BTreeMap<(String, &'static str), ReviewerDispositions> = BTreeMap::new();
    for (_, bucket, opener) in w.facts.outcomes.iter().filter(|(k, _, _)| k == "disposition") {
        let (who, kind) = reviewer(&cfg.reviewers, opener);
        let r = by_reviewer.entry((who.clone(), kind)).or_insert_with(|| ReviewerDispositions { reviewer: who, reviewer_type: kind, ..Default::default() });
        match bucket.as_str() {
            "fixed" => r.fixed += 1,
            "already_satisfied" => r.already_satisfied += 1,
            "refuted" => r.refuted += 1,
            "declined" => r.declined += 1,
            "blocked" => r.blocked += 1,
            _ => r.deferred += 1,
        }
    }
    AgentWorkSegment {
        schema_version: 2,
        contract_version: CONTRACT_VERSION,
        factory: FACTORY,
        source_user: cfg.source_user.clone(),
        repo: cfg.repo.clone(),
        segment_id,
        session_id: w.session_id,
        iid: w.iid,
        ticket_key: w.ticket,
        epic_key: w.convoy,
        head_sha: w.head_sha.filter(|h| h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit())).map(|h| h.to_lowercase()).unwrap_or_default(),
        category: category(&w.role),
        reviewer_lane: if w.role == "lookout" { "armada_lookout" } else { "" },
        agent_role: w.role,
        provider: if w.provider.as_deref() == Some("bedrock") { "bedrock" } else { "anthropic" },
        model,
        effort,
        started_at: w.started_at,
        finished_at: w.finished_at,
        input_tokens: w.input_tokens,
        cached_tokens: w.cache_read_tokens + w.cache_write_tokens,
        cache_read_tokens: Some(w.cache_read_tokens),
        cache_write_tokens: Some(w.cache_write_tokens),
        output_tokens: w.output_tokens,
        reasoning_tokens: 0,
        cost_usd: w.cost_usd,
        turns: w.turns,
        repair_deliveries: 0,
        outcome: c.outcome,
        attribution: "fleet_resource",
        cost_basis: "claude_code_otel_cost_usd",
        round_outcome: c.round_outcome,
        round_class: c.round_class,
        wasted_cost_usd: c.wasted_cost_usd,
        waste_reason: c.waste_reason,
        failure_class: c.failure_class,
        attempt_number: if trigger == "retry" { 2 } else { 1 },
        is_retry: trigger == "retry",
        trigger_source: trigger,
        published: c.published,
        fast_mode_cost_usd: 0.0,
        cache_rebuild_cost_usd: w.cache_rebuild_cost_usd,
        rejected_tool_cost_usd: w.rejected_tool_cost_usd,
        compaction_cost_usd: w.compaction_cost_usd,
        failed_compaction_cost_usd: 0.0,
        compactions: w.compactions,
        tool_calls: w.events.tool_calls,
        tool_failures: w.events.tool_failures,
        api_retries: w.events.api_retries,
        api_errors: w.events.api_errors,
        findings_must_fix: lookout.then(|| finding("must_fix")),
        findings_should_fix: lookout.then(|| finding("should_fix")),
        findings_nit: lookout.then(|| finding("nit")),
        findings_held: lookout.then(|| finding("held")),
        dispositions_fixed: sailor.then(|| disposed("fixed")),
        dispositions_already_satisfied: sailor.then(|| disposed("already_satisfied")),
        dispositions_refuted: sailor.then(|| disposed("refuted")),
        dispositions_declined: sailor.then(|| disposed("declined")),
        dispositions_blocked: sailor.then(|| disposed("blocked")),
        dispositions_deferred: sailor.then(|| disposed("deferred")),
        reviewer_dispositions: by_reviewer.into_values().collect(),
    }
}

fn category(role: &str) -> &'static str {
    match role {
        "worker" | "hand" => "ticket_implementation",
        "sailor" => "mr_babysitting",
        "lookout" => "mr_review",
        "captain" | "navigator" | "admiral" => "orchestration",
        "boatswain" => "spec_grooming",
        "interactive" => "interactive",
        _ => "custom_task",
    }
}

fn model(raw: &str) -> String {
    let regional = REGIONS.iter().find_map(|r| raw.strip_prefix(r)).unwrap_or(raw);
    regional.strip_prefix("anthropic.").unwrap_or(regional).to_string()
}

pub trait Gateway {
    fn post(&self, path: &str, body: &[u8]) -> Result<Value>;
}

pub struct Curl<'a>(pub &'a GrafanaConfig);

impl Gateway for Curl<'_> {
    fn post(&self, path: &str, body: &[u8]) -> Result<Value> {
        let cfg = self.0;
        let url = format!("{}{path}", cfg.endpoint);
        let mut curl = Command::new("curl");
        curl.args(["-sS", "--max-time", &POST_TIMEOUT_SECS.to_string(), "-X", "POST", &url])
            .args(["-H", &format!("x-tenant-id: {}", cfg.tenant), "-H", "Content-Type: application/json"])
            .args(["--data-binary", "@-", "-w", "\n%{http_code}"]);
        let out = crate::proc::run(&mut curl, Some(body), std::time::Duration::from_secs(POST_TIMEOUT_SECS + 5)).context("curl")?;
        let text = String::from_utf8_lossy(&out.stdout);
        let (reply, status) = text.rsplit_once('\n').unwrap_or(("", &text));
        if !out.status.success() || !status.starts_with('2') {
            bail!("POST {path}: HTTP {status} {} {}", reply.trim(), crate::preflight::one_line(&out.stderr));
        }
        Ok(serde_json::from_str(reply).unwrap_or(Value::Null))
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Exported {
    pub metrics: usize,
    pub logs: usize,
}

pub fn due(store: &TelemetryStore, segments: Vec<AgentWorkSegment>, now: OffsetDateTime) -> Result<Due> {
    let receipts = store.receipts(&rfc3339(now - LIVE_HORIZON))?;
    let (mut metrics, mut logs) = (Vec::new(), Vec::new());
    for s in segments {
        let r = receipts.get(&s.segment_id).copied().unwrap_or_default();
        if !r.logs {
            logs.push(s.clone());
        }
        if !r.metrics {
            metrics.push(s);
        }
    }
    Ok((metrics, logs))
}

pub fn live(project: &project::Project, cfg: &GrafanaConfig, now: OffsetDateTime) -> Result<Vec<AgentWorkSegment>> {
    let work = ledger::telemetry::work_segments(&project.telemetry_db(), &project.ledger(), &rfc3339(now - LIVE_HORIZON))?;
    Ok(segments(work, cfg, now))
}

pub type Due = (Vec<AgentWorkSegment>, Vec<AgentWorkSegment>);

pub fn export(store: &Mutex<TelemetryStore>, (metrics, logs): Due, cfg: &GrafanaConfig, gateway: &dyn Gateway, now: OffsetDateTime) -> Result<Exported> {
    let mut done = Exported::default();
    let at = rfc3339(now);
    for batch in metrics.chunks(BATCH) {
        let counters = store.lock().unwrap().counters()?;
        let (payload, grown) = metrics_payload(batch, cfg, counters, now);
        if !grown.is_empty() {
            warn_rejected(&gateway.post("/v1/metrics", payload.to_string().as_bytes())?);
        }
        let ids: Vec<String> = batch.iter().map(|s| s.segment_id.clone()).collect();
        store.lock().unwrap().commit_metrics(&grown, &ids, &at)?;
        done.metrics += batch.len();
    }
    for batch in logs.chunks(BATCH) {
        warn_rejected(&gateway.post("/v1/logs", logs_payload(batch, cfg, now).to_string().as_bytes())?);
        let ids: Vec<String> = batch.iter().map(|s| s.segment_id.clone()).collect();
        store.lock().unwrap().commit_logs(&ids, &at)?;
        done.logs += batch.len();
    }
    Ok(done)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Backlog {
    pub oldest_unsent: Option<String>,
    pub error: Option<String>,
}

pub fn run(project: project::Project, cfg: GrafanaConfig, store: Arc<Mutex<TelemetryStore>>, backlog: Arc<Mutex<Backlog>>) {
    loop {
        let now = OffsetDateTime::now_utc();
        let gateway = Curl(&cfg);
        let mut oldest_unsent = None;
        let tick = live(&project, &cfg, now).and_then(|s| {
            let due = due(&store.lock().unwrap(), s, now)?;
            oldest_unsent = due.0.iter().chain(&due.1).map(|s| s.finished_at.clone()).min();
            export(&store, due, &cfg, &gateway, now)
        });
        let failing = backlog.lock().unwrap().error.is_some();
        let next = match tick {
            Ok(done) => {
                if failing || done != Exported::default() {
                    tracing::info!("grafana: exported {} segments' metrics, {} segments' logs", done.metrics, done.logs);
                }
                Backlog::default()
            }
            Err(e) => {
                if !failing {
                    tracing::warn!("grafana: export skipped until the gateway answers: {e:#}");
                }
                Backlog { oldest_unsent, error: Some(format!("{e:#}")) }
            }
        };
        *backlog.lock().unwrap() = next;
        std::thread::sleep(std::time::Duration::from_secs(cfg.export_secs));
    }
}

pub fn health(backlog: &Backlog, now: OffsetDateTime) -> domain::HealthCheck {
    let stale = backlog.oldest_unsent.as_deref().and_then(instant).filter(|t| now - *t > UNSENT_WARN);
    let (status, detail) = match (stale, &backlog.oldest_unsent) {
        (Some(_), Some(since)) => (
            domain::HealthStatus::Warn,
            Some(format!(
                "unsent since {since} ({}): reach the gateway (on the host, tunnel_box.sh on the Mac: REMOTE.md); what stays unsent past 24 h only goes by `fleetd segments --csv`",
                backlog.error.as_deref().unwrap_or("no reply")
            )),
        ),
        _ => (domain::HealthStatus::Ok, None),
    };
    domain::HealthCheck { group: "Telemetry".into(), name: "grafana-export".into(), about: "finished segments reach Grafana within 15 min".into(), status, detail }
}

pub fn csv(segments: &[AgentWorkSegment]) -> Result<String> {
    let mut out = CSV_COLUMNS.join(",") + "\n";
    for s in segments {
        let row = serde_json::to_value(s)?;
        let cells: Vec<String> = CSV_COLUMNS
            .iter()
            .map(|c| match &row[*c] {
                Value::Null => String::new(),
                Value::String(v) if v.contains([',', '"', '\n']) => format!("\"{}\"", v.replace('"', "\"\"")),
                Value::String(v) => v.clone(),
                v => v.to_string(),
            })
            .collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    Ok(out)
}

fn warn_rejected(reply: &Value) {
    let rejected = reply.get("partialSuccess").filter(|p| p.as_object().is_some_and(|o| !o.is_empty()));
    if let Some(p) = rejected {
        tracing::warn!("grafana: the gateway rejected part of an export: {p}");
    }
}

enum Delta {
    Double(f64),
    Int(i64),
    Seconds(f64),
}

struct Point {
    metric: &'static str,
    extra: Vec<(&'static str, String)>,
    delta: Delta,
}

fn points(s: &AgentWorkSegment) -> Vec<Point> {
    let seconds = match (instant(&s.started_at), instant(&s.finished_at)) {
        (Some(a), Some(b)) => (b - a).as_seconds_f64().max(0.0),
        _ => 0.0,
    };
    let point = |metric, extra: &[(&'static str, &str)], delta| Point { metric, extra: extra.iter().map(|(k, v)| (*k, v.to_string())).collect(), delta };
    let mut points = vec![
        point("agent_work_cost_usd_total", &[], Delta::Double(s.cost_usd)),
        point("agent_work_tokens_total", &[("token_type", "input")], Delta::Int(s.input_tokens)),
        point("agent_work_tokens_total", &[("token_type", "cache_read")], Delta::Int(s.cache_read_tokens.unwrap_or(0))),
        point("agent_work_tokens_total", &[("token_type", "cache_write")], Delta::Int(s.cache_write_tokens.unwrap_or(0))),
        point("agent_work_tokens_total", &[("token_type", "output")], Delta::Int(s.output_tokens)),
        point("agent_work_tokens_total", &[("token_type", "reasoning")], Delta::Int(s.reasoning_tokens)),
        point("agent_work_segments_total", &[("outcome", s.outcome)], Delta::Int(1)),
        point("agent_work_turns_total", &[], Delta::Int(s.turns)),
        point("agent_work_repair_deliveries_total", &[], Delta::Int(s.repair_deliveries)),
        point("agent_work_duration_seconds", &[], Delta::Seconds(seconds)),
        point("agent_work_session_events_total", &[("event_type", "compaction")], Delta::Int(s.compactions)),
        point("agent_work_session_events_total", &[("event_type", "tool_call")], Delta::Int(s.tool_calls)),
        point("agent_work_session_events_total", &[("event_type", "tool_failure")], Delta::Int(s.tool_failures)),
        point("agent_work_session_events_total", &[("event_type", "api_retry")], Delta::Int(s.api_retries)),
        point("agent_work_session_events_total", &[("event_type", "api_error")], Delta::Int(s.api_errors)),
    ];
    if !s.waste_reason.is_empty() {
        points.push(point("agent_work_wasted_cost_usd_total", &[("waste_reason", s.waste_reason)], Delta::Double(s.wasted_cost_usd)));
    }
    if s.is_retry {
        let class = if s.failure_class.is_empty() { "other" } else { s.failure_class };
        points.push(point("agent_work_retries_total", &[("failure_class", class)], Delta::Int(1)));
    }
    let published = match s.published {
        Some(true) => "true",
        _ => "false",
    };
    for (sev, n) in [("must_fix", s.findings_must_fix), ("should_fix", s.findings_should_fix), ("nit", s.findings_nit), ("held", s.findings_held)] {
        points.push(point("agent_work_findings_total", &[("severity", sev), ("published", published)], Delta::Int(n.unwrap_or(0))));
    }
    for r in &s.reviewer_dispositions {
        let source = match r.reviewer_type {
            "human" => "human",
            _ if FEEDBACK_SOURCES.contains(&r.reviewer.as_str()) => r.reviewer.as_str(),
            _ => "other",
        };
        for (disposition, n) in [("fixed", r.fixed), ("already_satisfied", r.already_satisfied), ("refuted", r.refuted), ("declined", r.declined), ("blocked", r.blocked), ("deferred", r.deferred)] {
            points.push(point("agent_work_dispositions_total", &[("disposition", disposition), ("kind", "feedback"), ("feedback_source", source)], Delta::Int(n)));
        }
    }
    points
}

fn labels(s: &AgentWorkSegment) -> Vec<(&'static str, String)> {
    vec![
        ("factory", s.factory.to_string()),
        ("source_user", s.source_user.clone()),
        ("repo", s.repo.clone()),
        ("category", s.category.to_string()),
        ("agent_role", s.agent_role.clone()),
        ("reviewer_lane", s.reviewer_lane.to_string()),
        ("provider", s.provider.to_string()),
        ("model", s.model.clone()),
        ("effort", s.effort.clone()),
        ("cost_basis", s.cost_basis.to_string()),
    ]
}

struct Series {
    metric: &'static str,
    labels: Vec<(&'static str, String)>,
    counter: Counter,
    double: bool,
}

fn metrics_payload(batch: &[AgentWorkSegment], cfg: &GrafanaConfig, mut stored: HashMap<String, Counter>, now: OffsetDateTime) -> (Value, Vec<(String, Counter)>) {
    let mut touched: BTreeMap<String, Series> = BTreeMap::new();
    for s in batch {
        for Point { metric, extra, delta } in points(s) {
            let positive = match delta {
                Delta::Double(v) => v > 0.0,
                Delta::Int(v) => v > 0,
                Delta::Seconds(_) => true,
            };
            if !positive {
                continue;
            }
            let mut l = labels(s);
            l.extend(extra);
            l.sort();
            let key = format!("{metric}|{}", l.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(","));
            let series = touched.entry(key.clone()).or_insert_with(|| Series {
                metric,
                labels: l,
                counter: stored.remove(&key).unwrap_or_else(|| Counter { start_unix_nano: nanos(now), value: 0.0, count: 0, buckets: vec![0; DURATION_BOUNDS.len() + 1] }),
                double: matches!(delta, Delta::Double(_)),
            });
            let c = &mut series.counter;
            match delta {
                Delta::Double(v) => c.value += v,
                Delta::Int(v) => c.value += v as f64,
                Delta::Seconds(v) => {
                    c.value += v;
                    c.count += 1;
                    c.buckets.resize(DURATION_BOUNDS.len() + 1, 0);
                    c.buckets[DURATION_BOUNDS.iter().position(|b| v <= *b).unwrap_or(DURATION_BOUNDS.len())] += 1;
                }
            }
        }
    }
    let mut by_metric: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for series in touched.values() {
        let c = &series.counter;
        let mut point = json!({"startTimeUnixNano": c.start_unix_nano, "timeUnixNano": nanos(now), "attributes": attributes(&series.labels)});
        if series.metric == "agent_work_duration_seconds" {
            point["count"] = json!(c.count.to_string());
            point["sum"] = json!(c.value);
            point["explicitBounds"] = json!(DURATION_BOUNDS);
            point["bucketCounts"] = json!(c.buckets.iter().map(i64::to_string).collect::<Vec<_>>());
        } else if series.double {
            point["asDouble"] = json!(c.value);
        } else {
            point["asInt"] = json!((c.value as i64).to_string());
        }
        by_metric.entry(series.metric).or_default().push(point);
    }
    let metrics: Vec<Value> = by_metric
        .into_iter()
        .map(|(name, points)| match name {
            "agent_work_duration_seconds" => json!({"name": name, "unit": "s", "histogram": {"aggregationTemporality": 2, "dataPoints": points}}),
            _ => json!({"name": name, "unit": if name.contains("usd") { "" } else { "1" }, "sum": {"isMonotonic": true, "aggregationTemporality": 2, "dataPoints": points}}),
        })
        .collect();
    let payload = json!({"resourceMetrics": [{"resource": {"attributes": attributes(&resource(cfg))}, "scopeMetrics": [{"scope": scope(), "metrics": metrics}]}]});
    (payload, touched.into_iter().map(|(k, s)| (k, s.counter)).collect())
}

fn logs_payload(batch: &[AgentWorkSegment], cfg: &GrafanaConfig, now: OffsetDateTime) -> Value {
    let mut by_category: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for s in batch {
        let mut attrs = vec![
            ("segment_id", s.segment_id.clone()),
            ("agent_role", s.agent_role.clone()),
            ("provider", s.provider.to_string()),
            ("model", s.model.clone()),
            ("effort", s.effort.clone()),
            ("outcome", s.outcome.to_string()),
            ("cost_basis", s.cost_basis.to_string()),
            ("session_id", s.session_id.clone()),
            ("head_sha", s.head_sha.clone()),
            ("reviewer_lane", s.reviewer_lane.to_string()),
        ];
        attrs.extend(s.iid.map(|i| ("iid", i.to_string())));
        attrs.extend(s.ticket_key.clone().map(|t| ("ticket_key", t)));
        attrs.extend(s.epic_key.clone().map(|e| ("epic_key", e)));
        attrs.retain(|(_, v)| !v.is_empty());
        by_category.entry(s.category).or_default().push(json!({
            "timeUnixNano": nanos(now),
            "observedTimeUnixNano": nanos(now),
            "severityNumber": 9,
            "severityText": "INFO",
            "body": {"stringValue": serde_json::to_string(s).unwrap_or_default()},
            "attributes": attributes(&attrs),
        }));
    }
    let resource_logs: Vec<Value> = by_category
        .into_iter()
        .map(|(category, records)| {
            let mut stream = resource(cfg);
            stream.extend([("factory", FACTORY.to_string()), ("source_user", cfg.source_user.clone()), ("repo", cfg.repo.clone()), ("category", category.to_string())]);
            json!({"resource": {"attributes": attributes(&stream)}, "scopeLogs": [{"scope": scope(), "logRecords": records}]})
        })
        .collect();
    json!({"resourceLogs": resource_logs})
}

fn resource(cfg: &GrafanaConfig) -> Vec<(&'static str, String)> {
    vec![
        ("service.name", "agent-factory".into()),
        ("service.namespace", "fleet".into()),
        ("service.instance.id", format!("{FACTORY}:{}:{}", cfg.source_user, hostname())),
        ("telemetry.contract.version", CONTRACT_VERSION.into()),
    ]
}

fn scope() -> Value {
    json!({"name": "armada.grafana", "version": CONTRACT_VERSION})
}

fn attributes(pairs: &[(&str, String)]) -> Vec<Value> {
    pairs.iter().map(|(k, v)| json!({"key": k, "value": {"stringValue": v}})).collect()
}

fn nanos(t: OffsetDateTime) -> String {
    t.unix_timestamp_nanos().to_string()
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let name = if ok { String::from_utf8_lossy(buf.split(|b| *b == 0).next().unwrap_or_default()).into_owned() } else { String::new() };
    if name.is_empty() { "unknown".into() } else { name }
}

pub fn dry_run(project: &project::Project, cfg: &GrafanaConfig) -> Result<()> {
    let now = OffsetDateTime::now_utc();
    let store = TelemetryStore::open(&project.telemetry_db())?;
    let (metrics, logs) = due(&store, live(project, cfg, now)?, now)?;
    let batch = |due: &[AgentWorkSegment]| due[..due.len().min(BATCH)].to_vec();
    let (payload, _) = metrics_payload(&batch(&metrics), cfg, store.counters()?, now);
    println!("POST {}/v1/metrics  ({} of {} due)\n{payload:#}", cfg.endpoint, metrics.len().min(BATCH), metrics.len());
    println!("POST {}/v1/logs  ({} of {} due)\n{:#}", cfg.endpoint, logs.len().min(BATCH), logs.len(), logs_payload(&batch(&logs), cfg, now));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GrafanaConfig {
        GrafanaConfig { source_user: "me".into(), repo: "fleet".into(), ..Default::default() }
    }

    fn work(role: &str, window: Option<&str>, ended_at: Option<&str>) -> WorkSegment {
        WorkSegment {
            session_id: "s1".into(),
            role: role.into(),
            ticket: Some("PROJ-1".into()),
            convoy: Some("PROJ-100".into()),
            iid: Some(7),
            head_sha: Some("8536BD2D0FF37551BEB22D185ED7B6CB21501FDF".into()),
            model: "us.anthropic.claude-opus-5-5".into(),
            effort: Some("high".into()),
            provider: Some("bedrock".into()),
            window: window.map(Into::into),
            ended_at: ended_at.map(Into::into),
            started_at: "2026-12-01T10:00:00Z".into(),
            finished_at: "2026-12-01T10:10:00Z".into(),
            requests: 3,
            turns: 2,
            input_tokens: 10,
            cache_read_tokens: 400,
            cache_write_tokens: 100,
            output_tokens: 50,
            cost_usd: 1.5,
            compactions: 0,
            compaction_cost_usd: 0.0,
            cache_rebuild_cost_usd: 0.0,
            rejected_tool_cost_usd: 0.0,
            events: Default::default(),
            facts: Default::default(),
        }
    }

    fn at(t: &str) -> OffsetDateTime {
        instant(t).unwrap()
    }

    #[test]
    fn a_cog_session_is_one_segment_once_it_has_ended_and_settled() {
        let live = work("sailor", None, None);
        assert!(segments(vec![live], &cfg(), at("2026-12-02T00:00:00Z")).is_empty(), "a live session isn't finished");
        let ended = work("sailor", None, Some("2026-12-01T10:10:00Z"));
        assert!(segments(vec![ended.clone()], &cfg(), at("2026-12-01T10:12:00Z")).is_empty(), "its last events may still be in flight");
        let [s] = segments(vec![ended], &cfg(), at("2026-12-01T10:15:00Z")).try_into().unwrap();
        assert_eq!(s.segment_id, "armada:fleet:s1:sailor:claude-opus-5-5:high");
        assert_eq!((s.category, s.reviewer_lane, s.provider), ("mr_babysitting", "", "bedrock"));
    }

    #[test]
    fn a_session_without_a_cog_is_cut_in_closed_windows() {
        let w = work("interactive", Some("2026-12-01T10:00:00Z"), None);
        assert!(segments(vec![w.clone()], &cfg(), at("2026-12-01T10:19:00Z")).is_empty(), "window closes 10:15, settles 10:20");
        let [s] = segments(vec![w], &cfg(), at("2026-12-01T10:20:00Z")).try_into().unwrap();
        assert_eq!(s.segment_id, "armada:fleet:s1:interactive:claude-opus-5-5:high:2026-12-01T10:00:00Z");
        assert_eq!(s.category, "interactive");
    }

    #[test]
    fn cache_tokens_split_and_sum_once() {
        let [s] = segments(vec![work("worker", None, Some("2026-12-01T10:10:00Z"))], &cfg(), at("2026-12-02T00:00:00Z")).try_into().unwrap();
        assert_eq!((s.cache_read_tokens, s.cache_write_tokens, s.cached_tokens), (Some(400), Some(100), 500));
    }

    #[test]
    fn identities_are_normalized() {
        assert_eq!(model("us.anthropic.claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(model("anthropic.claude-haiku-4-5-20251001-v1:0"), "claude-haiku-4-5-20251001-v1:0");
        assert_eq!(model("claude-fable-5-2"), "claude-fable-5-2");
        let [s] = segments(vec![work("lookout", None, Some("2026-12-01T10:10:00Z"))], &cfg(), at("2026-12-02T00:00:00Z")).try_into().unwrap();
        assert_eq!(s.head_sha, "8536bd2d0ff37551beb22d185ed7b6cb21501fdf");
        assert_eq!((s.category, s.reviewer_lane), ("mr_review", "armada_lookout"));
        let mut odd = work("navigator", None, Some("2026-12-01T10:10:00Z"));
        (odd.effort, odd.provider, odd.head_sha) = (None, None, Some("abc".into()));
        let [s] = segments(vec![odd], &cfg(), at("2026-12-02T00:00:00Z")).try_into().unwrap();
        assert_eq!((s.effort.as_str(), s.provider, s.head_sha.as_str(), s.category), ("unspecified", "anthropic", "", "orchestration"));
    }

    struct FakeGateway {
        posts: std::cell::RefCell<Vec<(String, Value)>>,
        down: Option<&'static str>,
    }

    impl FakeGateway {
        fn new(down: Option<&'static str>) -> Self {
            Self { posts: Default::default(), down }
        }
        fn sent(&self, path: &str) -> Vec<Value> {
            self.posts.borrow().iter().filter(|(p, _)| p == path).map(|(_, v)| v.clone()).collect()
        }
    }

    impl Gateway for FakeGateway {
        fn post(&self, path: &str, body: &[u8]) -> Result<Value> {
            if self.down == Some(path) {
                bail!("{path} unreachable");
            }
            self.posts.borrow_mut().push((path.into(), serde_json::from_slice(body)?));
            Ok(json!({"partialSuccess": {}}))
        }
    }

    const NOW: &str = "2026-12-01T12:00:00Z";

    fn finished(id: &str, category_role: &str) -> AgentWorkSegment {
        let mut w = work(category_role, None, Some("2026-12-01T10:10:00Z"));
        w.session_id = id.into();
        segment(w, &cfg())
    }

    fn store() -> Mutex<TelemetryStore> {
        Mutex::new(TelemetryStore::in_memory().unwrap())
    }

    fn send(db: &Mutex<TelemetryStore>, segments: Vec<AgentWorkSegment>, gw: &FakeGateway, now: &str) -> Result<Exported> {
        let due = due(&db.lock().unwrap(), segments, at(now))?;
        export(db, due, &cfg(), gw, at(now))
    }

    fn metric<'a>(payload: &'a Value, name: &str) -> &'a Value {
        payload["resourceMetrics"][0]["scopeMetrics"][0]["metrics"].as_array().unwrap().iter().find(|m| m["name"] == name).unwrap()
    }

    #[test]
    fn metrics_carry_only_bounded_labels_and_protobuf_json_types() {
        let (gw, db) = (FakeGateway::new(None), store());
        send(&db, vec![finished("s1", "sailor")], &gw, NOW).unwrap();
        let [payload] = gw.sent("/v1/metrics").try_into().unwrap();
        let text = payload.to_string();
        for high in ["iid", "ticket_key", "epic_key", "head_sha", "segment_id", "session_id", "workflow_id", "branch"] {
            assert!(!text.contains(&format!("\"key\":\"{high}\"")), "{high} is a metric label");
        }
        let cost = &metric(&payload, "agent_work_cost_usd_total");
        assert_eq!((cost["unit"].as_str(), cost["sum"]["isMonotonic"].as_bool(), cost["sum"]["aggregationTemporality"].as_i64()), (Some(""), Some(true), Some(2)));
        assert_eq!(cost["sum"]["dataPoints"][0]["asDouble"], 1.5);
        assert_eq!(cost["sum"]["dataPoints"][0]["attributes"].as_array().unwrap().len(), 10);
        let tokens = metric(&payload, "agent_work_tokens_total")["sum"]["dataPoints"].as_array().unwrap();
        let types: Vec<_> = tokens.iter().map(|p| (p["attributes"].as_array().unwrap().iter().find(|a| a["key"] == "token_type").unwrap()["value"]["stringValue"].as_str().unwrap(), p["asInt"].as_str().unwrap())).collect();
        assert_eq!(types, [("cache_read", "400"), ("cache_write", "100"), ("input", "10"), ("output", "50")], "cache split, never `cached`; zero deltas (reasoning) skipped");
        let hist = &metric(&payload, "agent_work_duration_seconds")["histogram"];
        assert!(hist.get("isMonotonic").is_none());
        let point = &hist["dataPoints"][0];
        assert_eq!((point["count"].as_str(), point["sum"].as_f64()), (Some("1"), Some(600.0)));
        assert_eq!(point["bucketCounts"], json!(["0", "0", "0", "1", "0", "0", "0", "0", "0"]), "600 s lands in its one bucket (<= 600)");
        assert!(point["startTimeUnixNano"].is_string() && point["timeUnixNano"].is_string());
    }

    #[test]
    fn logs_group_streams_by_category_with_a_json_string_body() {
        let (gw, db) = (FakeGateway::new(None), store());
        send(&db, vec![finished("s1", "sailor"), finished("s2", "lookout"), finished("s3", "sailor")], &gw, NOW).unwrap();
        let [payload] = gw.sent("/v1/logs").try_into().unwrap();
        let streams = payload["resourceLogs"].as_array().unwrap();
        let shape: Vec<(String, usize)> = streams
            .iter()
            .map(|r| {
                let category = r["resource"]["attributes"].as_array().unwrap().iter().find(|a| a["key"] == "category").unwrap()["value"]["stringValue"].as_str().unwrap().to_string();
                (category, r["scopeLogs"][0]["logRecords"].as_array().unwrap().len())
            })
            .collect();
        assert_eq!(shape, [("mr_babysitting".to_string(), 2), ("mr_review".to_string(), 1)]);
        let record = &streams[0]["scopeLogs"][0]["logRecords"][0];
        let body: Value = serde_json::from_str(record["body"]["stringValue"].as_str().unwrap()).unwrap();
        assert_eq!((body["schema_version"].as_i64(), body["contract_version"].as_str(), body["iid"].as_i64()), (Some(2), Some("2.2"), Some(7)));
        assert_eq!(record["timeUnixNano"], nanos(at(NOW)), "stamped at send time, never finished_at: the live sync reads Loki by it");
        assert_eq!(body["finished_at"], "2026-12-01T10:10:00Z", "the run's own times stay in the body");
        let resource = streams[0]["resource"]["attributes"].as_array().unwrap();
        assert!(resource.iter().any(|a| a["key"] == "telemetry.contract.version" && a["value"]["stringValue"] == "2.2"));
    }

    #[test]
    fn a_rerun_sends_nothing_twice_and_a_failed_signal_alone_is_retried() {
        let db = store();
        let down = FakeGateway::new(Some("/v1/logs"));
        assert!(send(&db, vec![finished("s1", "sailor")], &down, NOW).is_err());
        assert_eq!((down.sent("/v1/metrics").len(), down.sent("/v1/logs").len()), (1, 0));
        let up = FakeGateway::new(None);
        let done = send(&db, vec![finished("s1", "sailor")], &up, NOW).unwrap();
        assert_eq!((done, up.sent("/v1/metrics").len(), up.sent("/v1/logs").len()), (Exported { metrics: 0, logs: 1 }, 0, 1), "only the logs go again");
        let again = FakeGateway::new(None);
        assert_eq!(send(&db, vec![finished("s1", "sailor")], &again, NOW).unwrap(), Exported::default());
        assert!(again.posts.borrow().is_empty());
    }

    #[test]
    fn counters_keep_their_start_and_total_across_exports() {
        let db = store();
        let first = FakeGateway::new(None);
        send(&db, vec![finished("s1", "sailor")], &first, NOW).unwrap();
        let later = FakeGateway::new(None);
        send(&db, vec![finished("s2", "sailor")], &later, "2026-12-01T12:01:00Z").unwrap();
        let cost = |gw: &FakeGateway| metric(&gw.sent("/v1/metrics")[0], "agent_work_cost_usd_total")["sum"]["dataPoints"][0].clone();
        let (a, b) = (cost(&first), cost(&later));
        assert_eq!((a["asDouble"].as_f64(), b["asDouble"].as_f64()), (Some(1.5), Some(3.0)), "cumulative");
        assert_eq!(a["startTimeUnixNano"], b["startTimeUnixNano"]);
        assert_ne!(a["timeUnixNano"], b["timeUnixNano"]);
    }

    #[test]
    fn an_unreachable_gateway_records_nothing() {
        let db = store();
        assert!(send(&db, vec![finished("s1", "sailor")], &FakeGateway::new(Some("/v1/metrics")), NOW).is_err());
        let store = db.lock().unwrap();
        assert!(store.receipts("").unwrap().is_empty() && store.counters().unwrap().is_empty());
    }

    #[test]
    fn health_warns_once_a_finished_segment_sits_unsent_past_15_minutes() {
        let ok = health(&Backlog::default(), at(NOW));
        assert_eq!((ok.status, ok.detail), (domain::HealthStatus::Ok, None));
        let down = Backlog { oldest_unsent: Some("2026-12-01T11:50:00Z".into()), error: Some("HTTP 000".into()) };
        assert_eq!(health(&down, at(NOW)).status, domain::HealthStatus::Ok, "a 10-minute blip is no news");
        let long = Backlog { oldest_unsent: Some("2026-12-01T11:40:00Z".into()), ..down };
        let warn = health(&long, at(NOW));
        assert_eq!(warn.status, domain::HealthStatus::Warn, "never a Fail: telemetry never holds the line");
        assert!(warn.detail.unwrap().contains("unsent since 2026-12-01T11:40:00Z (HTTP 000)"));
    }

    fn of(role: &str, facts: ledger::telemetry::CogFacts) -> WorkSegment {
        WorkSegment { facts, ..work(role, None, Some("2026-12-01T10:10:00Z")) }
    }

    fn facts(report: &str) -> ledger::telemetry::CogFacts {
        ledger::telemetry::CogFacts { report: Some(report.into()), ended: Some("stand_down".into()), ..Default::default() }
    }

    fn found(kind: &str, bucket: &str, opener: Option<&str>) -> (String, String, Option<String>) {
        (kind.into(), bucket.into(), opener.map(Into::into))
    }

    #[test]
    fn a_runs_outcome_and_waste_follow_the_contracts_rules() {
        let c = classify(&of("worker", facts("concluded")));
        assert_eq!((c.outcome, c.round_outcome, c.round_class, c.wasted_cost_usd), ("done", "draft_mr_created", "productive", 0.0), "a built ticket");
        let c = classify(&of("worker", facts("escalated")));
        assert_eq!((c.outcome, c.round_outcome, c.round_class), ("blocked", "blocked", "maintenance"), "an escalation waits, it isn't waste");
        let sunk = ledger::telemetry::CogFacts { ended: Some("sink".into()), ..facts("implementing") };
        let c = classify(&of("worker", sunk));
        assert_eq!((c.outcome, c.round_class, c.waste_reason, c.wasted_cost_usd), ("cancelled", "wasted", "aborted", 1.5), "sunk mid-run");
        let died = ledger::telemetry::CogFacts { report: None, ..facts("") };
        let c = classify(&of("worker", died));
        assert_eq!((c.outcome, c.waste_reason, c.wasted_cost_usd), ("failed", "failed", 1.5), "ended with no report");
        let duplicate = ledger::telemetry::CogFacts { superseded: true, ..facts("concluded") };
        let c = classify(&of("worker", duplicate));
        assert_eq!((c.round_class, c.waste_reason, c.failure_class), ("wasted", "superseded", "superseded"), "another ticket did the work");
    }

    #[test]
    fn a_sailor_sweep_is_noop_waste_only_when_its_ship_never_changed() {
        let quiet = ledger::telemetry::CogFacts { ship_changed: Some(false), ..facts("sleeping") };
        let c = classify(&of("sailor", quiet));
        assert_eq!((c.round_outcome, c.round_class, c.waste_reason, c.wasted_cost_usd), ("noop", "wasted", "noop", 1.5), "a zero-token check would have known");
        let checked = ledger::telemetry::CogFacts { ship_changed: Some(true), ..facts("sleeping") };
        let c = classify(&of("sailor", checked));
        assert_eq!((c.round_outcome, c.round_class, c.wasted_cost_usd), ("settled", "productive", 0.0), "the ship moved: the sweep was needed");
        let idle = ledger::telemetry::CogFacts { last_action: Some("idle".into()), ..facts("done") };
        assert_eq!(classify(&of("captain", idle)).waste_reason, "noop", "fleetd launches a captain only on work: an idle pass is its miss");
    }

    #[test]
    fn a_lookouts_review_reports_its_findings_and_an_unposted_one_is_stale() {
        let posted = ledger::telemetry::CogFacts { posted: true, outcomes: vec![found("finding", "must_fix", None), found("finding", "nit", None)], ..facts("reviewed") };
        let s = segment(of("lookout", posted), &cfg());
        assert_eq!((s.round_outcome, s.published, s.findings_must_fix, s.findings_nit, s.findings_should_fix), ("request_changes", Some(true), Some(1), Some(1), Some(0)));
        let clean = ledger::telemetry::CogFacts { last_action: Some("clean on !7".into()), ..facts("reviewed") };
        let c = classify(&of("lookout", clean));
        assert_eq!((c.round_outcome, c.published, c.round_class, c.wasted_cost_usd), ("clean", Some(true), "maintenance", 0.0), "a clean posted review is appraisal");
        let unposted = facts("escalated");
        let c = classify(&of("lookout", unposted));
        assert_eq!((c.published, c.waste_reason, c.wasted_cost_usd), (Some(false), "unposted_stale", 1.5), "it stopped before its review posted");
        let reviewed = ledger::telemetry::CogFacts { last_action: Some("changes on !7".into()), ..facts("reviewed") };
        assert_eq!(classify(&of("lookout", reviewed)).published, Some(true), "a lookout reports reviewed only once it posted");
    }

    #[test]
    fn a_sailors_dispositions_attribute_each_thread_to_its_reviewer() {
        let mut cfg = cfg();
        cfg.reviewers = [("Robin".to_string(), "reviewbot3".to_string())].into();
        let settled = ledger::telemetry::CogFacts {
            ship_changed: Some(true),
            outcomes: vec![found("disposition", "fixed", Some("Robin")), found("disposition", "refuted", Some("Robin")), found("disposition", "fixed", Some("Sam"))],
            ..facts("sleeping")
        };
        let s = segment(of("sailor", settled), &cfg);
        assert_eq!((s.dispositions_fixed, s.dispositions_refuted, s.dispositions_blocked), (Some(2), Some(1), Some(0)));
        let who: Vec<_> = s.reviewer_dispositions.iter().map(|r| (r.reviewer.as_str(), r.reviewer_type, r.fixed, r.refuted)).collect();
        assert_eq!(who, [("reviewbot3", "bot", 1, 1), ("sam", "human", 1, 0)], "a mapped user is its bot's lane, anyone else a human by lowercase name");
        let total: i64 = s.reviewer_dispositions.iter().map(|r| r.fixed + r.refuted).sum();
        assert_eq!(total, 3, "they sum to the top-level dispositions");
        let points = points(&s);
        let source = |p: &Point| p.extra.iter().find(|(k, _)| *k == "feedback_source").map(|(_, v)| v.clone());
        let sources: std::collections::BTreeSet<_> = points.iter().filter(|p| p.metric == "agent_work_dispositions_total").filter_map(source).collect();
        assert_eq!(sources, ["human".to_string(), "reviewbot3".to_string()].into(), "never a username on Mimir");
    }

    #[test]
    fn only_bounded_labels_reach_mimir() {
        let s = segment(of("sailor", ledger::telemetry::CogFacts { ship_changed: Some(false), ..facts("sleeping") }), &cfg());
        let allowed = ["token_type", "outcome", "event_type", "waste_reason", "failure_class", "severity", "published", "disposition", "kind", "feedback_source"];
        for p in points(&s) {
            assert!(p.extra.iter().all(|(k, _)| allowed.contains(k)), "{} carries {:?}", p.metric, p.extra);
        }
        assert!(labels(&s).iter().all(|(k, _)| !["iid", "ticket_key", "head_sha", "session_id", "segment_id", "contract_version"].contains(k)));
    }

    #[test]
    fn a_relaunched_cog_is_a_retry_and_a_hand_is_manual() {
        let healed = ledger::telemetry::CogFacts { relaunched: true, ..facts("concluded") };
        let s = segment(of("worker", healed), &cfg());
        assert_eq!((s.trigger_source, s.attempt_number, s.is_retry), ("retry", 2, true));
        assert_eq!(segment(of("hand", facts("concluded")), &cfg()).trigger_source, "manual");
        assert_eq!(segment(of("sailor", facts("sleeping")), &cfg()).trigger_source, "automation");
    }

    #[test]
    fn csv_rows_follow_the_backfill_header() {
        let text = csv(&[finished("s1", "lookout")]).unwrap();
        let [header, row] = text.lines().collect::<Vec<_>>().try_into().unwrap();
        assert_eq!(header.split(',').count(), 60);
        assert!(header.starts_with("repo,iid,segment_id,source_user,category,reviewer_lane"));
        assert_eq!(header.split(',').nth(29), Some("outcome"), "the 30 base columns first, the v2 ones after (contract §3.6)");
        let cells: Vec<&str> = row.split(',').collect();
        assert_eq!(cells.len(), 60);
        assert_eq!((cells[0], cells[1], cells[4], cells[5], cells[14]), ("fleet", "7", "mr_review", "armada_lookout", "1.5"));
    }
}
