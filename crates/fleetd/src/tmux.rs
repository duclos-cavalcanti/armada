//! The `tmux` SessionHost driver — shells out to `tmux` (PLAN: the CLI holds the
//! auth/lore, so we reuse it rather than reimplement it). Swap this impl for a
//! `DockerSessionHost`/`SshSessionHost` later without touching `core`/`fleetd`.

use crate::proc::OutputWithin;
use anyhow::{ensure, Result};
use domain::ports::SessionHost;
use domain::TicketKey;
use std::path::Path;
use std::process::{Command, Output};

/// Spawns cogs as detached tmux sessions (shelling to the external `tmux` CLI), injecting the
/// per-cog OpenTelemetry *attribution* at spawn. The static OTEL env (enable + endpoint + interval)
/// lives in `~/.claude/settings.json` `env`, so it covers EVERY claude session (fleet + one-off);
/// only the attribution — which a static settings map can't vary per session — is injected here.
/// Each cog's `TMPDIR` is the project's `scratch` folder, beside the ledger, so its scratch and
/// Claude Code's own stay off a host's system temp dir. Liveness/kill/send also shell to tmux.
pub struct TmuxHost {
    scratch: Option<std::path::PathBuf>,
}

impl TmuxHost {
    pub fn new() -> Self {
        TmuxHost { scratch: None }
    }

    pub fn with_scratch(scratch: std::path::PathBuf) -> Self {
        TmuxHost { scratch: Some(scratch) }
    }
}

impl TmuxHost {
    fn session_env(&self, name: &str) -> Vec<(&'static str, String)> {
        let mut env = otel_attribution(name);
        env.extend(self.scratch.as_ref().map(|s| ("TMPDIR", s.display().to_string())));
        env
    }
}

impl Default for TmuxHost {
    fn default() -> Self {
        Self::new()
    }
}

/// The per-cog OpenTelemetry attribution injected at spawn: `OTEL_SERVICE_NAME` + the
/// `fleet.role`/`fleet.ticket` resource attributes, parsed from the session name (`worker-PROJ-1`
/// → role=worker, ticket=PROJ-1; a standing cog like `lookout` → role only). Always injected —
/// inert when telemetry is off. A one-off `claude` gets none → NULL role at the collector (the
/// "interactive" bucket). This is the one piece settings.json can't provide (it's static).
fn otel_attribution(session_name: &str) -> Vec<(&'static str, String)> {
    // `<role>-<rest>`: roles never contain a dash, so the role is everything before the first
    // one; the rest is the ticket when it is key-shaped (a ticketless hand's dir name isn't).
    let (role, ticket) = match session_name.split_once('-') {
        Some((role, rest)) => (role, TicketKey::parse(rest).ok().map(|k| k.0)),
        None => (session_name, None),
    };
    let mut attrs = format!("fleet.role={role}");
    if let Some(t) = &ticket {
        attrs.push_str(&format!(",fleet.ticket={t}"));
    }
    vec![("OTEL_SERVICE_NAME", format!("fleet-{role}")), ("OTEL_RESOURCE_ATTRIBUTES", attrs)]
}

fn tmux(args: &[&str]) -> Result<Output> {
    Ok(Command::new("tmux").args(args).output_within(crate::proc::LOCAL)?)
}

/// `=name` is tmux's exact-match target, so a session name is never a prefix match.
fn target(name: &str) -> String {
    format!("={name}")
}

impl SessionHost for TmuxHost {
    /// Every cog is `claude` in a tmux session — both must be on PATH.
    fn preflight(&self) -> Result<String> {
        let tmux = crate::preflight::cli("tmux", &["-V"])?;
        let claude = crate::preflight::cli("claude", &["--version"])?;
        Ok(format!("{tmux} · claude {claude}"))
    }

    fn spawn(&self, name: &str, cwd: &Path, cmd: &str) -> Result<()> {
        // A detached tmux session running `cmd` in `cwd`, plus per-cog OTEL attribution below.
        let mut tmux = Command::new("tmux");
        tmux.args(["new-session", "-d", "-s", name, "-n", "main"]);
        // Per-cog OpenTelemetry attribution (tmux 3.0+ `-e`) — tags the cog's emissions by role
        // + ticket. Inert when telemetry is off; the enable/endpoint come from settings.json.
        if let Some(scratch) = &self.scratch {
            std::fs::create_dir_all(scratch)?;
        }
        for (k, v) in self.session_env(name) {
            tmux.arg("-e").arg(format!("{k}={v}"));
        }
        tmux.arg("-c").arg(cwd).arg(cmd);
        let out = tmux.output_within(crate::proc::LOCAL)?;
        ensure!(out.status.success(), "tmux new-session failed for {name}: {}", crate::preflight::one_line(&out.stderr));
        Ok(())
    }

