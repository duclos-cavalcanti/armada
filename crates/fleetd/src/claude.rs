//! The Claude Code harness, read through a cog's transcript (`~/.claude/projects/…/<id>.jsonl`),
//! and the workspace trust it keeps in `~/.claude.json` (KNOWN_ISSUES: a lookout's clone).

use anyhow::{Context, Result};
use domain::ports::Harness;
use domain::Session;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How much of a transcript's end is read: enough for its last turn, never the whole file.
const TAIL_BYTES: u64 = 64 * 1024;

pub struct ClaudeCode;

impl Harness for ClaudeCode {
    fn aground(&self, session: &Session) -> Result<Option<String>> {
        let Some(path) = session.transcript() else { return Ok(None) };
        let Ok(mut file) = std::fs::File::open(&path) else { return Ok(None) };
        let len = file.metadata()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES)))?;
        let mut tail = Vec::new();
        file.read_to_end(&mut tail)?;
        Ok(api_error(&String::from_utf8_lossy(&tail)))
    }
}

/// The first line of the API error the transcript's last turn ended on: its last `user` or
/// `assistant` entry is an assistant one marked `isApiErrorMessage`. A line the tail cut doesn't
/// parse and is skipped; a subagent's (`isSidechain`) isn't the cog's turn.
fn api_error(tail: &str) -> Option<String> {
    let last = tail
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|e| matches!(e["type"].as_str(), Some("user" | "assistant")) && e["isSidechain"] != true)?;
    if last["type"] != "assistant" || last["isApiErrorMessage"] != true {
        return None;
    }
    let text = last["message"]["content"].as_array()?.iter().find_map(|c| c["text"].as_str())?;
    Some(text.lines().next().unwrap_or_default().trim().to_string())
}

/// Claude Code's own state file, where it keeps which folders are trusted. None under test: a test
/// never writes the operator's.
fn state_file() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude.json"))
}

/// Trust `berth`, a clone under `berths`, as accepting Claude Code's trust prompt there would, and
/// forget the berths under `berths` that are gone. A clone is a repository of its own, so the trust
/// of the folders it sits in doesn't reach it. Undocumented: Claude Code names it only in a warning.
/// Written to a temp file and renamed over, so a reader never sees half of it.
pub fn trust(berths: &Path, berth: &Path) -> Result<()> {
    state_file().map_or(Ok(()), |file| trust_in(&file, berths, berth))
}

fn trust_in(file: &Path, berths: &Path, berth: &Path) -> Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let mut state: serde_json::Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
    let projects = state
        .as_object_mut()
        .context("~/.claude.json isn't an object")?
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .context("~/.claude.json's projects isn't an object")?;
    projects.retain(|k, _| !Path::new(k).starts_with(berths) || Path::new(k).exists() || Path::new(k) == berth);
    let entry = projects.entry(berth.to_string_lossy().into_owned()).or_insert_with(|| serde_json::json!({}));
    entry.as_object_mut().context("a project entry isn't an object")?.insert("hasTrustDialogAccepted".into(), true.into());
    let tmp = file.with_extension(format!("json.fleetd-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(&state)?)?;
    std::fs::set_permissions(&tmp, std::fs::metadata(file)?.permissions())?;
    std::fs::rename(&tmp, file).with_context(|| format!("replacing {}", file.display()))
}

/// Whether Claude Code holds `berth` trusted.
pub fn trusted(berth: &Path) -> bool {
    state_file().is_some_and(|file| trusted_in(&file, berth))
}

fn trusted_in(file: &Path, berth: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(file) else { return false };
    let state: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    state["projects"][berth.to_string_lossy().as_ref()]["hasTrustDialogAccepted"] == true
}

#[cfg(test)]
mod tests {
    use super::*;

    const ERROR: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"API Error: Token is expired.\nrun aws sso login"}]}}"#;

    #[test]
    fn a_berth_is_trusted_and_the_gone_ones_forgotten_while_the_rest_of_the_state_is_kept() {
        let dir = std::env::temp_dir().join(format!("fleetd-trust-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (berths, file) = (dir.join("review"), dir.join(".claude.json"));
        for b in ["1", "2"] {
            std::fs::create_dir_all(berths.join(b)).unwrap();
        }
        let gone = berths.join("9").to_string_lossy().into_owned();
        let checkout = dir.join("master").to_string_lossy().into_owned();
        let before = serde_json::json!({"numStartups": 3, "oauthAccount": {"email": "x"}, "projects": {checkout.clone(): {"hasTrustDialogAccepted": true}, gone.clone(): {"hasTrustDialogAccepted": true}}});
        std::fs::write(&file, serde_json::to_string(&before).unwrap()).unwrap();

        trust_in(&file, &berths, &berths.join("1")).unwrap();
        trust_in(&file, &berths, &berths.join("2")).unwrap();
        assert!(trusted_in(&file, &berths.join("1")) && trusted_in(&file, &berths.join("2")));
        let after: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert!(after["projects"].get(&gone).is_none(), "a struck berth's entry goes");
        assert_eq!(after["projects"][&checkout]["hasTrustDialogAccepted"], true, "outside review/: kept");
        assert_eq!((after["numStartups"].clone(), after["oauthAccount"].clone()), (before["numStartups"].clone(), before["oauthAccount"].clone()), "the rest untouched");
        assert_eq!(after.as_object().unwrap().keys().next().map(String::as_str), Some("numStartups"), "in its order");
        assert!(!trusted_in(&file, &berths.join("3")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turn_ended_on_an_api_error_is_aground() {
        let tail = format!("{{\"type\":\"user\",\"message\":{{}}}}\n{ERROR}\n{{\"type\":\"system\",\"subtype\":\"turn_duration\"}}\n");
        assert_eq!(api_error(&tail).as_deref(), Some("API Error: Token is expired."), "system entries after it don't count");
    }

    #[test]
    fn a_turn_that_moved_on_or_ended_well_is_not() {
        assert_eq!(api_error(&format!("{ERROR}\n{{\"type\":\"user\",\"message\":{{\"content\":\"Please continue.\"}}}}\n")), None, "nudged since");
        let ok = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#;
        assert_eq!(api_error(ok), None, "a normal reply");
        assert_eq!(api_error(&format!("{ERROR}\n{}", ok.replacen('{', r#"{"isSidechain":true,"#, 1))), Some("API Error: Token is expired.".into()), "a subagent's reply isn't the cog's");
        assert_eq!(api_error(&format!("{}\n", &ERROR[20..])), None, "a line the tail cut");
    }
}
