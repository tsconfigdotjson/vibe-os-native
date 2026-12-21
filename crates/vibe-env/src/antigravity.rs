//! Antigravity's state for an agent, and how it's started (PRD: Profiles; Who
//! gets which credentials; Matching an agent to its transcript).
//!
//! Antigravity CLI is Google's `agy`. It keeps its conversations under
//! `~/.gemini/antigravity-cli`, its settings beside them, and its login in
//! the system keyring. An agent uses the owner's own, signed in to with
//! `agy login`, which VibeOS neither makes nor reads. Signed in to over SSH,
//! the login is a file instead, which `agy` has to be told to look for
//! ([`AntigravityHome::login_env`]).
//!
//! **Nothing of the owner's is written.** What VibeOS has to tell it lasts one
//! process: `--settings` trusts the worktree for this session and is never
//! saved, and the shared MCP services are a `mcp_config.json` in a directory
//! of the agent's own, added to the session's workspace with `--add-dir`.
//! There's no flag that takes MCP servers, and the two files that do are the
//! owner's global one and one in the repo.
//!
//! **Antigravity names its own conversations.** There's no flag for the id of
//! a new one. A conversation's step log is
//! `brain/<id>/.system_generated/logs/transcript.jsonl`, and no line of it
//! says where it ran. `cache/last_conversations.json` maps each working
//! directory to its newest conversation, so an agent's is found by its
//! worktree: each worktree has exactly one agent.
//!
//! **No shared server.** `--no-server` keeps the language server in the CLI's
//! own process, so it's in the agent's compartment.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The file in which the owner names, on purpose, what Antigravity agents get
/// in their environment, in `~/.config/vibeos/`: `NAME=value`, one to a line.
pub const ENV_FILE: &str = "antigravity.env";

/// How to install it, said where it's missing.
pub const INSTALL_HINT: &str =
    "install it with `curl -fsSL https://antigravity.google/cli/install.sh | bash`";

/// The directory beside an agent that holds its shared services, for
/// `--add-dir`.
pub const SERVICES_DIR: &str = "agy-services";

/// The file in the CLI's data directory that holds a login made over SSH.
const LOGIN_FILE: &str = "antigravity-oauth-token-unified";

/// Has `agy` keep to its login's file, and leave the keyring alone.
const FILE_LOGIN_ENV: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";

/// What lists its models: a line each, its id, a tab, then its name.
pub const MODELS_ARGS: &[&str] = &["models"];

/// What has it say whether it has auto mode here: it warns on stderr if not.
/// `/model` is answered by the CLI itself, so no model is asked anything and no
/// conversation is kept (1.6.1). Only for one that's signed in: signed out, it
/// waits for a login.
pub const AUTO_MODE_ARGS: &[&str] = &["--mode", "auto", "-p", "/model"];

/// Why there's no auto mode, from what [`AUTO_MODE_ARGS`] had it print on
/// stderr, in its own words. `None` where it said nothing of it.
pub fn no_auto_mode(stderr: &str) -> Option<String> {
    let why = stderr
        .lines()
        .find_map(|l| l.split_once("--mode auto is not available: "))?
        .1;
    let why = why.split("; continuing in ").next().unwrap_or(why);
    let why = vibe_core::model::clean_alert(why.trim().trim_end_matches('.'));
    (!why.is_empty()).then_some(why)
}

/// The command that lets the `agy` at `path`, and nothing else, make the user
/// namespaces its sandbox takes, where AppArmor keeps them from programs with
/// no profile, as Ubuntu's does by default. `None` for a path that would mean
/// something else to the shell or to AppArmor.
pub fn apparmor_fix(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._+-".contains(c);
    (path.starts_with('/') && path.chars().all(plain)).then(|| {
        format!(
            "printf 'abi <abi/4.0>,\\nprofile agy {path} flags=(unconfined) {{\\n  userns,\\n}}\\n' \
             | sudo tee /etc/apparmor.d/agy && sudo apparmor_parser -r /etc/apparmor.d/agy"
        )
    })
}

