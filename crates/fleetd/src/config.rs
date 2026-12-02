//! fleetd config — the STARTUP base. Precedence: **built-in defaults < config file
//! (TOML) < env vars**, folded into one `Config` at launch. Defaults mean it runs with
//! zero config; the file is for persistent tuning without a recompile; env vars are
//! per-run overrides.
//!
//! The LIVE overlay (the `settings` module) sits on top: a lever an operator patches at
//! runtime resolves `base(this) < setting < env` and takes effect with no restart — so the
//! full precedence is **defaults < toml < settings < env**. This file owns the base; a
//! live lever reads its `self.<field>` here as the fall-through.
//!
//! Consolidates what used to be scattered `env::var` calls + hardcoded consts into
//! one place, injected at startup. Extend by adding a field + a default + (optionally)
//! an env override — the same pattern serves every future lever.

use anyhow::{ensure, Context, Result};
use domain::LivenessThresholds;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)] // any field absent from the TOML falls back to Default::default()
pub struct Config {
    pub poll_secs: u64,
    pub sync_secs: u64,
    pub reconcile_secs: u64,
    /// How long a convoy rests between captain passes, counted from the last captain's finish.
    pub captain_sleep_secs: u64,
    /// A navigator's least rest between passes, counted from the last one's finish: it passes only
    /// once its convoy moved since, and has rested this long.
    pub navigator_sleep_secs: u64,
    /// How many boatswains may sit at once, each grooming a ticket its captain held as not Ready:
    /// -1 = no cap, 0 = none convened.
    pub boatswains: i64,
    /// How many lookouts may review allied MRs at once, one MR each: -1 = no cap, 0 = none.
    pub lookouts: i64,
    /// How many lookouts may review our own MRs at once (a worker's `review`), apart from the
    /// allies' cap: -1 = no cap (the default), 0 = none.
    pub self_lookouts: i64,
    /// How many workers may run at once: -1 = no cap (the default), 0 = none. A spawn or heal past
    /// it waits for a seat, the critical paths first.
    pub workers: i64,
    /// How many sailors may run at once, as `workers`.
    pub sailors: i64,
    /// The convoys, by number, whose work takes a worker's or sailor's seat first, in this order:
    /// their own tickets and every ticket their goal waits on, in any convoy. Empty = none.
    pub priority: Vec<i64>,
    /// Review rounds a worker gets on its MR: past them with threads still open, it escalates.
    pub review_rounds: u64,
    /// Red pipelines a worker gets on its MR: at that many, it escalates instead of repairing.
    pub trial_rounds: u64,
    /// How long an MR must hold still before the fleet acts on it: its review threads, before a
    /// sailor answers them (a reviewer may be mid-review); an ally's head, before a lookout reviews it
    /// (its author may push again). 0 = at once.
    pub review_settle_secs: u64,
    /// Rulings a ticket may need from the operator, since it was last weighed, before its sailors
    /// stop: at that many, reconcile anchors it and escalates it to the operator instead of a sweep.
    pub max_rulings: u64,
    /// How long a cog's pane must sit quiet, its last turn ended on an API error, before fleetd
    /// refloats it (sends `Please continue.`): the first try's wait, each next one ×3.
    pub refloat_secs: i64,
    /// Refloats a cog gets per aground run (since it last reported); past them, the health check
    /// names it. 0 = never refloat.
    pub refloats: u64,
    /// The project's own review skill (its name, e.g. `mr-review`, run as `/<name> <iid>` from the
    /// project's `.claude/skills/`), which every lookout runs. Unset = the kit's `/fleet-review`.
    pub review_skill: Option<String>,
    /// The project's own grooming skill (its name, e.g. `groom-ticket`, in the checkout's
    /// `.claude/skills/`), which a boatswain runs on each ticket it grooms. Unset = the kit's
    /// `/fleet-ready-done` alone.
    pub groom_skill: Option<String>,
    /// The project's own readiness check (its name, e.g. `assess-ticket`): read-only, run on a ticket
    /// before it's dispatched (the captain) and when it's groomed (`/fleet-groom-convoy`), so Ready
    /// means one thing in both. Unset = `/fleet-ready-done` alone.
    pub assess_skill: Option<String>,
    /// The project's own critical-path analysis (its name, e.g. `assess-epic`): read-only, run on a
    /// convoy's epic when its critical path is groomed (`/fleet-groom-convoy`), to find the
    /// minimum the goal needs. Unset = `/fleet-groom-convoy`'s own edge rules alone.
    pub path_skill: Option<String>,
    /// The project's own ticket-filing skill (its name, e.g. `create-jira-ticket`), which
    /// `/fleet-commission` files through: the captain's, the boatswain's, the admiral's and the
    /// operator's tickets alike. Unset = `/fleet-commission`'s own draft to `/fleet-ready-done`.
    pub create_skill: Option<String>,
    pub substrate_skill: Option<String>,
    pub ci_retries: u32,
    /// The tender: the standing convoy (its epic's key) that carries the fixes the whole fleet waits
    /// on. Required: preflight refuses to come online without it, fleetd opens it at boot, its
    /// tickets are seated first, and a cog names it `tender` wherever a convoy goes.
    pub tender: Option<String>,
    /// Reconcile mode: false (default, post-cutover) = apply the plan through the ports — fleetd
    /// drives the line; true = compute + log only, execute nothing (the parity look, opt in via
    /// `FLEET_DRY_RUN=true`). Flip via config/env, no recompile.
    pub dry_run: bool,
    pub active_secs: i64,
    pub quiet_secs: i64,
    /// `[forge]` — whose MRs form the armada. Deployment-specific: no default project, so
    /// `load` fails fast without one.
    pub forge: ForgeConfig,
    /// `[tracker]` — where tickets live. Deployment-specific: no default, `load` fails fast.
    pub tracker: TrackerConfig,
    /// The OTLP/HTTP receiver bind addr (the telemetry DB lives in the project's `.fleet/`).
    pub otel_addr: String,
    /// The fleet-wide default provider every cog launches under, by name (e.g. `"bedrock"`);
    /// `[cogs]` overrides it per cog kind. `"local"` (the default) is reserved: it carries no env,
    /// whatever `claude`'s own host config does. Any other name must name a `[providers.<name>]`
    /// table, checked by `validate`.
    pub provider: String,
    /// `[cogs]` — a cog kind (`worker`, `sailor`, `hand`, `captain`, `lookout`, `admiral`) to the
    /// provider it launches under, overriding `provider` for that kind alone.
    pub cogs: BTreeMap<String, String>,
    /// `[providers.<name>]` — the env vars that provider's cogs launch with, e.g.
    /// `[providers.bedrock]` carrying `CLAUDE_CODE_USE_BEDROCK`, `AWS_PROFILE`, `AWS_REGION`,
    /// `ANTHROPIC_MODEL`. Composed onto the launch line as `KEY=VAL` prefixes, in key order (a
    /// `BTreeMap`), so the composed line is deterministic across runs.
    pub providers: BTreeMap<String, BTreeMap<String, String>>,
    pub effort: Option<Effort>,
    pub efforts: BTreeMap<String, Effort>,
    pub grafana: Option<GrafanaConfig>,
    /// `[project]` — the product's main checkout, which owns the ticket worktrees and the lookouts'
    /// review worktrees (`review/`, beside it). Captains carry no worktree, so they launch here.
    pub project: ProjectConfig,
}

