//! The live-config overlay — fleetd's runtime-patchable levers (PLAN §config; #23).
//!
//! `config.rs` is the STARTUP base (defaults < toml < env); this module is the LIVE layer
//! on top, backed by the ledger's `settings` KV. The full precedence is
//! **defaults < toml < settings < env**, encoded in ONE place: the `resolve_*` primitives.
//! Any part of the factory reads a live lever through them — a future string lever (e.g. a
//! `fork_strategy` in `reconcile`) adds a `resolve_str` mirroring these, no new plumbing. The
//! named accessors below (`poll_secs`, `dry_run`, …) are thin typed wrappers over the primitive
//! for the levers that mirror `fleet.toml`; the [`LEVERS`] registry drives `settings set`
//! validation and the `list` report.

use crate::config::{self, Config};
use domain::ports::Ledger;
use domain::{LinePolicy, LivenessThresholds};
use serde::Serialize;

// ── the precedence primitive (base < setting < env), one encoding, reused everywhere ──

/// Resolve a `u64` lever (the cadences): `env` override (if its var is set) > ledger `setting` >
/// `base`. `env` is the override var name, or `None` for a setting-only lever. An unparseable or
/// missing layer falls through (a live read must never panic the loop). A string lever adds a
/// `resolve_str` mirroring this shape.
pub fn resolve_u64(ledger: &impl Ledger, env: Option<&str>, key: &str, base: u64) -> u64 {
    env.and_then(config::env_num)
        .or_else(|| setting(ledger, key).and_then(|v| v.parse().ok()))
        .unwrap_or(base)
}

/// Resolve an `i64` lever (the liveness thresholds). Same precedence.
pub fn resolve_i64(ledger: &impl Ledger, env: Option<&str>, key: &str, base: i64) -> i64 {
    env.and_then(config::env_num)
        .map(|v| v as i64)
        .or_else(|| setting(ledger, key).and_then(|v| v.parse().ok()))
        .unwrap_or(base)
}

/// Resolve a `bool` lever (`dry_run`). Same precedence; env + setting share `parse_bool` spellings.
pub fn resolve_bool(ledger: &impl Ledger, env: Option<&str>, key: &str, base: bool) -> bool {
    env.and_then(config::env_bool)
        .or_else(|| setting(ledger, key).and_then(|v| config::parse_bool(&v)))
        .unwrap_or(base)
}

/// Best-effort live read of one key (a DB error = absent → fall through).
fn setting(ledger: &impl Ledger, key: &str) -> Option<String> {
    ledger.setting_get(key).ok().flatten()
}

// ── the fleet.toml-mirrored levers: typed wrappers over the primitive (base = cfg.<field>) ──

pub fn poll_secs(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, Some("FLEET_POLL_SECS"), "poll_secs", cfg.poll_secs)
}
pub fn sync_secs(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, Some("FLEET_SYNC_SECS"), "sync_secs", cfg.sync_secs)
}
pub fn reconcile_secs(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, Some("FLEET_RECONCILE_SECS"), "reconcile_secs", cfg.reconcile_secs)
}
pub fn captain_sleep_secs(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, Some("FLEET_CAPTAIN_SLEEP_SECS"), "captain_sleep_secs", cfg.policy.captain_sleep_secs)
}
pub fn navigator_sleep_secs(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, None, "navigator_sleep_secs", cfg.policy.navigator_sleep_secs)
}
pub fn review_settle_secs(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, None, "review_settle_secs", cfg.policy.review_settle_secs)
}
pub fn boatswains(cfg: &Config, l: &impl Ledger) -> i64 {
    resolve_i64(l, None, "boatswains", cfg.policy.boatswains)
}
pub fn lookouts(cfg: &Config, l: &impl Ledger) -> i64 {
    resolve_i64(l, None, "lookouts", cfg.policy.lookouts)
}
pub fn self_lookouts(cfg: &Config, l: &impl Ledger) -> i64 {
    resolve_i64(l, None, "self_lookouts", cfg.policy.self_lookouts)
}
pub fn workers(cfg: &Config, l: &impl Ledger) -> i64 {
    resolve_i64(l, None, "workers", cfg.policy.workers)
}
pub fn sailors(cfg: &Config, l: &impl Ledger) -> i64 {
    resolve_i64(l, None, "sailors", cfg.policy.sailors)
}
/// The convoys whose work is seated first, by number, in order (`"2,4"`; `""` = none).
pub fn priority(cfg: &Config, l: &impl Ledger) -> Vec<i64> {
    setting(l, "priority").and_then(|v| convoy_numbers(&v)).unwrap_or_else(|| cfg.policy.priority.clone())
}

