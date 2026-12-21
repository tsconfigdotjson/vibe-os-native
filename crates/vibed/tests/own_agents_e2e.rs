//! Real Codex and real Antigravity, hermetically: the `codex` and `agy`
//! binaries under `vibe-shim` on a PTY, through the whole of the core, against
//! a mock model on loopback with no login and no key of anyone's. What VibeOS
//! takes on trust from their command lines and their files is checked here:
//! that each opens straight to its prompt with no trust dialog, that the
//! session it named itself is found by its worktree, that a send submits, that
//! Escape interrupts, and that a resume goes back to the same session.
//!
//! Each skips without its binary: on `PATH`, or in `VIBE_TEST_CODEX_BIN` and
//! `VIBE_TEST_AGY_BIN`. With `VIBE_TEST_OWN_MARKER` set it notes which ran, so a
//! skip can't pass for a pass. It needs `cargo build --workspace` first, for
//! `vibe-shim`.

mod common;

#[path = "common/mock_own.rs"]
mod mock_own;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{Golden, wait_until, workspace_bin};
use mock_own::{MOCK_KEY, MockOwn};
use serde_json::json;
use vibe_core::model::{
    Activity, AgentKind, AgentState, Environment, MessageRole, Mode, Reasoning,
};
use vibe_core::paths::Layout;
use vibe_core::rpc::{
    AgentDeleteParams, AgentParams, AgentStartParams, HostParams, ProfileCreateParams,
    ProjectAddParams,
};
use vibe_env::testing::TestBackend;
use vibe_services::secrets::MemoryStore;
use vibe_services::testing::FakeService;
use vibed::agents::Backends;
use vibed::core::Core;
use vibed::dispatch::{Session, handle_message};
use vibed::services::ServicesConfig;

