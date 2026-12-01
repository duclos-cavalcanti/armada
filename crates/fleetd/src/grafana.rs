use crate::config::GrafanaConfig;
use crate::reconcile::instant;
use ledger::telemetry::WorkSegment;
use serde::Serialize;
use time::{Duration, OffsetDateTime};

const FACTORY: &str = "armada";
const WINDOW: Duration = Duration::minutes(15);
const SETTLE: Duration = Duration::minutes(5);
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const REGIONS: [&str; 4] = ["us.", "eu.", "ap.", "global."];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentWorkSegment {
    pub schema_version: u8,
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
    let effort = w.effort.filter(|e| EFFORTS.contains(&e.as_str())).unwrap_or_else(|| "unspecified".into());
    let mut segment_id = format!("{FACTORY}:{}:{}:{}:{model}:{effort}", cfg.repo, w.session_id, w.role);
    if let Some(start) = &w.window {
        segment_id.push_str(&format!(":{start}"));
    }
    AgentWorkSegment {
        schema_version: 2,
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
        outcome: "unknown",
        attribution: "fleet_resource",
        cost_basis: "claude_code_otel_cost_usd",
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

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GrafanaConfig {
        GrafanaConfig { source_user: "me".into(), repo: "fleet".into() }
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
}
