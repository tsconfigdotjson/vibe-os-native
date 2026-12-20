//! Where Codex and Antigravity keep their transcripts, which neither files
//! under a name `vibed` chose: what the status engine's tail and `vibe-env`
//! both need to find one. Claude's and Pi's are a directory of `<id>.jsonl` each, and
//! need nothing from here.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Whether `id` could be a session's or a conversation's: a file or folder
/// name's worth of it, never a path.
pub fn is_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The session a Codex transcript's file name says it holds:
/// `rollout-<YYYY-MM-DDThh-mm-ss>-<id>.jsonl`, the id being a UUID.
pub fn codex_session_of_file(name: &str) -> Option<&str> {
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    // The time is 19 characters and a `-`; the rest is the id.
    let id = stem.get(20..)?;
    (stem.as_bytes().get(19) == Some(&b'-') && is_id(id)).then_some(id)
}

/// Calls `each` on every file filed under a day in `sessions`, Codex's
/// `sessions` directory, newest day first, until it says to stop. Only
/// `<YYYY>/<MM>/<DD>/<file>`: nothing else there is a session, and a link is
/// never followed.
pub fn walk_days(sessions: &Path, each: &mut dyn FnMut(&Path) -> bool) {
    walk_days_from(sessions, None, each);
}

/// [`walk_days`], over the days from `(year, month, day)` on only.
pub fn walk_days_from(
    sessions: &Path,
    from: Option<(u32, u32, u32)>,
    each: &mut dyn FnMut(&Path) -> bool,
) {
    let (y0, m0, d0) = from.unwrap_or((0, 0, 0));
    for (year, y) in numbered(sessions) {
        if y < y0 {
            continue;
        }
        for (month, m) in numbered(&year) {
            if (y, m) < (y0, m0) {
                continue;
            }
            for (day, d) in numbered(&month) {
                if (y, m, d) < (y0, m0, d0) {
                    continue;
                }
                let Ok(files) = fs::read_dir(&day) else {
                    continue;
                };
                for file in files.flatten() {
                    if file.file_type().is_ok_and(|t| t.is_file()) && each(&file.path()) {
                        return;
                    }
                }
            }
        }
    }
}

/// The directories in `dir` whose names are numbers, largest first.
fn numbered(dir: &Path) -> Vec<(PathBuf, u32)> {
    let mut found: Vec<(PathBuf, u32)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.path(), e.file_name().to_str()?.parse().ok()?)))
        .collect();
    found.sort_by_key(|f| std::cmp::Reverse(f.1));
    found
}

/// The transcript of Antigravity's conversation `id` under `brain`.
pub fn antigravity_transcript(brain: &Path, id: &str) -> PathBuf {
    brain
        .join(id)
        .join(".system_generated/logs/transcript.jsonl")
}

/// The conversation an Antigravity transcript's path says it holds: the
/// folder four above it.
pub fn antigravity_conversation_of(transcript: &Path) -> Option<&str> {
    transcript
        .ancestors()
        .nth(3)?
        .file_name()?
        .to_str()
        .filter(|id| is_id(id))
}

/// Where Antigravity says which conversation is the newest in each working
/// directory, beside `brain`.
pub fn antigravity_cache(brain: &Path) -> Option<PathBuf> {
    Some(brain.parent()?.join("cache/last_conversations.json"))
}

/// The newest conversation Antigravity started in `cwd`, by the cache beside
/// `brain`.
pub fn antigravity_conversation_in(brain: &Path, cwd: &Path) -> Option<String> {
    let path = antigravity_cache(brain)?;
    // Far past any real one: an entry a working directory.
    if fs::metadata(&path).ok()?.len() > 16 << 20 {
        return None;
    }
    let map: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    map.get(cwd.to_str()?)?
        .as_str()
        .filter(|id| is_id(id))
        .map(str::to_owned)
}