fn binary(name: &str, var: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn mark(which: &str) {
    if let Some(dir) = std::env::var_os("VIBE_TEST_OWN_MARKER") {
        fs::create_dir_all(&dir).unwrap();
        fs::write(Path::new(&dir).join(which), "ran\n").unwrap();
    }
}

struct World {
    golden: Golden,
    core: Arc<Core>,
    layout: Layout,
    mock: MockOwn,
    /// The service behind the real broker.
    fake: FakeService,
    _tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// One JSON-RPC call through the daemon's dispatcher, as a socket's client.
async fn rpc(core: &Core, method: &str, params: serde_json::Value) -> serde_json::Value {
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
    let answer = handle_message(core, &mut Session::default(), line.as_bytes())
        .await
        .expect("an answer");
    serde_json::from_str(&answer).unwrap()
}

/// The owner's env file for a kind: where its key comes from, as on a real
/// host. Theirs alone to read, or it's refused.
fn env_file(layout: &Layout, kind: AgentKind, lines: &str) {
    let path = layout.agent_env_file(kind).expect("it has one");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, lines).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

async fn world(kind: AgentKind, program: PathBuf, mode: Mode) -> World {
    // The top of its own scale. Antigravity's level is in its model's name, and
    // with any other said beside it, it runs its default instead: so one of its
    // own list is chosen here, as from the picker, and none in the other mode.
    let (reasoning, model) = match (kind, mode) {
        (AgentKind::Antigravity, Mode::Auto) => (None, Some("gemini-4-neon-low".to_owned())),
        (AgentKind::Antigravity, _) => (None, None),
        _ => (Some(Reasoning::Max), None),
    };
    let golden = Golden::new();
    let layout = Layout::new(&golden.home, "macos");
    let mock = MockOwn::start();
    let backend = TestBackend::new(&golden.claude);
    let backend = match kind {
        AgentKind::Codex => {
            let dir = golden.home.join(".codex");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("config.toml"), mock.codex_config()).unwrap();
            env_file(&layout, kind, &format!("MOCK_API_KEY={MOCK_KEY}\n"));
            backend.with_codex(program, dir)
        }
        _ => {
            // Signed in with a key, and past its first-run questions, as an
            // owner's is: neither is VibeOS's to do.
            let dir = golden.home.join(".gemini/antigravity-cli");
            fs::create_dir_all(dir.join("cache")).unwrap();
            fs::write(dir.join("settings.json"), r#"{"modelProvider":"gemini"}"#).unwrap();
            fs::write(
                dir.join("cache/onboarding.json"),
                r#"{"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":true,"onboardingComplete":true}"#,
            )
            .unwrap();
            env_file(
                &layout,
                kind,
                &format!(
                    "GEMINI_API_KEY={MOCK_KEY}\n\
                     GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:{}\n\
                     AGY_CLI_DISABLE_AUTO_UPDATE=1\nAGY_CLI_MODEL_API_MAX_RETRIES=1\n",
                    mock.port
                ),
            );
            backend.with_antigravity(program, &golden.home)
        }
    };
    let mut config = golden.config();
    config.backends = Backends::all(Arc::new(backend));
    // The real broker and the real `vibe mcp-proxy`, to a stand-in for the service.
    let fake = FakeService::start().await;
    config.services = Some(ServicesConfig {
        services: vec![fake.service()],
        store: Arc::new(MemoryStore::default()),
        place: vibe_services::Place::Mac,
        token_wait: Duration::from_millis(500),
    });
    config.vibe_cli = workspace_bin("vibe").into_os_string();
    // The real time, not the golden host's: what Antigravity's database says
    // is dated, and a session is the agent's only if it began after it did.
    config.clock = Arc::new(vibe_core::time::now);
    let core = Arc::new(Core::open(config).unwrap());
    core.add_project(ProjectAddParams {
        path: Some(golden.home.join("src/app").to_str().unwrap().into()),
        ..Default::default()
    })
    .await
    .unwrap();
    core.create_profile(ProfileCreateParams {
        project: "app".into(),
        name: "own".into(),
        agent: Some(kind),
        mode: Some(mode),
        reasoning,
        agent_model: model,
        ..Default::default()
    })
    .unwrap();
    let tasks = core.spawn_services();
    let begun = rpc(&core, "services.connect", json!({"service": "linear"})).await;
    let back = fake
        .sign_in(begun["result"]["url"].as_str().expect("a page"))
        .await;
    let done = rpc(
        &core,
        "services.complete",
        json!({"service": "linear", "callback_url": back}),
    )
    .await;
    assert_eq!(done["result"]["state"], "connected", "{done}");
    World {
        golden,
        core,
        layout,
        mock,
        fake,
        _tasks: tasks,
    }
}

impl World {
    async fn activity(&self, r: &str) -> (AgentState, Activity) {
        let list = self.core.agents(HostParams { host: None }).await.unwrap();
        let a = list.agents.iter().find(|a| a.agent == r).unwrap();
        (a.state, a.status.activity)
    }

    async fn session_id(&self, r: &str) -> String {
        let list = self.core.agents(HostParams { host: None }).await.unwrap();
        list.agents
            .iter()
            .find(|a| a.agent == r)
            .unwrap()
            .session_id
            .clone()
    }

    async fn screen(&self, r: &str) -> String {
        self.core
            .agent_output(None, r, None)
            .await
            .map(|s| s.screen)
            .unwrap_or_default()
    }

    async fn wait_for(&self, r: &str, want: Activity) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (_, now) = self.activity(r).await;
            if now == want {
                return;
            }
            if Instant::now() >= deadline {
                let screen = self.screen(r).await;
                panic!("{r} is {now}, not {want}. Its screen:\n{screen}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn send(&self, r: &str, text: &str) {
        self.core
            .send_input(
                None,
                r,
                vibe_mcp::Input::Text {
                    text: text.into(),
                    submit: true,
                    force: false,
                },
            )
            .await
            .unwrap();
    }

    async fn wait_answered(&self, r: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let c = self.core.check_agent(None, r, false).await.unwrap();
            if c.answered {
                return;
            }
            if Instant::now() >= deadline {
                let screen = self.screen(r).await;
                panic!("{r} never answered: {c:?}. Its screen:\n{screen}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Waits for the conversation to hold `said` as something the user said.
    async fn wait_said(&self, r: &str, said: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let messages = self
                .core
                .agent_messages(None, r, 50)
                .await
                .unwrap_or_default();
            if messages
                .iter()
                .any(|m| m.role == MessageRole::User && m.text.contains(said))
            {
                return;
            }
            if Instant::now() >= deadline {
                let screen = self.screen(r).await;
                panic!("no {said:?} in {messages:?}. Its screen:\n{screen}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// A whole life, the same for both: started on a prompt, its own session
/// found, sent to, interrupted, slept, woken, killed and resumed, deleted.
async fn lives_a_whole_life(w: &World, kind: AgentKind) {
    let a = w
        .core
        .start_agent(AgentStartParams {
            project: "app".into(),
            profile: "own".into(),
            prompt: "-say hello".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let r = a.agent.clone();
    assert_eq!((a.kind, a.environment), (kind, Environment::Macos));

    // Straight to its prompt: no trust dialog, no first-run question. The
    // prompt begins with `-`, and is a prompt all the same.
    w.wait_for(&r, Activity::Done).await;
    w.wait_answered(&r).await;
    let messages = w.core.agent_messages(None, &r, 10).await.unwrap();
    assert_eq!(messages.first().unwrap().role, MessageRole::User);
    assert!(messages[0].text.contains("-say hello"), "{messages:?}");
    assert_eq!(messages.last().unwrap().text, "Answered.");

    // The session it named itself is the agent's now, found by its worktree.
    let session = w.session_id(&r).await;
    assert_ne!(session, a.session_id, "still the placeholder");
    assert!(w.mock.was_sent("-say hello"));

    // The shared service's tool, through the real shim and the real broker:
    // offered for this launch alone, and it finds its socket and its agent.
    w.send(&r, "call linear").await;
    w.wait_said(&r, "call linear").await;
    w.wait_answered(&r).await;
    let calls = w.fake.calls();
    let call = calls.last().unwrap_or_else(|| {
        panic!(
            "the tool wasn't called. What it was offered:\n{}",
            w.mock.tools()
        )
    });
    assert_eq!(call.tool.as_deref(), Some("list_issues"));
    let messages = w.core.agent_messages(None, &r, 10).await.unwrap();
    assert_eq!(messages.last().unwrap().text, "The tool said issues.");

    // A send submits, and a wait waits for its answer.
    w.send(&r, "and again").await;
    w.wait_said(&r, "and again").await;
    w.wait_answered(&r).await;

    // Escape interrupts a turn, as the menu's Interrupt presses it.
    w.send(&r, "slow").await;
    w.wait_said(&r, "slow").await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    w.core
        .interrupt_agent(AgentParams {
            host: None,
            agent: r.clone(),
        })
        .await
        .unwrap();
    w.wait_for(&r, Activity::Interrupted).await;

    // Asleep and awake: exactly where it was.
    w.core.sleep_agent(None, &r).await.unwrap();
    assert_eq!(w.activity(&r).await.0, AgentState::Asleep);
    w.core.resume_agent(None, &r).await.unwrap();
    w.send(&r, "after a sleep").await;
    w.wait_said(&r, "after a sleep").await;
    w.wait_answered(&r).await;

    // Its processes gone, as after a reboot: it resumes the session it named,
    // with the conversation it had.
    let socket = w.layout.session_socket(&r);
    let vibed::sessions::Probe::Running(running) = vibed::sessions::probe(&socket).await else {
        panic!("its session runs");
    };
    vibe_env::tree::SessionTree::new(running.pid).end(Duration::from_secs(5));
    wait_until("it to exit", || !socket.exists());
    w.core.resume_agent(None, &r).await.unwrap();
    w.send(&r, "after a reboot").await;
    w.wait_said(&r, "after a reboot").await;
    w.wait_answered(&r).await;
    assert_eq!(w.session_id(&r).await, session, "the same session");
    let messages = w.core.agent_messages(None, &r, 50).await.unwrap();
    for said in ["-say hello", "and again", "after a sleep", "after a reboot"] {
        assert!(
            messages.iter().any(|m| m.text.contains(said)),
            "{said}: {messages:?}"
        );
    }

    w.core
        .delete_agent(AgentDeleteParams {
            host: None,
            agent: r.clone(),
            force: Some(true),
        })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_codex_lives_a_whole_life_on_a_mock_model() {
    let Some(codex) = binary("codex", "VIBE_TEST_CODEX_BIN") else {
        eprintln!("a_real_codex_…: skipped: no `codex` on PATH, nor in VIBE_TEST_CODEX_BIN");
        return;
    };
    mark("codex");
    let w = world(AgentKind::Codex, codex, Mode::Bypass).await;
    lives_a_whole_life(&w, AgentKind::Codex).await;
    // Nothing of the owner's was written to: the trust and the settings were
    // this launch's alone.
    // Its level reached the model under Codex's own name for it, as it was set.
    assert!(
        w.mock.was_sent(r#""effort":"max""#),
        "no max effort in what it sent:\n{}",
        w.mock.reasoning()
    );
    let config = fs::read_to_string(w.golden.home.join(".codex/config.toml")).unwrap();
    assert_eq!(config, w.mock.codex_config(), "its config.toml was changed");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_antigravity_lives_a_whole_life_on_a_mock_model() {
    let Some(agy) = binary("agy", "VIBE_TEST_AGY_BIN") else {
        eprintln!("a_real_antigravity_…: skipped: no `agy` on PATH, nor in VIBE_TEST_AGY_BIN");
        return;
    };
    mark("antigravity");
    let w = world(AgentKind::Antigravity, agy, Mode::Bypass).await;
    lives_a_whole_life(&w, AgentKind::Antigravity).await;
    let settings =
        fs::read_to_string(w.golden.home.join(".gemini/antigravity-cli/settings.json")).unwrap();
    assert_eq!(
        settings, r#"{"modelProvider":"gemini"}"#,
        "its settings were changed"
    );
}

/// Auto mode, which is each one's own: it opens to its prompt and answers
/// just the same, with nothing for the owner to click first.
async fn answers_in_auto_mode(w: &World) {
    let a = w
        .core
        .start_agent(AgentStartParams {
            project: "app".into(),
            profile: "own".into(),
            prompt: "say hello".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    w.wait_for(&a.agent, Activity::Done).await;
    w.wait_answered(&a.agent).await;
    let messages = w.core.agent_messages(None, &a.agent, 10).await.unwrap();
    assert_eq!(messages.last().unwrap().text, "Answered.");
    w.core
        .delete_agent(AgentDeleteParams {
            host: None,
            agent: a.agent.clone(),
            force: Some(true),
        })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_codex_answers_in_auto_mode() {
    let Some(codex) = binary("codex", "VIBE_TEST_CODEX_BIN") else {
        eprintln!("a_real_codex_answers_…: skipped: no `codex`");
        return;
    };
    answers_in_auto_mode(&world(AgentKind::Codex, codex, Mode::Auto).await).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_antigravity_answers_in_auto_mode() {
    let Some(agy) = binary("agy", "VIBE_TEST_AGY_BIN") else {
        eprintln!("a_real_antigravity_answers_…: skipped: no `agy`");
        return;
    };
    let w = world(AgentKind::Antigravity, agy, Mode::Auto).await;
    answers_in_auto_mode(&w).await;
    // The model chosen is the one that ran, at its own level: `agy` goes to
    // its default, saying so only on its screen, when it doesn't like what it's
    // given.
    let requests = w.mock.requests.lock().unwrap();
    let ran = |(path, body): &(String, String)| {
        path.contains("/gemini-4-neon:") && body.contains(r#""thinkingLevel":"LOW""#)
    };
    let paths: Vec<_> = requests.iter().map(|(path, _)| path).collect();
    assert!(
        requests.iter().any(ran),
        "gemini-4-neon-low didn't run: {paths:?}"
    );
}

/// Bypass runs a command with nobody asked. That's with a key: an account
/// whose organization has commands reviewed is asked all the same, as `agy`
/// puts its policy above the flag, and VibeOS leaves it there.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_antigravity_runs_a_command_unasked_in_bypass() {
    let Some(agy) = binary("agy", "VIBE_TEST_AGY_BIN") else {
        eprintln!("a_real_antigravity_runs_…: skipped: no `agy`");
        return;
    };
    let w = world(AgentKind::Antigravity, agy, Mode::Bypass).await;
    let a = w
        .core
        .start_agent(AgentStartParams {
            project: "app".into(),
            profile: "own".into(),
            prompt: "run a command".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    w.wait_answered(&a.agent).await;
    let list = w.core.agents(HostParams { host: None }).await.unwrap();
    let worktree = &list
        .agents
        .iter()
        .find(|x| x.agent == a.agent)
        .unwrap()
        .worktree;
    assert!(
        Path::new(worktree).join("ran-a-command").is_file(),
        "it didn't run. Its screen:\n{}",
        w.screen(&a.agent).await
    );
    w.core
        .delete_agent(AgentDeleteParams {
            host: None,
            agent: a.agent.clone(),
            force: Some(true),
        })
        .await
        .unwrap();
}

/// What `agents.models` reads is what the real programs print, run as vibed
/// runs them: Codex's catalog, with no login, and Antigravity's lines, or its
/// saying it's signed out.
#[test]
fn the_real_ones_list_their_models_as_read() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join("codex")).unwrap();
    let said = |program: &std::path::Path, args: &[&str]| {
        let mut argv = vec![program.to_string_lossy().into_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let env = [
            (
                "HOME".to_owned(),
                home.path().to_string_lossy().into_owned(),
            ),
            (
                "CODEX_HOME".to_owned(),
                home.path().join("codex").to_string_lossy().into_owned(),
            ),
        ];
        vibed::doctor::run_listing(&argv, &env, home.path(), Duration::from_secs(60)).unwrap()
    };
    if let Some(codex) = binary("codex", "VIBE_TEST_CODEX_BIN") {
        let listing = said(&codex, vibe_env::codex::MODELS_ARGS);
        let models = vibe_env::codex::read_models(&listing.stdout).unwrap();
        assert!(listing.ok && !models.is_empty(), "{:.400}", listing.stderr);
        assert!(models.iter().all(|m| !m.id.is_empty()));
    }
    if let Some(agy) = binary("agy", "VIBE_TEST_AGY_BIN") {
        let listing = said(&agy, vibe_env::antigravity::MODELS_ARGS);
        match vibe_env::antigravity::read_models(&listing.stdout) {
            Ok(models) => assert!(!models.is_empty()),
            Err(_) => assert!(
                !listing.ok && listing.stderr.contains("sign in"),
                "{listing:?}"
            ),
        }
    }
}