    fn alive(&self, name: &str) -> Result<bool> {
        Ok(tmux(&["has-session", "-t", &target(name)])?.status.success())
    }

    fn last_activity(&self, name: &str) -> Result<Option<i64>> {
        let out = tmux(&["display-message", "-p", "-t", &target(name), "#{window_activity}"])?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().parse::<i64>().ok())
    }

    fn attached(&self, name: &str) -> Result<bool> {
        let out = tmux(&["display-message", "-p", "-t", &target(name), "#{session_attached}"])?;
        Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).trim().parse::<u32>().is_ok_and(|n| n > 0))
    }

    fn kill(&self, name: &str) -> Result<()> {
        tmux(&["kill-session", "-t", &target(name)])?;
        Ok(())
    }

    /// Type `text` into the session's pane, then press Enter. `send-keys` takes a pane, so the
    /// target is `=name:` (bare `=name` is "can't find pane"); the text goes literally (`-l`); and
    /// the Enter comes a beat later — Claude Code reads a long burst as a paste and drops an Enter
    /// that arrives inside it.
    /// One bracketed paste, then Enter. Typed keys reach Claude Code split into paste blocks and a
    /// typed tail, which an older one dropped all but the tail of; a paste arrives whole. The pause
    /// lets the paste settle before Enter submits it.
    fn send(&self, name: &str, text: &str) -> Result<()> {
        let (pane, buffer) = (format!("{}:", target(name)), format!("fleet-send-{name}"));
        let run = |args: &[&str], input: Option<&[u8]>| -> Result<()> {
            let out = crate::proc::run(Command::new("tmux").args(args), input, crate::proc::LOCAL)?;
            ensure!(out.status.success(), "tmux {} to {name}: {}", args[0], crate::preflight::one_line(&out.stderr));
            Ok(())
        };
        run(&["load-buffer", "-b", &buffer, "-"], Some(text.as_bytes()))?;
        run(&["paste-buffer", "-p", "-d", "-b", &buffer, "-t", &pane], None)?;
        std::thread::sleep(std::time::Duration::from_secs(1));
        run(&["send-keys", "-t", &pane, "Enter"], None)
    }

    fn list(&self) -> Result<Vec<String>> {
        let out = tmux(&["list-sessions", "-F", "#{session_name}"])?;
        // No tmux server / no sessions is not an error — it's an empty fleet.
        if !out.status.success() {
            return Ok(vec![]);
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.to_string())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_cog_gets_the_projects_scratch_as_its_tmpdir() {
        let env: HashMap<_, _> = TmuxHost::with_scratch("/p/.fleet/tmp".into()).session_env("worker-PROJ-1").into_iter().collect();
        assert_eq!(env["TMPDIR"], "/p/.fleet/tmp");
        assert_eq!(env["OTEL_SERVICE_NAME"], "fleet-worker", "beside its attribution");
        assert!(!TmuxHost::new().session_env("worker-PROJ-1").iter().any(|(k, _)| *k == "TMPDIR"), "no scratch: the host's own");
    }

    #[test]
    fn attribution_tags_role_and_ticket_from_the_session_name() {
        let env: HashMap<_, _> = otel_attribution("worker-PROJ-1").into_iter().collect();
        assert_eq!(env["OTEL_SERVICE_NAME"], "fleet-worker");
        assert_eq!(env["OTEL_RESOURCE_ATTRIBUTES"], "fleet.role=worker,fleet.ticket=PROJ-1");
    }

    #[test]
    fn attribution_for_a_standing_cog_has_role_but_no_ticket() {
        let env: HashMap<_, _> = otel_attribution("lookout").into_iter().collect();
        assert_eq!(env["OTEL_SERVICE_NAME"], "fleet-lookout");
        assert_eq!(env["OTEL_RESOURCE_ATTRIBUTES"], "fleet.role=lookout");
        // a ticketless hand is named after its worktree dir — role only, no ticket
        let env: HashMap<_, _> = otel_attribution("hand-scratch-pad").into_iter().collect();
        assert_eq!(env["OTEL_RESOURCE_ATTRIBUTES"], "fleet.role=hand");
    }
}
