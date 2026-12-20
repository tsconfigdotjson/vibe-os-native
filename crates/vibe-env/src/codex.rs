//! Codex's state for an agent, and how it's started (PRD: Profiles; Who gets
//! which credentials; Matching an agent to its transcript).
//!
//! Codex is OpenAI's `codex` CLI. It keeps its config, its login and its
//! sessions in one directory, `~/.codex`, or `CODEX_HOME`. An agent uses the
//! owner's own, as a `macos` Claude agent uses the Mac's `~/.claude`: one
//! login, signed in to with `codex login`, which VibeOS neither makes nor
//! reads.
//!
//! **Nothing of the owner's is written.** Everything VibeOS has to tell Codex
//! goes on its command line as a `-c` override, which lasts one process:
//! that the worktree is trusted, so it opens straight to its prompt, and
//! which shared MCP services it gets.
//!
//! **Codex names its own sessions.** There's no flag for the id of a new one.
//! A session is `sessions/<YYYY>/<MM>/<DD>/rollout-<time>-<id>.jsonl`, whose
//! first line records its working directory, so an agent's is found by its
//! worktree: each worktree has exactly one agent.
//!
//! **No shared server.** `--no-daemon` keeps the session's processes under
//! its own terminal, so they're in the agent's compartment: frozen with it,
//! counted against its memory, and gone when it's deleted.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vibe_core::model::AgentKind;

/// The environment variable that moves Codex's directory.
pub const HOME_ENV: &str = "CODEX_HOME";

/// The file in which the owner names, on purpose, what Codex agents get in
/// their environment, in `~/.config/vibeos/`: `NAME=value`, one to a line.
pub const ENV_FILE: &str = "codex.env";

/// How to install it, said where it's missing.
pub const INSTALL_HINT: &str = "install it with `npm install -g @openai/codex`";

/// What lists its models: the catalog as JSON, on a line of its own.
pub const MODELS_ARGS: &[&str] = &["debug", "models"];

/// The models in what [`MODELS_ARGS`] printed, in Codex's order: those it
/// shows in its own picker, and that are safe to give back as one argument.
/// Anything said around the catalog, as a warning is, is passed over.
pub fn read_models(output: &str) -> Result<Vec<vibe_core::rpc::AgentModel>, String> {
    let catalog = output
        .lines()
        .filter(|l| l.trim_start().starts_with('{'))
        .find_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .ok_or("Codex gave no list of models")?;
    let models = catalog["models"]
        .as_array()
        .ok_or("Codex gave no list of models")?;
    let text = |v: &Value| {
        v.as_str()
            .map(|s| vibe_core::model::clean_alert(s.trim()))
            .filter(|s| !s.is_empty())
    };
    Ok(models
        .iter()
        .filter(|m| m["visibility"].as_str().is_none_or(|v| v == "list"))
        .filter_map(|m| {
            let id = m["slug"].as_str()?;
            vibe_core::model::validate_agent_model(AgentKind::Codex, id).ok()?;
            Some(vibe_core::rpc::AgentModel {
                id: id.to_owned(),
                name: text(&m["display_name"]).filter(|n| n != id),
                description: text(&m["description"]),
            })
        })
        .collect())
}

/// Where Codex keeps its state for one agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexHome {
    /// Codex's directory: the owner's own, for every agent on the host.
    pub dir: PathBuf,
}

impl CodexHome {
    /// The owner's own directory, under `home` unless `CODEX_HOME` moves it.
    pub fn user(home: &Path) -> CodexHome {
        CodexHome {
            dir: own_dir_in(std::env::var(HOME_ENV).ok(), home),
        }
    }

    /// `dir` as Codex's directory.
    pub fn at(dir: PathBuf) -> CodexHome {
        CodexHome { dir }
    }

    /// Where every session's transcript goes, by the day it began.
    pub fn sessions(&self) -> PathBuf {
        self.dir.join("sessions")
    }

    /// The transcript of session `session_id`, if it has one. The id is the
    /// end of the file's name, whatever day it's filed under.
    pub fn transcript(&self, session_id: &str) -> Option<PathBuf> {
        if !is_session_id(session_id) {
            return None;
        }
        let mut found = None;
        walk_days(&self.sessions(), &mut |file| {
            let is_it = file
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(session_of_file)
                .is_some_and(|id| id == session_id);
            if is_it {
                found = Some(file.to_owned());
            }
            is_it
        });
        found
    }
}

fn own_dir_in(moved: Option<String>, home: &Path) -> PathBuf {
    match moved.filter(|d| !d.is_empty()) {
        None => home.join(".codex"),
        Some(d) => PathBuf::from(d),
    }
}

pub use vibe_core::transcripts::{
    codex_session_of_file as session_of_file, is_id as is_session_id, walk_days, walk_days_from,
};