/// `[project]` in fleet.toml — the product's main checkout. A relative `path` resolves against
/// the project folder (fleet.toml's directory), so `projects/<name>/main` is just `path = "main"`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    pub path: String,
    /// The command that prunes the checkout's build caches, which every worktree shares (e.g.
    /// `cargo sweep --time 7 .`): fleetd runs it there once a day. `None` = nothing is pruned.
    pub prune: Option<String>,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self { path: "main".into(), prune: None }
    }
}

/// `[forge]` in fleet.toml — which forge adapter, the project on it, and the merge policy.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ForgeConfig {
    pub kind: Option<ForgeKind>,
    /// The forge's project: GitLab's numeric project id, or GitHub's `owner/repo`.
    pub project: String,
    /// Whether the fleet merges: true = `fleetc arm` sets the MR to merge once its gates pass;
    /// false = arm refuses and the operator merges on the forge (e.g. a GitHub repo where arming
    /// without required checks merges at once).
    pub auto_merge: bool,
}

impl Default for ForgeConfig {
    fn default() -> Self {
        Self { kind: None, project: String::new(), auto_merge: true }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    Gitlab,
    Github,
}

/// `[tracker]` in fleet.toml — which tracker adapter, its project, and the adapter's own settings.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TrackerConfig {
    pub kind: Option<TrackerKind>,
    /// The tracker's project. For Jira its key is also the ticket key prefix (`PROJ` → `PROJ-12`).
    pub project: String,
    /// Jira: a label a worker's claim adds to the ticket (a team convention); `None` = no label.
    pub claim_label: Option<String>,
    /// Jira: the story-points field's id (e.g. `customfield_10004`), for `fleetc ticket --points`.
    pub points_field: Option<String>,
    /// Filesystem: the folder of ticket files, relative to the project folder (default `tickets`).
    pub path: Option<String>,
    /// Filesystem: who "me" is — a claim assigns this user (default: `git config user.name`).
    pub user: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GrafanaConfig {
    pub source_user: String,
    pub repo: String,
    pub endpoint: String,
    pub tenant: String,
    pub export_secs: u64,
}

impl Default for GrafanaConfig {
    fn default() -> Self {
        Self {
            source_user: String::new(),
            repo: String::new(),
            endpoint: "https://otel-gateway.example.internal".into(),
            tenant: "agent-factory".into(),
            export_secs: 60,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rig {
    pub env: String,
    pub effort: Option<Effort>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerKind {
    Jira,
    Filesystem,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            poll_secs: 5,
            sync_secs: 300,
            reconcile_secs: 60,
            captain_sleep_secs: 900,
            navigator_sleep_secs: 3600,
            boatswains: 3,
            lookouts: 3,
            self_lookouts: -1,
            workers: -1,
            sailors: -1,
            priority: Vec::new(),
            review_rounds: 5,
            trial_rounds: 5,
            review_settle_secs: 300,
            max_rulings: 6,
            refloat_secs: 300,
            refloats: 3,
            review_skill: None,
            groom_skill: None,
            assess_skill: None,
            path_skill: None,
            create_skill: None,
            substrate_skill: None,
            ci_retries: 1,
            tender: None,
            dry_run: false,
            active_secs: domain::LIVENESS_ACTIVE_SECS,
            quiet_secs: domain::LIVENESS_QUIET_SECS,
            forge: ForgeConfig::default(),
            tracker: TrackerConfig::default(),
            otel_addr: "127.0.0.1:4318".into(),
            provider: "local".into(),
            cogs: BTreeMap::new(),
            providers: BTreeMap::new(),
            effort: None,
            efforts: BTreeMap::new(),
            grafana: None,
            project: ProjectConfig::default(),
        }
    }
}

impl Config {
    /// The project's fleet.toml over the defaults, overlaid by env vars — then validated. A
    /// malformed file or a missing `[forge]` is fatal: fleetd never runs on a guessed target. Runtime
    /// paths aren't config: they're the project's `.fleet/` (`wire::Project`).
    pub fn load(project: &wire::Project) -> Result<Self> {
        let path = project.config();
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut c: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if let Some(v) = env_num("FLEET_POLL_SECS") {
            c.poll_secs = v;
        }
        if let Some(v) = env_num("FLEET_SYNC_SECS") {
            c.sync_secs = v;
        }
        if let Some(v) = env_num("FLEET_RECONCILE_SECS") {
            c.reconcile_secs = v;
        }
        if let Some(v) = env_num("FLEET_CAPTAIN_SLEEP_SECS") {
            c.captain_sleep_secs = v;
        }
        if let Some(v) = env_bool("FLEET_DRY_RUN") {
            c.dry_run = v;
        }
        if let Some(v) = env_num("FLEET_ACTIVE_SECS") {
            c.active_secs = v as i64;
        }
        if let Some(v) = env_num("FLEET_QUIET_SECS") {
            c.quiet_secs = v as i64;
        }
        if let Ok(v) = std::env::var("FLEET_FORGE_PROJECT") {
            c.forge.project = v;
        }
        if let Ok(v) = std::env::var("FLEET_TRACKER_PROJECT") {
            c.tracker.project = v;
        }
        if let Ok(v) = std::env::var("FLEET_OTEL_ADDR") {
            c.otel_addr = v;
        }
        c.project.path = resolve_project(&c.project.path, &project.root);
        let tickets = c.tracker.path.as_deref().unwrap_or("tickets");
        c.tracker.path = Some(resolve_project(tickets, &project.root));
        c.validate()?;
        Ok(c)
    }

    fn validate(&self) -> Result<()> {
        let path = wire::Project::CONFIG;
        ensure!(self.forge.kind.is_some(), "{path}: [forge] kind is required (\"gitlab\" or \"github\")");
        ensure!(!self.forge.project.is_empty(), "{path}: [forge] project is required (or FLEET_FORGE_PROJECT)");
        if self.forge.kind == Some(ForgeKind::Github) {
            let parts: Vec<&str> = self.forge.project.split('/').collect();
            ensure!(
                parts.len() == 2 && parts.iter().all(|p| !p.is_empty()),
                "{path}: [forge] project must be \"owner/repo\" for github, got {:?}",
                self.forge.project
            );
        }
        ensure!(self.tracker.kind.is_some(), "{path}: [tracker] kind is required (\"jira\" or \"filesystem\")");
        ensure!(
            domain::is_key_prefix(&self.tracker.project),
            "{path}: [tracker] project must be a key prefix like \"PROJ\" (or FLEET_TRACKER_PROJECT), got {:?}",
            self.tracker.project
        );
        for name in std::iter::once(self.provider.as_str()).chain(self.cogs.values().map(String::as_str)) {
            ensure!(
                name == "local" || self.providers.contains_key(name),
                "{path}: provider {name:?} has no [providers.{name}] table"
            );
        }
        if let Some(g) = &self.grafana {
            ensure!(!g.source_user.is_empty() && g.source_user == g.source_user.to_lowercase(), "{path}: [grafana] source_user must be the lowercase GitLab username, got {:?}", g.source_user);
            ensure!(!g.repo.is_empty(), "{path}: [grafana] repo must name the project's short slug (e.g. \"mady\")");
            let loopback = ["http://127.0.0.1:", "http://localhost:"].iter().any(|p| g.endpoint.starts_with(p));
            ensure!(
                (g.endpoint.starts_with("https://") || loopback) && !g.endpoint.ends_with('/'),
                "{path}: [grafana] endpoint must be the gateway's https:// URL, or a relay's http:// on loopback, no trailing slash, got {:?}",
                g.endpoint
            );
            ensure!(g.export_secs > 0, "{path}: [grafana] export_secs must be positive");
        }
        if let Some(s) = &self.substrate_skill {
            ensure!(!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)), "{path}: substrate_skill must be a skill's name, got {s:?}");
        }
        for kind in self.efforts.keys() {
            ensure!(domain::CrewKind::parse(kind).is_some(), "{path}: [efforts] {kind:?} is not a cog kind");
        }
        Ok(())
    }