pub fn path_only(l: &impl Ledger) -> Vec<i64> {
    setting(l, "path_only").and_then(|v| convoy_numbers(&v)).unwrap_or_default()
}

/// The MRs reviewed first, by iid, in order (`"101,102"`; `""` = none): the lookouts take them
/// ahead of the oldest-first queue.
pub fn review_priority(l: &impl Ledger) -> Vec<i64> {
    setting(l, "review_priority").and_then(|v| mr_iids(&v)).unwrap_or_default()
}

/// Drop an MR that merged or closed from `review_priority`: no lookout reviews it again. A no-op
/// when it isn't listed, so the operator's list changes only by what left the forge.
pub fn drop_from_review_priority(l: &impl Ledger, iid: i64) -> anyhow::Result<()> {
    let listed = review_priority(l);
    if !listed.contains(&iid) {
        return Ok(());
    }
    let kept: Vec<String> = listed.iter().filter(|&&p| p != iid).map(i64::to_string).collect();
    l.setting_set("review_priority", &kept.join(","))?;
    tracing::info!("review_priority: !{iid} left the forge's open list, dropped");
    Ok(())
}

/// A comma-separated list of convoy numbers (`"2, 4"`, `"#2,#4"`); `""` is the empty list.
fn convoy_numbers(value: &str) -> Option<Vec<i64>> {
    numbers(value, '#')
}

/// A comma-separated list of MR iids (`"101, 102"`, `"!101,!102"`); `""` is the empty list.
fn mr_iids(value: &str) -> Option<Vec<i64>> {
    numbers(value, '!')
}

fn numbers(value: &str, sigil: char) -> Option<Vec<i64>> {
    value
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| v.trim_start_matches(sigil).parse::<i64>().ok().filter(|n| *n > 0))
        .collect()
}
pub fn review_rounds(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, None, "review_rounds", cfg.policy.review_rounds)
}
pub fn trial_rounds(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, None, "trial_rounds", cfg.policy.trial_rounds)
}
pub fn max_rulings(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, None, "max_rulings", cfg.policy.max_rulings)
}
pub fn refloat_secs(cfg: &Config, l: &impl Ledger) -> i64 {
    resolve_i64(l, None, "refloat_secs", cfg.refloat_secs)
}
pub fn refloats(cfg: &Config, l: &impl Ledger) -> u64 {
    resolve_u64(l, None, "refloats", cfg.refloats)
}
pub fn dry_run(cfg: &Config, l: &impl Ledger) -> bool {
    resolve_bool(l, Some("FLEET_DRY_RUN"), "dry_run", cfg.dry_run)
}
pub fn thresholds(cfg: &Config, l: &impl Ledger) -> LivenessThresholds {
    LivenessThresholds {
        active_secs: resolve_i64(l, Some("FLEET_ACTIVE_SECS"), "active_secs", cfg.active_secs),
        quiet_secs: resolve_i64(l, Some("FLEET_QUIET_SECS"), "quiet_secs", cfg.quiet_secs),
    }
}

pub fn line_policy(cfg: &Config, l: &impl Ledger) -> LinePolicy {
    LinePolicy {
        captain_sleep_secs: captain_sleep_secs(cfg, l),
        navigator_sleep_secs: navigator_sleep_secs(cfg, l),
        review_settle_secs: review_settle_secs(cfg, l),
        boatswains: boatswains(cfg, l),
        lookouts: lookouts(cfg, l),
        self_lookouts: self_lookouts(cfg, l),
        workers: workers(cfg, l),
        sailors: sailors(cfg, l),
        priority: priority(cfg, l),
        review_rounds: review_rounds(cfg, l),
        trial_rounds: trial_rounds(cfg, l),
        max_rulings: max_rulings(cfg, l),
    }
}

