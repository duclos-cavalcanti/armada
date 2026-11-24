//! The Claude Code harness, read through a cog's transcript (`~/.claude/projects/…/<id>.jsonl`).

use anyhow::Result;
use domain::ports::Harness;
use domain::Session;
use std::io::{Read, Seek, SeekFrom};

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

#[cfg(test)]
mod tests {
    use super::*;

    const ERROR: &str = r#"{"type":"assistant","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"API Error: Token is expired.\nrun aws sso login"}]}}"#;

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