    /// The env-var prefix (`"KEY=VAL "`, one per var, in key order) a cog of `kind` launches with:
    /// `[cogs]`'s entry for it, else the fleet-wide `provider`. `"local"` (the default) names no
    /// `[providers]` table, so it always resolves to no env.
    pub fn provider_env(&self, kind: &str) -> String {
        provider_env(&self.provider, &self.cogs, &self.providers, kind)
    }

    pub fn rig(&self, kind: &str) -> Rig {
        rig(&self.provider, &self.cogs, &self.providers, self.effort, &self.efforts, self.substrate_skill.as_deref(), kind)
    }

    /// The provider a cog of `kind` launches under, by name: `[cogs]`'s entry for it, else `provider`.
    pub fn provider_of(&self, kind: &str) -> &str {
        provider_of(&self.provider, &self.cogs, kind)
    }

    /// The ticket key prefix — how branches, MR titles, and keys name a ticket. For Jira it is
    /// the project key; a tracker with its own key scheme would supply its own here.
    pub fn ticket_prefix(&self) -> &str {
        &self.tracker.project
    }

    pub fn thresholds(&self) -> LivenessThresholds {
        LivenessThresholds { active_secs: self.active_secs, quiet_secs: self.quiet_secs }
    }
}

/// A relative `[project] path` is relative to the project folder. Not canonicalized — the
/// checkout may not exist yet (preflight reports that, with the clone command).
fn resolve_project(path: &str, root: &std::path::Path) -> String {
    root.join(path).to_string_lossy().into_owned() // an absolute `path` replaces `root`
}

/// Shared by `Config::provider_env` and reconcile's `Levers`, which carries the same three fields
/// forward from `cfg` so a reconcile pass resolves a cog's launch env without reaching for `Config`.
pub(crate) fn provider_env(provider: &str, cogs: &BTreeMap<String, String>, providers: &BTreeMap<String, BTreeMap<String, String>>, kind: &str) -> String {
    providers.get(provider_of(provider, cogs, kind)).map(|vars| vars.iter().map(|(k, v)| format!("{k}={v} ")).collect()).unwrap_or_default()
}

pub(crate) fn rig(
    provider: &str,
    cogs: &BTreeMap<String, String>,
    providers: &BTreeMap<String, BTreeMap<String, String>>,
    effort: Option<Effort>,
    efforts: &BTreeMap<String, Effort>,
    substrate_skill: Option<&str>,
    kind: &str,
) -> Rig {
    let mut env = provider_env(provider, cogs, providers, kind);
    if let Some(s) = substrate_skill.filter(|_| matches!(kind, "worker" | "sailor" | "hand")) {
        env.push_str(&format!("FLEET_SUBSTRATE_SKILL={s} "));
    }
    Rig { env, effort: efforts.get(kind).copied().or(effort) }
}

fn provider_of<'a>(provider: &'a str, cogs: &'a BTreeMap<String, String>, kind: &str) -> &'a str {
    cogs.get(kind).map(String::as_str).unwrap_or(provider)
}

/// Read a numeric env var. `pub(crate)` so the live `settings` overlay resolves env the same way.
pub(crate) fn env_num(var: &str) -> Option<u64> {
    std::env::var(var).ok().and_then(|s| s.parse().ok())
}

/// Read a boolean env var (via `parse_bool`). `pub(crate)` for the `settings` overlay.
pub(crate) fn env_bool(var: &str) -> Option<bool> {
    parse_bool(&std::env::var(var).ok()?)
}

/// Parse a boolean: 1/0, true/false, yes/no, on/off (case-insensitive). Shared by env + settings
/// parsing so both accept the same spellings.
pub(crate) fn parse_bool(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let c = Config::default();
        assert_eq!(c.poll_secs, 5);
        assert_eq!(c.sync_secs, 300);
        assert_eq!(c.reconcile_secs, 60);
        assert_eq!(c.captain_sleep_secs, 900);
        assert!(!c.dry_run, "live is the default post-cutover (dry-run is opt-in)");
        assert_eq!(c.active_secs, 120);
        assert_eq!(c.quiet_secs, 1800);
        assert_eq!(c.otel_addr, "127.0.0.1:4318");
    }