// ── the registry: the known, operator-tunable levers (drives validate + list) ──

/// A lever's value type — the one spot that knows `u64` vs `i64` vs `bool`, for `set` validation.
#[derive(Clone, Copy)]
enum Ty {
    U64,
    I64,
    Bool,
    Convoys,
    Mrs,
}

impl Ty {
    fn accepts(self, value: &str) -> bool {
        match self {
            Ty::U64 => value.parse::<u64>().is_ok(),
            Ty::I64 => value.parse::<i64>().is_ok(),
            Ty::Bool => config::parse_bool(value).is_some(),
            Ty::Convoys => convoy_numbers(value).is_some(),
            Ty::Mrs => mr_iids(value).is_some(),
        }
    }
    fn describe(self) -> &'static str {
        match self {
            Ty::U64 => "a non-negative integer",
            Ty::I64 => "an integer",
            Ty::Bool => "a boolean (true/false/1/0/on/off)",
            Ty::Convoys => "convoy numbers, comma-separated (\"2,4\"; \"\" for none)",
            Ty::Mrs => "MR iids, comma-separated (\"101,102\"; \"\" for none)",
        }
    }
}

struct Lever {
    key: &'static str,
    env: Option<&'static str>,
    ty: Ty,
}

/// The live levers an operator may `fleetc settings set`. Paths/binds/forge-target are
/// deliberately absent — structural, bound at startup. Add a toml-mirrored lever here + a
/// typed accessor above; a non-toml runtime lever just reads `resolve_*` directly.
const LEVERS: &[Lever] = &[
    Lever { key: "poll_secs", env: Some("FLEET_POLL_SECS"), ty: Ty::U64 },
    Lever { key: "sync_secs", env: Some("FLEET_SYNC_SECS"), ty: Ty::U64 },
    Lever { key: "reconcile_secs", env: Some("FLEET_RECONCILE_SECS"), ty: Ty::U64 },
    Lever { key: "captain_sleep_secs", env: Some("FLEET_CAPTAIN_SLEEP_SECS"), ty: Ty::U64 },
    Lever { key: "navigator_sleep_secs", env: None, ty: Ty::U64 },
    Lever { key: "boatswains", env: None, ty: Ty::I64 },
    Lever { key: "lookouts", env: None, ty: Ty::I64 },
    Lever { key: "self_lookouts", env: None, ty: Ty::I64 },
    Lever { key: "workers", env: None, ty: Ty::I64 },
    Lever { key: "sailors", env: None, ty: Ty::I64 },
    Lever { key: "priority", env: None, ty: Ty::Convoys },
    Lever { key: "path_only", env: None, ty: Ty::Convoys },
    Lever { key: "review_priority", env: None, ty: Ty::Mrs },
    Lever { key: "review_rounds", env: None, ty: Ty::U64 },
    Lever { key: "trial_rounds", env: None, ty: Ty::U64 },
    Lever { key: "review_settle_secs", env: None, ty: Ty::U64 },
    Lever { key: "max_rulings", env: None, ty: Ty::U64 },
    Lever { key: "refloat_secs", env: None, ty: Ty::I64 },
    Lever { key: "refloats", env: None, ty: Ty::U64 },
    Lever { key: "dry_run", env: Some("FLEET_DRY_RUN"), ty: Ty::Bool },
    Lever { key: "active_secs", env: Some("FLEET_ACTIVE_SECS"), ty: Ty::I64 },
    Lever { key: "quiet_secs", env: Some("FLEET_QUIET_SECS"), ty: Ty::I64 },
];

/// Validate a `settings set key value`: the key must be a known lever and the value must parse
/// as its type. A clear error otherwise — fleetd rejects at the write boundary, never silently.
pub fn validate(key: &str, value: &str) -> Result<(), String> {
    let lever = LEVERS
        .iter()
        .find(|l| l.key == key)
        .ok_or_else(|| format!("unknown live lever {key:?} (known: {})", lever_keys()))?;
    if lever.ty.accepts(value) {
        Ok(())
    } else {
        Err(format!("{key} expects {}, got {value:?}", lever.ty.describe()))
    }
}