/// A TOML basic string holding `text`.
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The `-c` that trusts `worktree` for this process, so Codex doesn't stop to
/// ask. As an inline table, since a path is no bare key.
fn trust_override(worktree: &Path) -> String {
    format!(
        "projects={{{}={{trust_level=\"trusted\"}}}}",
        toml_string(&worktree.to_string_lossy())
    )
}

/// What the services' shim reads from its environment, which Codex has to
/// be told to hand on: it starts an MCP server with little of its own.
const SHIM_ENV: [&str; 3] = [
    vibe_relay::local::SOCKET_ENV,
    vibe_relay::local::AGENT_ENV,
    vibe_relay::local::CACHE_ENV,
];

/// The `-c`s that offer `servers`, the shared services as `mcpServers` JSON
/// (Claude's `--mcp-config`), to this process alone: one a server, each a key
/// under `mcp_servers`, so the owner's own servers stay as they are. Only
/// stdio servers, which is all Codex could start, and only under a name that
/// can be a bare key, which a service's always is.
pub fn services_overrides(servers: &str) -> Vec<String> {
    let parsed: Value = serde_json::from_str(servers).unwrap_or(Value::Null);
    let forwarded = SHIM_ENV.map(toml_string).join(",");
    parsed
        .get("mcpServers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, server)| {
            let bare = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            let command = server.get("command")?.as_str().filter(|_| bare)?;
            let args: Vec<String> = server
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(toml_string)
                        .collect()
                })
                .unwrap_or_default();
            Some(format!(
                "mcp_servers.{name}={{command={},args=[{}],env_vars=[{forwarded}]}}",
                toml_string(command),
                args.join(",")
            ))
        })
        .collect()
}

/// The arguments that offer `servers` to one Codex process: nothing if it
/// names none Codex could start.
pub fn services_args(servers: &str) -> Vec<String> {
    services_overrides(servers)
        .into_iter()
        .flat_map(|o| ["-c".to_owned(), o])
        .collect()
}

/// What a launch is to do: start a session, or go back to one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session<'a> {
    New,
    /// The session Codex named, read from its transcript.
    Resume(&'a str),
}