/// The models in what [`MODELS_ARGS`] printed, in Antigravity's order: every
/// line that is an id, a tab and a name, where the id is safe to give back
/// as one argument. What it says while it fetches has no tab.
pub fn read_models(output: &str) -> Result<Vec<vibe_core::rpc::AgentModel>, String> {
    use vibe_core::model::{AgentKind, clean_alert, validate_agent_model};
    let models: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let (id, name) = (id.trim(), clean_alert(name.trim()));
            validate_agent_model(AgentKind::Antigravity, id).ok()?;
            Some(vibe_core::rpc::AgentModel {
                id: id.to_owned(),
                name: Some(name).filter(|n| !n.is_empty() && n != id),
                description: None,
            })
        })
        .collect();
    if models.is_empty() {
        // Why, as it said it: signed out, most likely.
        let said = output
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or("Antigravity gave no list of models");
        return Err(said.trim_start_matches("Error: ").to_owned());
    }
    Ok(models)
}

/// Where Antigravity keeps its state for one agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityHome {
    /// The CLI's data directory: the owner's own, for every agent on the host.
    pub dir: PathBuf,
}

impl AntigravityHome {
    /// The owner's own, under `home`.
    pub fn user(home: &Path) -> AntigravityHome {
        AntigravityHome {
            dir: home.join(".gemini/antigravity-cli"),
        }
    }

    /// `dir` as the CLI's data directory.
    pub fn at(dir: PathBuf) -> AntigravityHome {
        AntigravityHome { dir }
    }

    /// What `agy` needs in its environment to find the owner's login, if
    /// anything. In an SSH session it keeps the login in a file; out of one,
    /// as all that `vibed` starts is, it asks the keyring, which a server
    /// hasn't got, and then looks for a file by an older name (1.6.1). So a
    /// login made over SSH read as signed out. Where that file is, `agy` is
    /// told to use it. Only on Linux: a Mac has its Keychain, and an old file
    /// mustn't hide the login there. Only whether the file is there is looked
    /// at, never what it says.
    pub fn login_env(&self) -> Option<(String, String)> {
        let there = cfg!(target_os = "linux")
            && fs::metadata(self.dir.join(LOGIN_FILE)).is_ok_and(|m| m.is_file() && m.len() > 0);
        there.then(|| (FILE_LOGIN_ENV.to_owned(), "1".to_owned()))
    }

    /// Where every conversation's folder is.
    pub fn brain(&self) -> PathBuf {
        self.dir.join("brain")
    }

    /// The transcript of conversation `id`, whether or not it's there yet.
    /// None for what couldn't be a conversation's id.
    pub fn transcript(&self, id: &str) -> Option<PathBuf> {
        is_conversation_id(id).then(|| transcript_in(&self.brain(), id))
    }

    /// The newest conversation Antigravity started in `cwd`, if it says.
    pub fn conversation_in(&self, cwd: &Path) -> Option<String> {
        conversation_in(&self.brain(), cwd)
    }
}

pub use vibe_core::transcripts::{
    antigravity_conversation_in as conversation_in, antigravity_conversation_of as conversation_of,
    antigravity_transcript as transcript_in, is_id as is_conversation_id,
};

/// Whether an agent's environment offers it shared services.
pub fn offers_services(env: &[(String, String)]) -> bool {
    env.iter().any(|(name, _)| name == crate::pi::SERVICES_ENV)
}

/// Writes the shared services `env` offers into a directory of the agent's
/// own, and gives the arguments that add it to the session: nothing without
/// any. It's rewritten each launch, and removed when none are offered, so an
/// agent whose profile turned them off doesn't keep the last ones.
pub fn service_args(env: &[(String, String)], agent_dir: &Path) -> io::Result<Vec<String>> {
    let dir = agent_dir.join(SERVICES_DIR);
    let offered = env
        .iter()
        .find(|(name, _)| name == crate::pi::SERVICES_ENV)
        .map(|(_, servers)| servers);
    let Some(servers) = offered else {
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => return Ok(Vec::new()),
        }
    };
    let config = dir.join(".agents");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config)?;
    // What the services' shim reads from its environment, said outright:
    // where its socket is and whose agent it is. Neither is a secret.
    let shim_env: serde_json::Map<String, Value> = env
        .iter()
        .filter(|(name, _)| {
            [
                vibe_relay::local::SOCKET_ENV,
                vibe_relay::local::AGENT_ENV,
                vibe_relay::local::CACHE_ENV,
            ]
            .contains(&name.as_str())
        })
        .map(|(name, value)| (name.clone(), json!(value)))
        .collect();
    fs::write(
        config.join("mcp_config.json"),
        mcp_config(servers, &shim_env),
    )?;
    Ok(vec![
        "--add-dir".to_owned(),
        dir.to_string_lossy().into_owned(),
    ])
}