fn lever_keys() -> String {
    LEVERS.iter().map(|l| l.key).collect::<Vec<_>>().join(", ")
}

/// One lever's resolved state for `fleetc settings list`: its effective value + where it came from.
#[derive(Debug, Serialize, PartialEq)]
pub struct LeverView {
    pub key: String,
    pub value: String,
    pub source: &'static str, // "env" | "setting" | "config"
}

/// Every lever's effective value + source — the `settings list` read. `source` answers "is my
/// change live?": `env` (a var shadows it), `setting` (a live override is in force), or `config`
/// (fleet.toml/default). Then each cog kind's provider, as fleetd loaded it (`provider.<kind>`):
/// read-only, a restart's to change, its env never shown.
pub fn report(cfg: &Config, l: &impl Ledger) -> Vec<LeverView> {
    let providers = domain::CrewKind::ALL.map(|k| LeverView {
        key: format!("provider.{}", k.as_str()),
        value: cfg.provider_of(k.as_str()).to_string(),
        source: "config",
    });
    LEVERS
        .iter()
        .map(|lever| {
            let source = if lever.env.map(|e| std::env::var(e).is_ok()).unwrap_or(false) {
                "env"
            } else if setting(l, lever.key).is_some() {
                "setting"
            } else {
                "config"
            };
            LeverView { key: lever.key.into(), value: value_of(cfg, l, lever.key), source }
        })
        .chain(providers)
        .collect()
}