/// Codex's arguments for an agent in `worktree`: a new session on `prompt`, or
/// the one it had. `bypass` is `--dangerously-bypass-approvals-and-sandbox`;
/// without it, approvals go through Codex's own automatic review
/// (`--approve-for-me`), which is its auto mode. `offered` is how the shared
/// services are offered it ([`services_args`]). The prompt goes after `--`,
/// so one starting with `-` is never taken for an option.
pub fn args(
    worktree: &Path,
    session: Session<'_>,
    model: Option<&str>,
    reasoning: &str,
    bypass: bool,
    offered: &[String],
    prompt: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Session::Resume(_) = session {
        args.push("resume".to_owned());
    }
    args.extend([
        "--no-daemon".to_owned(),
        "-c".to_owned(),
        trust_override(worktree),
    ]);
    args.extend_from_slice(offered);
    if let Some(model) = model {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    args.extend([
        "-c".to_owned(),
        format!("model_reasoning_effort={}", toml_string(reasoning)),
        if bypass {
            "--dangerously-bypass-approvals-and-sandbox"
        } else {
            "--approve-for-me"
        }
        .to_owned(),
    ]);
    let positional: Vec<&str> = match session {
        Session::New => prompt.into_iter().collect(),
        Session::Resume(id) => std::iter::once(id).chain(prompt).collect(),
    };
    if !positional.is_empty() {
        args.push("--".to_owned());
        args.extend(positional.into_iter().map(str::to_owned));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const ID: &str = "01a2908c-1b7e-7252-8992-7c63c8353d5a";

    #[test]
    fn its_catalog_gives_the_models_it_shows() {
        let said = concat!(
            "WARNING: proceeding, even though we could not create PATH aliases\n",
            r#"{"models":[{"slug":"gpt-6.3-astra","display_name":"GPT-6.3-Astra","description":"Our most capable model.","visibility":"list"},"#,
            r#"{"slug":"codex-auto-review","display_name":"Codex Auto Review","visibility":"hide"},"#,
            r#"{"slug":"--help","display_name":"No","visibility":"list"},"#,
            r#"{"slug":"gpt-5.5","display_name":"gpt-5.5"}]}"#,
            "\n"
        );
        let models = read_models(said).unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-6.3-astra", "gpt-5.5"]);
        assert_eq!(models[0].name.as_deref(), Some("GPT-6.3-Astra"));
        assert_eq!(
            models[0].description.as_deref(),
            Some("Our most capable model.")
        );
        assert_eq!((&models[1].name, &models[1].description), (&None, &None));
        assert!(read_models("error: no such subcommand").is_err());
    }

    #[test]
    fn a_session_is_named_by_the_end_of_its_file() {
        assert_eq!(
            session_of_file(&format!("rollout-2026-12-19T23-03-50-{ID}.jsonl")),
            Some(ID)
        );
        for not in [
            "rollout-2026-12-19T23-03-50-.jsonl",
            "rollout-2026-12-19T23-03-50.jsonl",
            &format!("rollout-2026-12-19T23-03-50-{ID}.json"),
            &format!("2026-12-19T23-03-50-{ID}.jsonl"),
            "rollout-2026-12-19T23-03-50-../x.jsonl",
        ] {
            assert_eq!(session_of_file(not), None, "{not}");
        }
    }

    #[test]
    fn a_transcript_is_found_whatever_day_its_filed_under() {
        let dir = tempfile::tempdir().unwrap();
        let home = CodexHome::at(dir.path().to_owned());
        assert_eq!(home.transcript(ID), None);
        let day = home.sessions().join("2026/12/19");
        fs::create_dir_all(&day).unwrap();
        fs::create_dir_all(home.sessions().join("2026/11/30")).unwrap();
        let other =
            day.join("rollout-2026-12-19T01-00-00-01a2908c-0000-7000-8000-000000000000.jsonl");
        fs::write(&other, "").unwrap();
        assert_eq!(home.transcript(ID), None);
        let path = day.join(format!("rollout-2026-12-19T23-03-50-{ID}.jsonl"));
        fs::write(&path, "").unwrap();
        assert_eq!(home.transcript(ID), Some(path.clone()));
        assert_eq!(home.transcript("../x"), None);

        // Newest day first, and only from the day asked.
        let old = home
            .sessions()
            .join("2026/11/30/rollout-2026-11-30T01-00-00-old.jsonl");
        fs::write(&old, "").unwrap();
        let mut seen = Vec::new();
        walk_days(&home.sessions(), &mut |f| {
            seen.push(f.to_owned());
            false
        });
        assert_eq!(seen.len(), 3);
        assert_eq!(seen.last(), Some(&old));
        let mut seen = Vec::new();
        walk_days_from(&home.sessions(), Some((2026, 12, 1)), &mut |f| {
            seen.push(f.to_owned());
            false
        });
        assert_eq!(seen.len(), 2, "{seen:?}");
    }

    #[test]
    fn the_directory_is_the_owners_unless_its_moved() {
        let home = Path::new("/Users/me");
        assert_eq!(own_dir_in(None, home), home.join(".codex"));
        assert_eq!(own_dir_in(Some(String::new()), home), home.join(".codex"));
        assert_eq!(
            own_dir_in(Some("/x/codex".into()), home),
            Path::new("/x/codex")
        );
    }

    #[test]
    fn a_new_session_and_a_resume() {
        let worktree = Path::new("/w/my \"app\"");
        let servers = r#"{"mcpServers":{"vibe-linear":{"type":"stdio","command":"/usr/local/bin/vibe","args":["mcp-proxy","linear"]}}}"#;
        assert_eq!(
            args(
                worktree,
                Session::New,
                Some("gpt-5.2-codex"),
                "max",
                false,
                &services_args(servers),
                Some("-fix the build")
            ),
            [
                "--no-daemon",
                "-c",
                r#"projects={"/w/my \"app\""={trust_level="trusted"}}"#,
                "-c",
                r#"mcp_servers.vibe-linear={command="/usr/local/bin/vibe",args=["mcp-proxy","linear"],env_vars=["VIBE_SERVICES_SOCKET","VIBE_AGENT","VIBE_SERVICES_CACHE"]}"#,
                "--model",
                "gpt-5.2-codex",
                "-c",
                r#"model_reasoning_effort="max""#,
                "--approve-for-me",
                "--",
                "-fix the build",
            ]
        );
        assert_eq!(
            args(worktree, Session::Resume(ID), None, "low", true, &[], None),
            [
                "resume",
                "--no-daemon",
                "-c",
                r#"projects={"/w/my \"app\""={trust_level="trusted"}}"#,
                "-c",
                r#"model_reasoning_effort="low""#,
                "--dangerously-bypass-approvals-and-sandbox",
                "--",
                ID,
            ]
        );
        // Nothing to do yet: no `--` with nothing after it.
        let idle = args(worktree, Session::New, None, "high", false, &[], None);
        assert_eq!(idle.last().map(String::as_str), Some("--approve-for-me"));
    }

    #[test]
    fn services_that_arent_stdio_servers_are_left_out() {
        let none: [String; 0] = [];
        assert_eq!(services_overrides("{}"), none);
        assert_eq!(services_overrides(r#"{"mcpServers":{}}"#), none);
        assert_eq!(
            services_overrides(r#"{"mcpServers":{"a":{"url":"https://x"}}}"#),
            none
        );
        assert_eq!(services_overrides("not json"), none);
        // Nor one whose name couldn't be a key.
        assert_eq!(
            services_overrides(r#"{"mcpServers":{"a.b={}":{"command":"x"}}}"#),
            none
        );
    }
}