    #[test]
    fn toml_overrides_only_the_present_fields() {
        // A partial config file: present fields win, absent fields keep defaults.
        let c: Config = toml::from_str("poll_secs = 9\nactive_secs = 42\n").unwrap();
        assert_eq!(c.poll_secs, 9); // from file
        assert_eq!(c.active_secs, 42); // from file
        assert_eq!(c.sync_secs, 300); // default preserved
        assert_eq!(c.quiet_secs, 1800); // default preserved
        assert!(!c.dry_run); // default preserved (absent from the file)
    }

    const FORGE: &str = "[forge]\nkind = \"gitlab\"\nproject = \"42\"\n";
    const TRACKER: &str = "[tracker]\nkind = \"jira\"\nproject = \"PROJ\"\n";

    #[test]
    fn forge_table_parses_and_validates() {
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}")).unwrap();
        assert_eq!(c.forge.kind, Some(ForgeKind::Gitlab));
        assert_eq!(c.forge.project, "42");
        assert!(c.validate().is_ok());
    }

    #[test]
    fn forge_auto_merge_defaults_on_and_can_be_turned_off() {
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}")).unwrap();
        assert!(c.forge.auto_merge, "the fleet arms unless the deployment says otherwise");
        let c: Config = toml::from_str(&format!("{FORGE}auto_merge = false\n{TRACKER}")).unwrap();
        assert!(!c.forge.auto_merge);
    }

    #[test]
    fn tracker_table_parses_with_an_optional_claim_label() {
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}")).unwrap();
        assert_eq!((c.tracker.kind, c.ticket_prefix()), (Some(TrackerKind::Jira), "PROJ"));
        assert_eq!(c.tracker.claim_label, None, "no label unless configured");
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}claim_label = \"Team-X\"\n")).unwrap();
        assert_eq!(c.tracker.claim_label.as_deref(), Some("Team-X"));
    }

    #[test]
    fn filesystem_tracker_parses_with_its_folder_and_user() {
        let c: Config = toml::from_str(&format!("{FORGE}[tracker]\nkind = \"filesystem\"\nproject = \"ARMT\"\nuser = \"me\"\n")).unwrap();
        assert_eq!((c.tracker.kind, c.ticket_prefix(), c.tracker.user.as_deref()), (Some(TrackerKind::Filesystem), "ARMT", Some("me")));
        assert!(c.validate().is_ok());
    }

    #[test]
    fn tracker_is_required_and_its_project_must_be_a_key_prefix() {
        let c: Config = toml::from_str(FORGE).unwrap();
        assert!(c.validate().is_err(), "no [tracker]");
        let c: Config = toml::from_str(&format!("{FORGE}[tracker]\nkind = \"jira\"\nproject = \"proj x\"\n")).unwrap();
        assert!(c.validate().is_err(), "a project that can't prefix a key");
    }

    #[test]
    fn forge_is_required() {
        // No built-in default target: the empty config, or a kind without a project, fails.
        assert!(Config::default().validate().is_err());
        let c: Config = toml::from_str(&format!("[forge]\nkind = \"gitlab\"\n{TRACKER}")).unwrap();
        assert!(c.validate().is_err(), "a forge without a project");
    }

    #[test]
    fn github_forge_needs_an_owner_repo_project() {
        let gh = |project: &str| format!("[forge]\nkind = \"github\"\nproject = \"{project}\"\n{TRACKER}");
        let c: Config = toml::from_str(&gh("me/armada-test")).unwrap();
        assert_eq!(c.forge.kind, Some(ForgeKind::Github));
        assert!(c.validate().is_ok());
        let c: Config = toml::from_str(&gh("12345678")).unwrap();
        assert!(c.validate().is_err(), "a GitLab-style id isn't a GitHub repo");
    }

    #[test]
    fn unknown_forge_kind_is_a_parse_error() {
        assert!(toml::from_str::<Config>("[forge]\nkind = \"bitbucket\"\nproject = \"1\"\n").is_err());
    }

    #[test]
    fn project_path_resolves_against_the_project_folder() {
        let root = std::path::Path::new("/r/projects/p");
        assert_eq!(resolve_project("/abs/checkout", root), "/abs/checkout");
        assert_eq!(resolve_project("main", root), "/r/projects/p/main");
    }

    #[test]
    fn dry_run_can_be_turned_on_in_the_file() {
        let c: Config = toml::from_str("dry_run = true\n").unwrap();
        assert!(c.dry_run, "the parity look is opt-in via config/env");
    }

    #[test]
    fn provider_defaults_to_local_with_no_env() {
        let c = Config::default();
        assert_eq!(c.provider, "local");
        assert_eq!(c.provider_env("worker"), "", "local carries no env, by default");
    }

    const BEDROCK: &str = "[providers.bedrock]\nCLAUDE_CODE_USE_BEDROCK = \"1\"\nAWS_REGION = \"us-west-2\"\n";

    #[test]
    fn a_named_provider_composes_its_env_in_key_order() {
        let c: Config = toml::from_str(&format!("provider = \"bedrock\"\n{BEDROCK}")).unwrap();
        assert_eq!(c.provider_env("worker"), "AWS_REGION=us-west-2 CLAUDE_CODE_USE_BEDROCK=1 ", "BTreeMap: key order, so it's deterministic");
    }

    #[test]
    fn a_cog_override_wins_over_the_fleet_wide_provider() {
        let c: Config = toml::from_str(&format!("provider = \"local\"\n[cogs]\nworker = \"bedrock\"\n{BEDROCK}")).unwrap();
        assert_eq!(c.provider_env("worker"), "AWS_REGION=us-west-2 CLAUDE_CODE_USE_BEDROCK=1 ");
        assert_eq!(c.provider_env("sailor"), "", "untouched by [cogs]: falls back to the fleet-wide local");
    }

    #[test]
    fn an_unknown_provider_name_fails_validation() {
        let c: Config = toml::from_str(&format!("provider = \"bedrock\"\n{FORGE}{TRACKER}")).unwrap();
        assert!(c.validate().is_err(), "bedrock named but no [providers.bedrock] table");
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}[cogs]\nworker = \"bedrock\"\n")).unwrap();
        assert!(c.validate().is_err(), "same, via a [cogs] override");
    }

    #[test]
    fn grafana_is_off_unless_its_table_is_there_and_names_a_lowercase_user() {
        assert!(Config::default().grafana.is_none());
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}[grafana]\nsource_user = \"me\"\nrepo = \"mady\"\n")).unwrap();
        assert!(c.validate().is_ok());
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}[grafana]\nsource_user = \"Me\"\nrepo = \"mady\"\n")).unwrap();
        assert!(c.validate().is_err(), "Grafana's labels are case-sensitive: one user, one spelling");
        let g = Config::default().grafana.unwrap_or_default();
        assert_eq!((g.endpoint.as_str(), g.tenant.as_str(), g.export_secs), ("https://otel-gateway.example.internal", "agent-factory", 60));
        let at = |endpoint: &str| toml::from_str::<Config>(&format!("{FORGE}{TRACKER}[grafana]\nsource_user = \"me\"\nrepo = \"mady\"\nendpoint = \"{endpoint}\"\n")).unwrap().validate();
        assert!(at("http://127.0.0.1:47796").is_ok(), "a relay on loopback");
        assert!(at("http://otel-gateway.example.internal").is_err(), "plain http leaves the host only through a relay");
        assert!(at("https://otel-gateway.example.internal/").is_err(), "no trailing slash");
    }

    #[test]
    fn the_cogs_that_repair_ci_learn_the_projects_substrate_skill() {
        let c: Config = toml::from_str(&format!("substrate_skill = \"ci-substrate\"\n{FORGE}{TRACKER}")).unwrap();
        assert!(c.validate().is_ok());
        assert_eq!(c.rig("sailor").env, "FLEET_SUBSTRATE_SKILL=ci-substrate ");
        assert_eq!(c.rig("worker").env, "FLEET_SUBSTRATE_SKILL=ci-substrate ");
        assert_eq!(c.rig("captain").env, "", "a captain never repairs CI");
        let bad: Config = toml::from_str(&format!("substrate_skill = \"x; rm -rf /\"\n{FORGE}{TRACKER}")).unwrap();
        assert!(bad.validate().is_err(), "it reaches the shell: a name only");
        assert_eq!(Config::default().ci_retries, 1);
    }

    #[test]
    fn no_effort_is_set_unless_configured() {
        assert_eq!(Config::default().rig("worker").effort, None, "claude picks its own");
    }

    #[test]
    fn a_cog_effort_wins_over_the_fleet_wide_effort() {
        let c: Config = toml::from_str(&format!("effort = \"high\"\n{FORGE}{TRACKER}[efforts]\nlookout = \"xhigh\"\n")).unwrap();
        assert!(c.validate().is_ok());
        assert_eq!(c.rig("lookout").effort, Some(Effort::Xhigh));
        assert_eq!(c.rig("sailor").effort, Some(Effort::High), "untouched by [efforts]: the fleet-wide effort");
    }

    #[test]
    fn an_unknown_effort_or_cog_kind_is_refused() {
        assert!(toml::from_str::<Config>("effort = \"extreme\"\n").is_err(), "not a level claude takes");
        let c: Config = toml::from_str(&format!("{FORGE}{TRACKER}[efforts]\npirate = \"high\"\n")).unwrap();
        assert!(c.validate().is_err(), "a typo'd kind would silently never apply");
    }
}