/// Map a lever key to its typed effective value (the one place key→accessor is enumerated).
fn value_of(cfg: &Config, l: &impl Ledger, key: &str) -> String {
    match key {
        "poll_secs" => poll_secs(cfg, l).to_string(),
        "sync_secs" => sync_secs(cfg, l).to_string(),
        "reconcile_secs" => reconcile_secs(cfg, l).to_string(),
        "captain_sleep_secs" => captain_sleep_secs(cfg, l).to_string(),
        "navigator_sleep_secs" => navigator_sleep_secs(cfg, l).to_string(),
        "boatswains" => boatswains(cfg, l).to_string(),
        "lookouts" => lookouts(cfg, l).to_string(),
        "self_lookouts" => self_lookouts(cfg, l).to_string(),
        "workers" => workers(cfg, l).to_string(),
        "sailors" => sailors(cfg, l).to_string(),
        "priority" => priority(cfg, l).iter().map(i64::to_string).collect::<Vec<_>>().join(","),
        "path_only" => path_only(l).iter().map(i64::to_string).collect::<Vec<_>>().join(","),
        "review_priority" => review_priority(l).iter().map(i64::to_string).collect::<Vec<_>>().join(","),
        "review_rounds" => review_rounds(cfg, l).to_string(),
        "trial_rounds" => trial_rounds(cfg, l).to_string(),
        "review_settle_secs" => review_settle_secs(cfg, l).to_string(),
        "max_rulings" => max_rulings(cfg, l).to_string(),
        "refloat_secs" => refloat_secs(cfg, l).to_string(),
        "refloats" => refloats(cfg, l).to_string(),
        "dry_run" => dry_run(cfg, l).to_string(),
        "active_secs" => thresholds(cfg, l).active_secs.to_string(),
        "quiet_secs" => thresholds(cfg, l).quiet_secs.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ledger::SqliteLedger;

    /// A Config with known base values to resolve against.
    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn precedence_is_base_then_setting_then_env() {
        let l = SqliteLedger::in_memory().unwrap();
        let c = cfg();
        // nothing set → the base (default) wins.
        assert_eq!(poll_secs(&c, &l), c.poll_secs);
        // a live setting overrides the base.
        l.setting_set("poll_secs", "9").unwrap();
        assert_eq!(poll_secs(&c, &l), 9);
        // env beats the setting (process-pinned override on top).
        std::env::set_var("FLEET_POLL_SECS", "11");
        assert_eq!(poll_secs(&c, &l), 11);
        std::env::remove_var("FLEET_POLL_SECS");
        // and removing env falls back to the setting again.
        assert_eq!(poll_secs(&c, &l), 9);
    }

    #[test]
    fn dry_run_resolves_as_a_bool_lever() {
        let l = SqliteLedger::in_memory().unwrap();
        let c = cfg();
        assert_eq!(dry_run(&c, &l), c.dry_run);
        l.setting_set("dry_run", "true").unwrap();
        assert!(dry_run(&c, &l), "a live setting flips the mode without a restart");
    }

    #[test]
    fn validate_checks_membership_and_type() {
        assert!(validate("poll_secs", "30").is_ok());
        assert!(validate("dry_run", "on").is_ok());
        assert!(validate("active_secs", "-5").is_ok(), "i64 lever accepts a signed value");
        assert!(validate("poll_secs", "soon").is_err(), "u64 lever rejects non-numeric");
        assert!(validate("dry_run", "maybe").is_err(), "bool lever rejects a non-bool");
        assert!(validate("bogus", "1").is_err(), "unknown lever rejected");
        assert!(validate("priority", "2, #4").is_ok() && validate("priority", "").is_ok());
        assert!(validate("priority", "2,x").is_err() && validate("priority", "0").is_err(), "convoy numbers only");
    }

    #[test]
    fn review_priority_resolves_as_an_mr_list() {
        let l = SqliteLedger::in_memory().unwrap();
        assert!(review_priority(&l).is_empty(), "none by default");
        assert!(validate("review_priority", "101, !102").is_ok() && validate("review_priority", "").is_ok());
        assert!(validate("review_priority", "101,x").is_err() && validate("review_priority", "0").is_err(), "MR iids only");
        l.setting_set("review_priority", "!101,102").unwrap();
        assert_eq!(review_priority(&l), [101, 102]);
    }

    #[test]
    fn a_departed_mr_drops_out_of_review_priority_and_the_rest_keep_their_order() {
        let l = SqliteLedger::in_memory().unwrap();
        drop_from_review_priority(&l, 7).unwrap();
        assert_eq!(setting(&l, "review_priority"), None, "nothing set: nothing written");
        l.setting_set("review_priority", "3,1,2").unwrap();
        drop_from_review_priority(&l, 9).unwrap();
        assert_eq!(review_priority(&l), [3, 1, 2], "not listed: untouched");
        drop_from_review_priority(&l, 1).unwrap();
        assert_eq!(review_priority(&l), [3, 2]);
    }

    #[test]
    fn priority_resolves_as_a_convoy_list() {
        let l = SqliteLedger::in_memory().unwrap();
        let c = Config { policy: LinePolicy { priority: vec![3], ..cfg().policy }, ..cfg() };
        assert_eq!(priority(&c, &l), [3]);
        l.setting_set("priority", "2,#4").unwrap();
        assert_eq!(priority(&c, &l), [2, 4]);
        l.setting_set("priority", "").unwrap();
        assert!(priority(&c, &l).is_empty(), "a live empty list clears the file's");
    }

    #[test]
    fn report_labels_each_levers_source() {
        let l = SqliteLedger::in_memory().unwrap();
        let c = cfg();
        l.setting_set("sync_secs", "120").unwrap();
        let r = report(&c, &l);
        let sync = r.iter().find(|v| v.key == "sync_secs").unwrap();
        assert_eq!((sync.value.as_str(), sync.source), ("120", "setting"));
        let poll = r.iter().find(|v| v.key == "poll_secs").unwrap();
        assert_eq!(poll.source, "config", "an untouched lever reports its config base");
    }

    #[test]
    fn report_shows_each_cog_kinds_provider_and_no_env() {
        let l = SqliteLedger::in_memory().unwrap();
        let c: Config = toml::from_str("provider = \"bedrock\"\n[cogs]\nadmiral = \"local\"\n[providers.bedrock]\nAWS_PROFILE = \"p\"\n").unwrap();
        let r = report(&c, &l);
        let of = |k: &str| r.iter().find(|v| v.key == format!("provider.{k}")).map(|v| v.value.as_str());
        assert_eq!((of("worker"), of("admiral")), (Some("bedrock"), Some("local")), "the fleet-wide one, else [cogs]'s");
        assert!(r.iter().all(|v| !v.value.contains("AWS_PROFILE")), "a provider's env is never shown");
        assert!(validate("provider.worker", "local").is_err(), "read-only: not a live lever");
    }
}