/// `servers`, the shared services as `mcpServers` JSON (Claude's
/// `--mcp-config`), as Antigravity's `mcp_config.json`: a command and its
/// arguments each, without the `type` it doesn't know, and with `env`.
fn mcp_config(servers: &str, env: &serde_json::Map<String, Value>) -> String {
    let parsed: Value = serde_json::from_str(servers).unwrap_or(Value::Null);
    let servers: serde_json::Map<String, Value> = parsed
        .get("mcpServers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, server)| {
            let command = server.get("command")?.as_str()?;
            let args = server.get("args").cloned().unwrap_or_else(|| json!([]));
            Some((
                name.clone(),
                json!({"command": command, "args": args, "env": env}),
            ))
        })
        .collect();
    json!({"mcpServers": servers}).to_string()
}

/// The session's own settings: the worktree trusted, and the directory its
/// shared services are in, so Antigravity doesn't stop to ask about either.
/// Never saved.
fn settings(worktree: &Path, agent_dir: &Path) -> String {
    json!({"trustedWorkspaces": [
        worktree.to_string_lossy(),
        agent_dir.join(SERVICES_DIR).to_string_lossy(),
    ]})
    .to_string()
}

/// Antigravity's arguments for an agent in `worktree`, whose own directory is
/// `agent_dir`: a new conversation on `prompt`, or with `conversation`, the one
/// it had. `bypass` is `--dangerously-skip-permissions`; without it, the
/// session runs in Antigravity's `auto` mode, which falls back to asking where
/// it can't be had. The prompt is one argument with its flag, so one starting
/// with `-` is never taken for an option.
///
/// There's no `--effort`: `agy models` names a model for each level
/// (`gemini-4-neon-low`), and with a level that isn't the model's own, or a
/// model that takes none, `agy` says so and runs its default model instead.
pub fn args(
    worktree: &Path,
    agent_dir: &Path,
    conversation: Option<&str>,
    model: Option<&str>,
    bypass: bool,
    prompt: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "--no-server".to_owned(),
        "--settings".to_owned(),
        settings(worktree, agent_dir),
    ];
    if let Some(id) = conversation {
        args.extend(["--conversation".to_owned(), id.to_owned()]);
    }
    if let Some(model) = model {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    if bypass {
        args.push("--dangerously-skip-permissions".to_owned());
    } else {
        args.extend(["--mode".to_owned(), "auto".to_owned()]);
    }
    if let Some(prompt) = prompt {
        args.push(format!("--prompt-interactive={prompt}"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "98123912-21e4-4b33-88de-8b8164d74ade";

    #[test]
    fn no_auto_mode_is_read_from_its_warning() {
        let said = "Fetching...\nwarning: --mode auto is not available: AppArmor restricts \
                    unprivileged user namespaces (x = 1; fix: y); continuing in the default mode.\n";
        assert_eq!(
            no_auto_mode(said).unwrap(),
            "AppArmor restricts unprivileged user namespaces (x = 1; fix: y)"
        );
        assert_eq!(no_auto_mode("Fetching available models...\n"), None);
    }

    #[test]
    fn the_apparmor_fix_names_one_plain_path_or_isnt_given() {
        let fix = apparmor_fix(Path::new("/home/o/.local/bin/agy")).unwrap();
        assert_eq!(
            fix,
            r"printf 'abi <abi/4.0>,\nprofile agy /home/o/.local/bin/agy flags=(unconfined) {\n  userns,\n}\n' | sudo tee /etc/apparmor.d/agy && sudo apparmor_parser -r /etc/apparmor.d/agy"
        );
        for odd in ["/home/o'; rm x/agy", "/home/a b/agy", "/home/*/agy", "agy"] {
            assert_eq!(apparmor_fix(Path::new(odd)), None, "{odd}");
        }
    }

    #[test]
    fn its_list_of_models_is_read_by_the_tab() {
        let said = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\n\
                    gemini-4-neon-low\tGemini 4 Neon (Low)\n--help\tNo\nbare\tbare\n";
        let models = read_models(said).unwrap();
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gemini-4-neon-high", "gemini-4-neon-low", "bare"]);
        assert_eq!(models[0].name.as_deref(), Some("Gemini 4 Neon (High)"));
        assert_eq!(models[2].name, None, "a name that's only its id");
        // Signed out, it says why and lists nothing.
        let out = "Fetching available models...\nError: Please sign in to view available models.";
        assert_eq!(
            read_models(out).unwrap_err(),
            "Please sign in to view available models."
        );
    }

    #[test]
    fn a_login_in_a_file_is_pointed_out_on_linux() {
        let dir = tempfile::tempdir().unwrap();
        let home = AntigravityHome::at(dir.path().to_owned());
        assert_eq!(home.login_env(), None, "none: the keyring's, if any");
        fs::write(dir.path().join(LOGIN_FILE), "").unwrap();
        assert_eq!(home.login_env(), None, "an empty file is no login");
        fs::write(dir.path().join(LOGIN_FILE), "{}").unwrap();
        let told = (FILE_LOGIN_ENV.to_owned(), "1".to_owned());
        assert_eq!(
            home.login_env(),
            cfg!(target_os = "linux").then_some(told),
            "a Mac's Keychain is never passed over"
        );
    }

    #[test]
    fn a_conversation_is_found_by_where_it_ran() {
        let dir = tempfile::tempdir().unwrap();
        let home = AntigravityHome::at(dir.path().to_owned());
        let cwd = Path::new("/w/app/quiet-amber-otter");
        assert_eq!(home.conversation_in(cwd), None);
        fs::create_dir_all(dir.path().join("cache")).unwrap();
        let cache = dir.path().join("cache/last_conversations.json");
        fs::write(
            &cache,
            json!({cwd.to_str().unwrap(): ID, "/w/other": "x"}).to_string(),
        )
        .unwrap();
        assert_eq!(home.conversation_in(cwd).as_deref(), Some(ID));
        assert_eq!(home.conversation_in(Path::new("/w/none")), None);
        // An id is a folder's name, never a path out of `brain`.
        fs::write(
            &cache,
            json!({cwd.to_str().unwrap(): "../../etc"}).to_string(),
        )
        .unwrap();
        assert_eq!(home.conversation_in(cwd), None);
        fs::write(&cache, "not json").unwrap();
        assert_eq!(home.conversation_in(cwd), None);

        let transcript = home.transcript(ID).unwrap();
        assert_eq!(
            transcript,
            dir.path()
                .join("brain")
                .join(ID)
                .join(".system_generated/logs/transcript.jsonl")
        );
        assert_eq!(conversation_of(&transcript), Some(ID));
        assert_eq!(home.transcript("../x"), None);
    }

    #[test]
    fn a_new_conversation_and_a_resume() {
        let (worktree, agent_dir) = (Path::new("/w/app/q"), Path::new("/a/q"));
        let trusted = r#"{"trustedWorkspaces":["/w/app/q","/a/q/agy-services"]}"#;
        assert_eq!(
            args(
                worktree,
                agent_dir,
                None,
                Some("gemini-4-neon-high"),
                false,
                Some("-fix the build")
            ),
            [
                "--no-server",
                "--settings",
                trusted,
                "--model",
                "gemini-4-neon-high",
                "--mode",
                "auto",
                "--prompt-interactive=-fix the build",
            ]
        );
        assert_eq!(
            args(worktree, agent_dir, Some(ID), None, true, None),
            [
                "--no-server",
                "--settings",
                trusted,
                "--conversation",
                ID,
                "--dangerously-skip-permissions",
            ]
        );
    }

    #[test]
    fn shared_services_are_a_directory_of_the_agents_own() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(service_args(&[], dir.path()).unwrap(), Vec::<String>::new());
        let servers = r#"{"mcpServers":{"vibe-linear":{"type":"stdio","command":"vibe","args":["mcp-proxy","linear"]}}}"#;
        let env = vec![
            (crate::pi::SERVICES_ENV.to_owned(), servers.to_owned()),
            (
                vibe_relay::local::AGENT_ENV.to_owned(),
                "calm-fox".to_owned(),
            ),
            ("GEMINI_API_KEY".to_owned(), "a-key".to_owned()),
        ];
        assert!(offers_services(&env));
        let added = service_args(&env, dir.path()).unwrap();
        let services = dir.path().join(SERVICES_DIR);
        assert_eq!(added, ["--add-dir", services.to_str().unwrap()]);
        let written: Value =
            serde_json::from_slice(&fs::read(services.join(".agents/mcp_config.json")).unwrap())
                .unwrap();
        assert_eq!(
            written,
            json!({"mcpServers": {"vibe-linear": {
                "command": "vibe", "args": ["mcp-proxy", "linear"],
                // Whose agent the shim is, and nothing else of its environment.
                "env": {"VIBE_AGENT": "calm-fox"},
            }}})
        );
        // Turned off, the last ones go.
        assert!(service_args(&[], dir.path()).unwrap().is_empty());
        assert!(!services.exists());
    }
}
