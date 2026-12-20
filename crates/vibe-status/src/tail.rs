//! One agent's transcript, followed with agent-tail's reducer.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_tail::{
    ChunkCtx, EventKind as TailEvent, Harness, ParseMode, READ_CHUNK, ReducerOptions,
    SessionReducer, SessionState, Timestamp,
};
use vibe_core::model::{Activity, AgentKind, AgentState, Certainty, StopReason, WakeupKind};
use vibe_core::rpc;
use vibe_core::time::rfc3339;

/// How much of a transcript is read to find the working directory it
/// records, and when it began. Claude and Pi both write them on their first
/// entries.
const CWD_PROBE: u64 = 256 * 1024;

/// How long a pending tool call goes without a result before agent-tail
/// guesses it's waiting on a permission prompt.
fn stall_after() -> Duration {
    ReducerOptions::default().stall_after
}

/// How long an inferred permission prompt must be quiet before it counts
/// as at rest (PRD: Going to sleep, Permission prompts): a long silent tool
/// run looks the same until then.
pub const INFERRED_QUIET: Duration = Duration::from_secs(5 * 60);

/// One agent's transcript, read as it's appended to.
///
/// The agent is launched with `--session-id`, so the transcript is known
/// exactly: Claude's is `<project dir>/<session id>.jsonl`, and Pi's
/// `<sessions dir>/<time>_<session id>.jsonl`. A `/clear`, or Pi's `/new`,
/// starts a new session, in a new file beside it; the tail then follows the newest
/// session whose recorded working directory is the agent's worktree. Each
/// worktree has exactly one agent, so that's always this agent's. It moves
/// only forward, to a session that began later, and only once something in
/// it says what the agent is doing: a `/clear` alone writes nothing that
/// does. Subagents' transcripts, under `<session id>/subagents/`, are fed as
/// its helpers.
///
/// Codex and Antigravity take no `--session-id`: they name their own
/// sessions, so there's no transcript to know ahead, and theirs is found by
/// the worktree from the first. Codex files every session by the day it
/// began, each recording its working directory; Antigravity keeps a folder a
/// conversation, and says which is the newest in each working directory.
/// Only a session that began once the agent existed ([`Tail::since`]) is
/// taken, as a worktree's path can have been another agent's before.
#[derive(Debug)]
pub struct Tail {
    /// Whose transcripts these are.
    harness: Harness,
    /// When its agent was made: nothing that began before is its own.
    since: Option<SystemTime>,
    project_dir: PathBuf,
    worktree: String,
    /// The session the agent was launched with.
    launched: String,
    /// The idle debounce.
    debounce: Duration,
    followed: Option<Followed>,
    /// A newer session in the worktree, read until it says something.
    candidate: Option<Followed>,
    /// Counts up each time the tail starts on a transcript afresh: another
    /// session, or the same file replaced.
    generation: u64,
    /// What each transcript records of itself, once its working directory
    /// is known.
    probes: HashMap<PathBuf, Probe>,
    /// Antigravity conversations found to be a subagent's, each with the
    /// conversation that started it: never the agent's own, and not read
    /// again.
    subagents: HashMap<PathBuf, String>,
}

/// A transcript's working directory, and the time of its first entry.
#[derive(Debug, Clone)]
struct Probe {
    cwd: String,
    began: Option<Timestamp>,
}

#[derive(Debug)]
struct Followed {
    harness: Harness,
    path: PathBuf,
    session_id: String,
    reducer: SessionReducer,
    /// The transcript's length, mtime and inode when it was last read.
    seen: Option<(u64, SystemTime, (u64, u64))>,
    helpers: HashMap<PathBuf, Helper>,
    /// Entries read since the first read that are the user's: a prompt
    /// that starts a turn, or an interrupt.
    inputs: u64,
    /// Antigravity's conversation database as last read: its files' sizes
    /// and times, and when.
    database: Option<(DbStamp, std::time::Instant)>,
}

/// A SQLite database's file and its write-ahead log, as they looked.
type DbStamp = [Option<(SystemTime, u64)>; 2];

/// How often one Antigravity conversation database is copied and read, at
/// most, as agent-tail's own tracker holds it to.
const DATABASE_EVERY: Duration = Duration::from_secs(1);

/// A subagent's transcript: how much of it was fed, and its `.meta.json`
/// as last read.
#[derive(Debug, Default)]
struct Helper {
    offset: u64,
    meta: Option<(SystemTime, u64)>,
}

/// A point in an agent's transcript to wait for an answer after: what
/// `vibe_wait` waits from (PRD: MCP interface). Take it before the send.
/// The default is before anything was read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Mark {
    generation: u64,
    received: u64,
    last_at: Option<Timestamp>,
    inputs: u64,
    /// Whether the agent was at work when it was taken.
    busy: bool,
}

impl Tail {
    /// A tail on the Claude transcripts in `project_dir`, its directory for
    /// sessions run in `worktree`, of an agent launched as `session_id`.
    /// agent-tail's idle window is `idle_debounce`, the host's.
    pub fn new(
        project_dir: PathBuf,
        worktree: &Path,
        session_id: &str,
        idle_debounce: Duration,
    ) -> Tail {
        Tail::of(
            AgentKind::Claude,
            project_dir,
            worktree,
            session_id,
            idle_debounce,
        )
    }

    /// [`Tail::new`] for the transcripts of `kind`, read with its own adapter.
    pub fn of(
        kind: AgentKind,
        project_dir: PathBuf,
        worktree: &Path,
        session_id: &str,
        idle_debounce: Duration,
    ) -> Tail {
        Tail {
            harness: harness_of(kind),
            since: None,
            project_dir,
            worktree: worktree.to_string_lossy().into_owned(),
            launched: session_id.to_owned(),
            debounce: idle_debounce,
            followed: None,
            candidate: None,
            generation: 0,
            probes: HashMap::new(),
            subagents: HashMap::new(),
        }
    }

    /// Takes only sessions that began at `since` or later, when the agent was
    /// made. For an agent that names its own sessions, which has nothing else
    /// to tell its own from one an earlier agent left under the same path.
    pub fn since(mut self, since: SystemTime) -> Tail {
        self.since = Some(since);
        self
    }

    /// The session it follows: the launch's, or a newer one after a
    /// `/clear`.
    pub fn session_id(&self) -> &str {
        self.followed
            .as_ref()
            .map_or(&self.launched, |f| &f.session_id)
    }

    /// The transcript it follows, once there is one.
    pub fn transcript(&self) -> Option<&Path> {
        self.followed.as_ref().map(|f| f.path.as_path())
    }

    /// Moves it to another project directory: Claude's directory for a
    /// long path is only known once it exists.
    pub fn set_project_dir(&mut self, dir: PathBuf) {
        if dir != self.project_dir {
            self.project_dir = dir;
            self.followed = None;
            self.candidate = None;
            self.generation += 1;
        }
    }

    /// Sets agent-tail's idle window to a new idle debounce. The
    /// transcript is read again from the start on the next poll, with the
    /// new window.
    pub fn set_idle_debounce(&mut self, idle_debounce: Duration) {
        if idle_debounce == self.debounce {
            return;
        }
        self.debounce = idle_debounce;
        let window = self.window();
        for f in [&mut self.followed, &mut self.candidate]
            .into_iter()
            .flatten()
        {
            f.reset(window);
        }
    }

    /// agent-tail's idle window: the idle debounce, but never shorter than
    /// its wait before guessing a permission prompt, or a short debounce
    /// would hide every prompt behind `idle`.
    fn window(&self) -> Duration {
        self.debounce.max(stall_after() + Duration::from_secs(1))
    }

    /// Reads what was written since the last poll: a newer session if
    /// there is one, what was appended to the transcript, and its
    /// subagents'. Says whether anything was read.
    pub fn poll(&mut self) -> bool {
        let mut changed = self.choose();
        let window = self.window();
        let Some(f) = &mut self.followed else {
            return changed;
        };
        match f.read(window) {
            Fed::Nothing => {}
            Fed::Appended => changed = true,
            Fed::Replaced => {
                changed = true;
                self.generation += 1;
            }
        }
        changed |= f.read_helpers(&self.project_dir);
        changed |= f.read_database(&self.worktree);
        changed
    }

    /// The paths whose changes are worth a poll: the project directory
    /// (its parent until it exists) and the transcript. Subagents' are
    /// left to the poll, so each agent costs a descriptor or two where
    /// watching needs one per file.
    pub fn watch_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if self.project_dir.is_dir() {
            paths.push(self.project_dir.clone());
        } else if let Some(parent) = self.project_dir.parent() {
            paths.push(parent.to_owned());
        }
        for f in [&self.followed, &self.candidate].into_iter().flatten() {
            paths.push(f.path.clone());
            // A permission prompt writes only to the conversation's database.
            if let Some(db) = f.database() {
                paths.extend(db.parent().map(Path::to_owned));
            }
        }
        if self.harness == Harness::Antigravity {
            paths.extend(
                vibe_core::transcripts::antigravity_cache(&self.project_dir)
                    .and_then(|c| c.parent().map(Path::to_owned)),
            );
        }
        paths
    }

    /// What the agent is doing as of `now`, from what's been read.
    pub fn status(&self, now: Timestamp) -> Status {
        let Some(f) = &self.followed else {
            return Status::unknown();
        };
        let state = f.reducer.state(now);
        let last = [state.last_at, state.last_write]
            .into_iter()
            .flatten()
            .reduce(|a, b| if b > a { b } else { a });
        let quiet =
            last.is_some_and(|t| now.as_secs_f64() - t.as_secs_f64() > self.debounce.as_secs_f64());
        if state.activity != agent_tail::Activity::Idle {
            return Status::from_state(&state, quiet, last, &f.path, now);
        }
        let Some(last) = last else {
            return Status::from_state(&state, quiet, None, &f.path, now);
        };
        // agent-tail says only that nothing was written for its idle window.
        // What the agent was doing as the window closed is still what it's
        // doing: a question stays a question. A millisecond inside it, as
        // its end is a sum of floats.
        let at = Timestamp::from_secs_f64(last.as_secs_f64() + self.window().as_secs_f64() - 0.001);
        Status::from_state(&f.reducer.state(at), quiet, Some(last), &f.path, now)
    }

    /// Where the transcript is now, for [`Tail::answered`]. Poll first, so
    /// it's after everything already written.
    pub fn mark(&self, now: Timestamp) -> Mark {
        let f = self.followed.as_ref();
        Mark {
            generation: self.generation,
            received: f.map_or(0, |f| f.reducer.received()),
            last_at: f.and_then(|f| f.reducer.state(Timestamp::EPOCH).last_at),
            inputs: f.map_or(0, |f| f.inputs),
            // At work by the transcript alone: an inferred permission
            // prompt isn't, as approving one writes no prompt of the user's.
            busy: state_of(self.status(now).activity) == AgentState::Busy,
        }
    }

    /// Whether the agent has answered what was sent after `mark` (PRD: MCP
    /// interface, `vibe_wait`). Quiet alone isn't an answer: right after a
    /// send, the transcript still ends where the last turn did.
    ///
    /// Its transcript must have moved on since; if it was at work when the
    /// mark was taken, by a prompt or interrupt of the user's, as the end
    /// of the turn it was in is no answer to a send it hasn't read yet. And
    /// it must have settled: firmly at rest or asking something, or waiting
    /// on what may be a permission prompt for [`INFERRED_QUIET`], as a long
    /// silent tool run looks the same until then.
    pub fn answered(&self, mark: &Mark, now: Timestamp) -> bool {
        self.moved_since(mark) && self.status(now).settled(now)
    }

    /// What `vibe_wait` takes for an answer to what was sent after `mark`:
    /// the transcript moved on since, as for [`Tail::answered`], and the
    /// agent has stopped. A permission prompt counts as soon as agent-tail
    /// infers one, not after [`INFERRED_QUIET`]: the caller, which can read
    /// the screen, holds an inferred one to the state clients see, which
    /// stays busy through a long silent tool run until the screen shows the
    /// dialog (see [`Status::asks_approval`]). Unless `background` is set, a turn
    /// that ended with work still running in the background counts too, as
    /// a server left running never finishes.
    pub fn answered_after(&self, mark: &Mark, now: Timestamp, background: bool) -> bool {
        if !self.moved_since(mark) {
            return false;
        }
        let status = self.status(now);
        status.settled(now)
            || status.activity == Activity::AwaitingApproval
            || !background && status.activity == Activity::BackgroundWork
    }

    /// Whether the transcript has moved on since `mark`; if the agent was
    /// at work when the mark was taken, by a prompt or interrupt of the
    /// user's, as the end of the turn it was in is no answer to a send it
    /// hasn't read yet.
    pub fn moved_since(&self, mark: &Mark) -> bool {
        let Some(f) = &self.followed else {
            return false;
        };
        self.generation != mark.generation
            || if mark.busy {
                f.inputs > mark.inputs
            } else {
                // Or it took a prompt since: Antigravity dates its entries to
                // the second, so a quick turn can end in the second the last
                // one did.
                f.inputs > mark.inputs
                    || f.reducer.received() > mark.received
                        && f.reducer.state(Timestamp::EPOCH).last_at != mark.last_at
            }
    }

    /// Picks the transcript to follow, and says whether it changed.
    fn choose(&mut self) -> bool {
        let current_id = self.session_id().to_owned();
        let harness = self.harness;
        let current = self.locate(&current_id);
        let current_mtime = file_mtime(&current);
        let current_began = current_mtime
            .and_then(|_| self.probe(&current))
            .and_then(|p| p.began);
        // The newest session in the worktree that began after this one.
        let mut newer: Option<(SystemTime, Option<Timestamp>, PathBuf, String)> = None;
        for (path, id) in self.sessions_beside(&current) {
            // Not followed through a symlink, as agent-tail doesn't.
            let Some(mtime) = file_mtime(&path) else {
                continue;
            };
            if current_mtime.is_some_and(|m| mtime <= m)
                || newer.as_ref().is_some_and(|(m, ..)| mtime <= *m)
            {
                continue;
            }
            let Some(probe) = self.probe(&path) else {
                continue;
            };
            if probe.cwd != self.worktree {
                continue;
            }
            // A session that began before this one is an old one written
            // to again, such as a late title: never gone back to.
            if let (Some(began), Some(current)) = (probe.began, current_began)
                && began <= current
            {
                continue;
            }
            // Nor one from before the agent was: another's, in a worktree
            // that had this path before. A second's slack, for a clock read
            // either side of the launch.
            // One that doesn't say when it began can't be told from that.
            if let Some(since) = self.since
                && probe.began.is_none_or(|began| {
                    began.as_secs_f64() + 1.0 < Timestamp::from(since).as_secs_f64()
                })
            {
                continue;
            }
            newer = Some((mtime, probe.began, path, id));
        }
        let Some((_, _, path, session_id)) = newer else {
            self.candidate = None;
            if self.followed.is_none() && current_mtime.is_some() {
                self.follow(Followed::new(harness, current, current_id, self.window()));
                return true;
            }
            return false;
        };
        let window = self.window();
        if self.candidate.as_ref().is_none_or(|c| c.path != path) {
            self.candidate = Some(Followed::new(harness, path, session_id, window));
        }
        let candidate = self.candidate.as_mut().expect("just set");
        candidate.read(window);
        // A subagent's conversation is a folder beside its parent's, in the
        // same working directory: not the agent's own session.
        if let Some(parent) = candidate.reducer.subagent_of() {
            // Remembered, so the one that started it is looked at next time
            // and this one isn't read again.
            self.subagents
                .insert(candidate.path.clone(), parent.to_owned());
            self.candidate = None;
            if self.followed.is_none() && current_mtime.is_some() {
                self.follow(Followed::new(harness, current, current_id, window));
                return true;
            }
            return false;
        }
        // Before anything moves in it, a new session is only a `/clear` (or
        // a start): keep to the one that says what the agent last did.
        let said =
            candidate.reducer.state(Timestamp::EPOCH).activity != agent_tail::Activity::Unknown;
        if said || current_mtime.is_none() {
            let candidate = self.candidate.take().expect("just set");
            self.follow(candidate);
            return true;
        }
        if self.followed.is_none() && current_mtime.is_some() {
            self.follow(Followed::new(harness, current, current_id, window));
            return true;
        }
        false
    }

    /// Where the transcript of session `id` is, or would be.
    fn locate(&self, id: &str) -> PathBuf {
        match self.harness {
            Harness::Antigravity => {
                vibe_core::transcripts::antigravity_transcript(&self.project_dir, id)
            }
            Harness::Codex => {
                if let Some(f) = self.followed.as_ref().filter(|f| f.session_id == id) {
                    return f.path.clone();
                }
                let mut found = None;
                vibe_core::transcripts::walk_days_from(
                    &self.project_dir,
                    self.first_day(),
                    &mut |file| {
                        let is_it = session_of_path(Harness::Codex, file).is_some_and(|s| s == id);
                        if is_it {
                            found = Some(file.to_owned());
                        }
                        is_it
                    },
                );
                // Nowhere yet: a name nothing has, so it reads as not written.
                found.unwrap_or_else(|| self.project_dir.join(format!("{id}.jsonl")))
            }
            harness => transcript_path(harness, &self.project_dir, id)
                .unwrap_or_else(|| self.project_dir.join(format!("{id}.jsonl"))),
        }
    }

    /// The first day a session of this agent's could be filed under: the day
    /// before it was made, by UTC, as Codex files a session under its local
    /// day, which is never further off than that. Once it has a session, a
    /// newer one can only be from yesterday on, so an old agent doesn't walk
    /// every day since it was made each poll.
    fn first_day(&self) -> Option<(u32, u32, u32)> {
        let mut since = self.since?;
        if self.followed.is_some() {
            since = since.max(SystemTime::now());
        }
        let since = since.duration_since(UNIX_EPOCH).ok()?.as_secs();
        let (y, m, d) = vibe_core::time::civil_from_days((since / 86_400) as i64 - 1);
        Some((y as u32, m, d))
    }

    /// Every other transcript that could be this worktree's, with the session
    /// each holds: Claude's and Pi's directory of them; Codex's days since the
    /// agent was made; the one conversation Antigravity says is the newest
    /// here.
    fn sessions_beside(&self, current: &Path) -> Vec<(PathBuf, String)> {
        let harness = self.harness;
        let mut found = Vec::new();
        let mut take = |path: &Path| {
            if path != current
                && let Some(id) = session_of_path(harness, path)
            {
                found.push((path.to_owned(), id.to_owned()));
            }
        };
        match harness {
            Harness::Antigravity => {
                let mut newest = vibe_core::transcripts::antigravity_conversation_in(
                    &self.project_dir,
                    Path::new(&self.worktree),
                );
                // While a subagent works, it's the subagent's that's named:
                // the agent's own is the one that started it.
                for _ in 0..8 {
                    let Some(id) = &newest else { break };
                    let path =
                        vibe_core::transcripts::antigravity_transcript(&self.project_dir, id);
                    match self.subagents.get(&path) {
                        Some(parent) => newest = Some(parent.clone()),
                        None => break,
                    }
                }
                if let Some(id) = newest.filter(|id| vibe_core::transcripts::is_id(id)) {
                    take(&vibe_core::transcripts::antigravity_transcript(
                        &self.project_dir,
                        &id,
                    ));
                }
            }
            Harness::Codex => {
                vibe_core::transcripts::walk_days_from(
                    &self.project_dir,
                    self.first_day(),
                    &mut |file| {
                        take(file);
                        false
                    },
                );
            }
            _ => {
                for e in fs::read_dir(&self.project_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    take(&e.path());
                }
            }
        }
        found
    }

    fn follow(&mut self, f: Followed) {
        self.followed = Some(f);
        self.generation += 1;
    }

    /// The working directory a transcript records, and when it began, once
    /// it records them.
    fn probe(&mut self, path: &Path) -> Option<Probe> {
        if let Some(p) = self.probes.get(path) {
            return Some(p.clone());
        }
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|f| f.take(CWD_PROBE).read_to_end(&mut bytes))
            .ok()?;
        let mut cwd = None;
        let mut began = None;
        for e in agent_tail::parse_lines(self.harness, &bytes, ParseMode::Lean) {
            if e.sidechain {
                continue;
            }
            began = began.or(e.at);
            if let TailEvent::SessionInfo { cwd: Some(c), .. } = e.kind {
                cwd = cwd.or(Some(c));
            }
            if cwd.is_some() && began.is_some() {
                break;
            }
        }
        // No line of Antigravity's says where it ran: a conversation is only
        // ever looked at because the cache named it for this worktree.
        if self.harness == Harness::Antigravity && !bytes.is_empty() {
            cwd = Some(self.worktree.clone());
        }
        // Codex says what started a session on its first line. Only one from
        // its terminal UI is the agent's own: a subagent's thread, or a
        // `codex exec` the agent ran in its worktree, is filed beside it with
        // the same cwd. Nowhere is a cwd that's no worktree's.
        if self.harness == Harness::Codex && !codex_is_interactive(&bytes) {
            cwd = cwd.map(|_| String::new());
        }
        let probe = Probe { cwd: cwd?, began };
        self.probes.insert(path.to_owned(), probe.clone());
        Some(probe)
    }
}

/// What a read of the transcript found.
enum Fed {
    Nothing,
    Appended,
    /// It was shorter than what had been read, or another file: replaced
    /// or truncated, so it was read again from the start.
    Replaced,
}

impl Followed {
    fn new(harness: Harness, path: PathBuf, session_id: String, window: Duration) -> Followed {
        Followed {
            harness,
            reducer: reducer(harness, &path, window),
            path,
            session_id,
            seen: None,
            helpers: HashMap::new(),
            inputs: 0,
            database: None,
        }
    }

    /// Antigravity's database for this conversation, beside its transcripts.
    fn database(&self) -> Option<PathBuf> {
        (self.harness == Harness::Antigravity)
            .then(|| agent_tail::antigravity_db_path(&self.path))
            .flatten()
    }

    /// Hands the reducer what only Antigravity's conversation database says: a
    /// permission prompt or a question that's waiting, an Esc while the model
    /// was thinking, an API error it gave up on. None of those has a line in
    /// the transcript. Read when its files changed, and says whether it was.
    fn read_database(&mut self, worktree: &str) -> bool {
        let Some(db) = self.database() else {
            return false;
        };
        self.reducer.set_cwd(worktree);
        let stamp_of = |p: &Path| {
            fs::metadata(p)
                .ok()
                .and_then(|m| Some((m.modified().ok()?, m.len())))
        };
        let mut wal = db.clone().into_os_string();
        wal.push("-wal");
        let stamp: DbStamp = [stamp_of(&db), stamp_of(Path::new(&wal))];
        if let Some((seen, at)) = &self.database
            && (*seen == stamp || at.elapsed() < DATABASE_EVERY)
        {
            return false;
        }
        self.database = Some((stamp, std::time::Instant::now()));
        let conversation = stamp[0]
            .is_some()
            .then(|| agent_tail::read_antigravity_db(&db).ok())
            .flatten();
        self.reducer
            .set_antigravity_conversation(conversation.as_ref());
        true
    }

    /// Starts over, to be read again from the start.
    fn reset(&mut self, window: Duration) {
        self.reducer = reducer(self.harness, &self.path, window);
        self.seen = None;
        self.helpers.clear();
        self.database = None;
    }

    fn read(&mut self, window: Duration) -> Fed {
        let Ok(meta) = fs::metadata(&self.path) else {
            return Fed::Nothing;
        };
        let (len, mtime) = (meta.len(), meta.modified().unwrap_or(UNIX_EPOCH));
        let inode = (meta.dev(), meta.ino());
        if self.seen == Some((len, mtime, inode)) {
            return Fed::Nothing;
        }
        let first = self.seen.is_none();
        let mut read = Fed::Appended;
        let replaced = self.seen.is_some_and(|(_, _, i)| i != inode);
        if replaced || len < self.reducer.received() {
            self.reset(window);
            read = Fed::Replaced;
        }
        let Ok(mut file) = File::open(&self.path) else {
            return Fed::Nothing;
        };
        let before = self.reducer.consumed();
        if file.seek(SeekFrom::Start(before)).is_err() {
            return Fed::Nothing;
        }
        agent_tail::read_from(
            &mut file,
            &mut self.reducer,
            READ_CHUNK,
            Timestamp::from(mtime),
            &self.path,
        );
        // The user's entries among the lines just taken in, after the first
        // read: what an answer to a send made while at work waits for.
        let after = self.reducer.consumed();
        if !first && !matches!(read, Fed::Replaced) && after > before {
            let mut bytes = Vec::new();
            let taken = file
                .seek(SeekFrom::Start(before))
                .and_then(|_| (&mut file).take(after - before).read_to_end(&mut bytes));
            if taken.is_ok() {
                self.inputs += agent_tail::parse_lines(self.harness, &bytes, ParseMode::Lean)
                    .filter(|e| !e.sidechain && is_input(&e.kind))
                    .count() as u64;
            }
        }
        self.seen = Some((len, mtime, inode));
        read
    }

    /// Feeds what the session's subagents appended, and their
    /// `.meta.json`, as agent-tail's own tracker does.
    fn read_helpers(&mut self, project_dir: &Path) -> bool {
        let dir = subagents_dir(project_dir, &self.session_id);
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        let mut changed = false;
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "jsonl") {
                continue;
            }
            let Some(meta) = e.metadata().ok().filter(fs::Metadata::is_file) else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let len = meta.len();
            let id = path.to_string_lossy().into_owned();
            let helper = self.helpers.entry(path.clone()).or_default();
            if len < helper.offset {
                helper.offset = 0;
            }
            if len > helper.offset {
                let mut bytes = Vec::new();
                let read = File::open(&path).and_then(|mut f| {
                    f.seek(SeekFrom::Start(helper.offset))?;
                    f.read_to_end(&mut bytes)
                });
                if read.is_ok() {
                    let ctx = ChunkCtx {
                        offset: helper.offset,
                        mtime: Timestamp::from(mtime),
                        path: &path,
                    };
                    helper.offset = match self.reducer.feed_helper(&id, &bytes, ctx) {
                        Ok(()) => helper.offset + bytes.len() as u64,
                        Err(_) => 0,
                    };
                    changed = true;
                }
            }
            // `finished` or `stoppedByUser` there is a firm end, even while
            // the helper's last entry is a pending tool.
            let meta_path = path.with_extension("meta.json");
            if let Ok(m) = fs::metadata(&meta_path) {
                let seen = (m.modified().unwrap_or(UNIX_EPOCH), m.len());
                if helper.meta != Some(seen)
                    && let Ok(bytes) = fs::read(&meta_path)
                {
                    self.reducer.feed_helper_meta(&id, &bytes);
                    helper.meta = Some(seen);
                    changed = true;
                }
            }
            self.reducer.helper_written(Timestamp::from(mtime));
        }
        changed
    }
}

/// Whether an entry is the user's: a prompt that starts a turn, or an
/// interrupt.
fn is_input(kind: &TailEvent) -> bool {
    match kind {
        TailEvent::UserPrompt { starts_turn, .. } => *starts_turn,
        TailEvent::TurnEnd { reason, .. } => {
            matches!(reason, agent_tail::TurnEndReason::Interrupted)
        }
        _ => false,
    }
}

fn harness_of(kind: AgentKind) -> Harness {
    match kind {
        AgentKind::Claude => Harness::ClaudeCode,
        AgentKind::Pi => Harness::Pi,
        AgentKind::Codex => Harness::Codex,
        AgentKind::Antigravity => Harness::Antigravity,
    }
}

/// Whether a Codex transcript beginning with `bytes` is a session of its
/// terminal UI: its `session_meta` says `source: "cli"`, where an `exec` run
/// says `exec` and a subagent's thread names its parent. One that doesn't say
/// is taken for one, as before Codex said.
fn codex_is_interactive(bytes: &[u8]) -> bool {
    let first = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    let Ok(line) = serde_json::from_slice::<serde_json::Value>(first) else {
        return true;
    };
    let payload = &line["payload"];
    let cli = match &payload["source"] {
        serde_json::Value::Null => true,
        source => source == "cli",
    };
    let users = match &payload["thread_source"] {
        serde_json::Value::Null => true,
        source => source == "user",
    };
    cli && users
}

/// The session the transcript at `path` holds, by where and what it's called.
fn session_of_path(harness: Harness, path: &Path) -> Option<&str> {
    match harness {
        Harness::Antigravity => vibe_core::transcripts::antigravity_conversation_of(path),
        Harness::Codex => path
            .file_name()?
            .to_str()
            .and_then(vibe_core::transcripts::codex_session_of_file),
        harness => session_of_file(harness, path.file_name()?.to_str()?),
    }
}

/// The session a transcript's file name says it holds.
fn session_of_file(harness: Harness, name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".jsonl")?;
    match harness {
        // `<ISO time>_<session id>`; the time has no `_` in it.
        Harness::Pi => stem
            .split_once('_')
            .map(|(_, id)| id)
            .filter(|id| !id.is_empty()),
        _ => Some(stem),
    }
}

/// The transcript of session `id` in `dir`, where its name doesn't say it
/// exactly: Pi's starts with the time it began. None until it's written.
fn transcript_path(harness: Harness, dir: &Path, id: &str) -> Option<PathBuf> {
    if !matches!(harness, Harness::Pi) {
        return None;
    }
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .find(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| session_of_file(harness, n))
                .is_some_and(|s| s == id)
        })
        .map(|e| e.path())
}

fn reducer(harness: Harness, path: &Path, window: Duration) -> SessionReducer {
    let options = ReducerOptions {
        idle_after: window,
        ..ReducerOptions::default()
    };
    let mut r = SessionReducer::new(harness, options);
    r.set_path(path);
    r
}

fn subagents_dir(project_dir: &Path, session_id: &str) -> PathBuf {
    project_dir.join(session_id).join("subagents")
}

/// A regular file's mtime, not through a symlink.
fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .and_then(|m| m.modified().ok())
}

/// What an agent is doing, as its transcript says.
#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub activity: Activity,
    pub certainty: Certainty,
    /// When the activity began.
    pub since: Option<Timestamp>,
    /// The newest write to the transcript or a subagent's.
    pub last_write: Option<Timestamp>,
    /// What quiet is measured from: the later of the last entry that moved
    /// the activity and the last write.
    pub quiet_since: Option<Timestamp>,
    /// Nothing has been written for the idle debounce. `activity` is still
    /// what it was before.
    pub quiet: bool,
    pub title: Option<String>,
    /// The latest thing it did, as a line.
    pub line: Option<String>,
    pub pending_wakeups: Vec<Wakeup>,
    pub stop_reason: Option<StopReason>,
    pub resets_at: Option<Timestamp>,
    pub error: Option<String>,
    /// The transcript it's from; none before one is found.
    pub transcript: Option<PathBuf>,
    /// When it was read: what an inferred permission prompt's quiet is
    /// measured to. None before a transcript is found.
    pub as_of: Option<Timestamp>,
    /// What the agent's screen says of an inferred permission prompt, once
    /// the caller has read it: `Some(true)` when it shows the dialog (see
    /// [`approval_on_screen`]), which confirms the guess at once, and
    /// `Some(false)` when it doesn't, which rules it out however long the
    /// tool runs. `None` when it couldn't be read.
    pub prompt_on_screen: Option<bool>,
}

/// A wakeup the agent has armed and that hasn't fired.
#[derive(Debug, Clone, PartialEq)]
pub struct Wakeup {
    pub kind: WakeupKind,
    pub due_at: Option<Timestamp>,
    pub certainty: Certainty,
    pub recurring: bool,
    pub reason: Option<String>,
}

/// The state clients see for a firm activity, while the agent's session
/// runs (PRD: MCP interface, States). Asleep, paused and exited are
/// `vibed`'s. An inferred permission prompt is [`Status::state`]'s call.
pub fn state_of(activity: Activity) -> AgentState {
    match activity {
        Activity::Thinking | Activity::RunningTool | Activity::BackgroundWork => AgentState::Busy,
        // Nothing read yet: Claude is starting on its prompt.
        Activity::Unknown => AgentState::Busy,
        Activity::AwaitingAnswer | Activity::AwaitingApproval => AgentState::Question,
        Activity::Done | Activity::Interrupted | Activity::Errored => AgentState::Idle,
    }
}

impl Status {
    /// Before any transcript is read.
    pub fn unknown() -> Status {
        Status {
            activity: Activity::Unknown,
            certainty: Certainty::Firm,
            since: None,
            last_write: None,
            quiet_since: None,
            quiet: false,
            title: None,
            line: None,
            pending_wakeups: Vec::new(),
            stop_reason: None,
            resets_at: None,
            error: None,
            transcript: None,
            as_of: None,
            prompt_on_screen: None,
        }
    }

    fn from_state(
        s: &SessionState,
        quiet: bool,
        quiet_since: Option<Timestamp>,
        transcript: &Path,
        now: Timestamp,
    ) -> Status {
        let activity = activity(s.activity);
        Status {
            activity,
            certainty: certainty(s.certainty),
            // Before an entry that moves it, agent-tail's `since` is only
            // the file's mtime.
            since: s.since.filter(|_| activity != Activity::Unknown),
            last_write: s.last_write,
            quiet_since,
            quiet,
            title: Some(s.meta.title.clone()).filter(|t| !t.is_empty()),
            line: s.recent.last().map(ToString::to_string),
            pending_wakeups: s
                .pending_wakeups
                .iter()
                .map(|w| Wakeup {
                    kind: match w.kind {
                        agent_tail::WakeupKind::Loop => WakeupKind::Loop,
                        // A kind this version doesn't know keeps its agent
                        // awake, as a cron job does.
                        _ => WakeupKind::Cron,
                    },
                    due_at: w.due_at,
                    certainty: certainty(w.certainty),
                    recurring: w.recurring,
                    reason: w.reason.clone(),
                })
                .collect(),
            stop_reason: match s.stop_reason {
                Some(agent_tail::StopReason::UsageLimit) => Some(StopReason::UsageLimit),
                _ => None,
            },
            resets_at: s.resets_at,
            error: s.error.clone(),
            transcript: Some(transcript.to_owned()),
            as_of: Some(now),
            prompt_on_screen: None,
        }
    }

    /// The state clients see, while the agent's session runs: what
    /// [`state_of`] says, but an inferred permission prompt is still busy
    /// until it's confirmed (see [`Status::asks_approval`]). Claude in auto
    /// mode writes nothing while a long tool call runs, so 20 s of quiet
    /// mid-call looks just like a prompt; only a real one raises the hand.
    pub fn state(&self) -> AgentState {
        if self.activity == Activity::AwaitingApproval && !self.asks_approval() {
            return AgentState::Busy;
        }
        state_of(self.activity)
    }

    /// Whether it reads as in the middle of a turn, or as not having started.
    pub fn open_turn(&self) -> bool {
        matches!(
            self.activity,
            Activity::Unknown
                | Activity::Thinking
                | Activity::RunningTool
                | Activity::BackgroundWork
        )
    }

    /// An open turn from before `at` is over: the agent was launched then with
    /// nothing to do. Written since, it's a turn of this launch and stands. By
    /// the file's own time where there is one, which is this machine's clock
    /// and not a VM's.
    pub fn at_rest_since(mut self, at: Timestamp) -> Status {
        let last = self.last_write.or(self.quiet_since);
        if self.open_turn() && last.is_none_or(|t| t <= at) {
            self.activity = if self.transcript.is_some() {
                Activity::Interrupted
            } else {
                Activity::Done
            };
            self.certainty = Certainty::Firm;
            self.since = Some(at);
        }
        self
    }

    /// Whether a turn may have failed before it started, which only the screen
    /// can say: no transcript or nothing past the prompt, and nothing written
    /// for `after`. A tool that's running has started.
    pub fn pi_may_have_failed(&self, now: Timestamp, after: Duration) -> bool {
        matches!(self.activity, Activity::Unknown | Activity::Thinking)
            && self
                .last_write
                .or(self.quiet_since)
                .is_none_or(|t| now.as_secs_f64() - t.as_secs_f64() >= after.as_secs_f64())
    }

    /// The screen shows that the turn failed with `error`.
    pub fn failed_on_screen(mut self, error: String) -> Status {
        self.activity = Activity::Errored;
        self.certainty = Certainty::Firm;
        self.error = Some(error);
        self
    }

    /// Whether it's surely waiting on a permission prompt: agent-tail says
    /// so firmly, or the screen shows the dialog. Only where the screen
    /// couldn't be read does a guess that has stood for [`INFERRED_QUIET`]
    /// count (PRD: Going to sleep, Permission prompts); a screen without
    /// the dialog is a long tool run, however long.
    pub fn asks_approval(&self) -> bool {
        match (self.activity, self.certainty) {
            (Activity::AwaitingApproval, Certainty::Firm) => true,
            (Activity::AwaitingApproval, Certainty::Inferred) => match self.prompt_on_screen {
                Some(shown) => shown,
                None => self.as_of.is_some_and(|now| self.inferred_quiet(now)),
            },
            _ => false,
        }
    }

    /// A permission prompt agent-tail only guesses at: what the caller
    /// should look at the screen for.
    pub fn inferred_approval(&self) -> bool {
        self.activity == Activity::AwaitingApproval && self.certainty == Certainty::Inferred
    }

    /// An inferred permission prompt not confirmed: busy, as far as anyone
    /// can tell.
    pub fn unconfirmed_approval(&self) -> bool {
        self.activity == Activity::AwaitingApproval && !self.asks_approval()
    }

    /// Quiet for [`INFERRED_QUIET`] as of `now`.
    fn inferred_quiet(&self, now: Timestamp) -> bool {
        self.quiet_since
            .is_some_and(|t| now.as_secs_f64() - t.as_secs_f64() >= INFERRED_QUIET.as_secs_f64())
    }

    /// Firmly at rest: what an agent may sleep in (PRD: Going to sleep,
    /// At rest). An inferred wait for approval is left to the caller's
    /// longer quiet period.
    pub fn at_rest(&self) -> bool {
        self.certainty == Certainty::Firm
            && matches!(
                self.activity,
                Activity::Done
                    | Activity::Interrupted
                    | Activity::Errored
                    | Activity::AwaitingAnswer
            )
    }

    /// Firmly at rest or asking something, or waiting on what may be a
    /// permission prompt for [`INFERRED_QUIET`]: what an answer to a send
    /// waits for.
    pub fn settled(&self, now: Timestamp) -> bool {
        if self.at_rest() {
            return true;
        }
        match (self.activity, self.certainty) {
            (Activity::AwaitingApproval, Certainty::Firm) => true,
            (Activity::AwaitingApproval, Certainty::Inferred) => self.inferred_quiet(now),
            _ => false,
        }
    }

    /// "limited until …", for an agent stopped by a usage limit.
    pub fn limited_until(&self) -> Option<String> {
        if self.stop_reason != Some(StopReason::UsageLimit) {
            return None;
        }
        Some(match self.resets_at {
            Some(t) => format!("limited until {}", rfc3339(secs(t))),
            None => "limited until its usage limit resets".to_owned(),
        })
    }

    /// As the socket API sends it.
    pub fn to_rpc(&self) -> rpc::AgentStatus {
        let time = |t: Option<Timestamp>| t.map(|t| rfc3339(secs(t)));
        rpc::AgentStatus {
            activity: self.activity,
            certainty: self.certainty,
            since: time(self.since),
            title: self.title.clone(),
            line: self.line.clone(),
            pending_wakeups: self
                .pending_wakeups
                .iter()
                .map(|w| rpc::Wakeup {
                    kind: w.kind,
                    due_at: time(w.due_at),
                    certainty: w.certainty,
                    recurring: w.recurring,
                    reason: w.reason.clone(),
                })
                .collect(),
            stop_reason: self.stop_reason,
            resets_at: time(self.resets_at),
            error: self.error.clone(),
        }
    }
}

/// Whole seconds, rounded down.
fn secs(t: Timestamp) -> i64 {
    t.as_secs_f64().floor() as i64
}

fn activity(a: agent_tail::Activity) -> Activity {
    use agent_tail::Activity as A;
    match a {
        A::AwaitingAnswer => Activity::AwaitingAnswer,
        A::AwaitingApproval => Activity::AwaitingApproval,
        A::RunningTool => Activity::RunningTool,
        A::Thinking => Activity::Thinking,
        A::BackgroundWork => Activity::BackgroundWork,
        A::Done => Activity::Done,
        A::Interrupted => Activity::Interrupted,
        A::Errored => Activity::Errored,
        // Only for no writes in the idle window, which `Tail::status` looks
        // behind; a turn that's over either way.
        A::Idle => Activity::Done,
        _ => Activity::Unknown,
    }
}

fn certainty(c: agent_tail::Certainty) -> Certainty {
    match c {
        agent_tail::Certainty::Firm => Certainty::Firm,
        agent_tail::Certainty::Inferred => Certainty::Inferred,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0b5c3f6e-0000-4000-8000-000000000001";

    fn t(s: &str) -> Timestamp {
        Timestamp::parse_rfc3339(s).unwrap()
    }

    fn user(cwd: &str, at: &str, text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "sessionId": ID, "cwd": cwd, "timestamp": at,
                "message": {"role": "user", "content": text}})
        )
    }

    fn reply(cwd: &str, at: &str, text: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "assistant", "sessionId": ID, "cwd": cwd, "timestamp": at,
                "message": {"id": format!("msg-{at}"), "role": "assistant", "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": text}]}})
        )
    }

    fn ask(cwd: &str, at: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "assistant", "sessionId": ID, "cwd": cwd, "timestamp": at,
                "message": {"id": format!("msg-{at}"), "role": "assistant", "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": "toolu_1", "name": "AskUserQuestion",
                        "input": {"questions": [{"question": "Red or blue?", "header": "Colour",
                            "multiSelect": false, "options": [{"label": "Red"}, {"label": "Blue"}]}]}}]}})
        )
    }

    struct World {
        _dir: tempfile::TempDir,
        project: PathBuf,
        worktree: PathBuf,
    }

    fn world() -> World {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects/-w-app");
        fs::create_dir_all(&project).unwrap();
        World {
            project,
            worktree: PathBuf::from("/w/app"),
            _dir: dir,
        }
    }

    /// Appends `text`, and dates the file by its last entry, as Claude's
    /// writes do: agent-tail measures quiet from the later of the two.
    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
        let last = fs::read_to_string(path)
            .unwrap()
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find_map(|v| v["timestamp"].as_str().map(t))
            .unwrap_or_else(|| t("2026-10-30T12:00:00Z"));
        f.set_modified(last.to_system_time()).unwrap();
    }

    fn titled(at: &str, title: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "ai-title", "aiTitle": title, "sessionId": ID, "timestamp": at})
        )
    }

    #[test]
    fn no_transcript_is_unknown_and_busy() {
        let w = world();
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        assert!(!tail.poll());
        let s = tail.status(t("2026-10-30T12:00:00Z"));
        assert_eq!(s, Status::unknown());
        assert_eq!(s.state(), AgentState::Busy);
        assert_eq!(
            s.to_rpc(),
            rpc::AgentStatus {
                activity: Activity::Unknown,
                certainty: Certainty::Firm,
                since: None,
                title: None,
                line: None,
                pending_wakeups: vec![],
                stop_reason: None,
                resets_at: None,
                error: None,
            }
        );
    }

    #[test]
    fn reads_only_what_was_appended_and_holds_back_half_a_line() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        let prompt = user("/w/app", "2026-10-30T12:00:00Z", "fix the build");
        append(&path, &prompt[..20]);
        assert!(tail.poll(), "found the transcript");
        assert_eq!(
            tail.status(t("2026-10-30T12:00:01Z")).activity,
            Activity::Unknown
        );
        append(&path, &prompt[20..]);
        assert!(tail.poll());
        let s = tail.status(t("2026-10-30T12:00:01Z"));
        assert_eq!(s.activity, Activity::Thinking);
        assert_eq!(s.state(), AgentState::Busy);
        // Claude Code stopped writing a generated title in 2.1.322, so the
        // opening prompt stands in until one comes.
        assert_eq!(s.title.as_deref(), Some("fix the build"));
        assert_eq!(s.line.as_deref(), Some("› fix the build"));
        assert_eq!(s.to_rpc().since.as_deref(), Some("2026-10-30T12:00:00Z"));
        assert!(!tail.poll(), "nothing new");
        append(&path, &titled("2026-10-30T12:00:02Z", "Fix the build"));
        append(&path, &reply("/w/app", "2026-10-30T12:00:05Z", "Fixed."));
        assert!(tail.poll());
        let s = tail.status(t("2026-10-30T12:00:06Z"));
        assert_eq!((s.activity, s.state()), (Activity::Done, AgentState::Idle));
        assert_eq!(s.title.as_deref(), Some("Fix the build"));
        assert!(s.at_rest());
    }

    #[test]
    fn a_question_stays_a_question_past_the_idle_window() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "pick one"));
        append(&path, &ask("/w/app", "2026-10-30T12:00:02Z"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let soon = tail.status(t("2026-10-30T12:00:10Z"));
        assert_eq!(
            (soon.activity, soon.state(), soon.quiet),
            (Activity::AwaitingAnswer, AgentState::Question, false)
        );
        // An hour on, agent-tail would say idle; it's still asking.
        let later = tail.status(t("2026-10-30T13:00:00Z"));
        assert_eq!(
            (later.activity, later.state(), later.quiet),
            (Activity::AwaitingAnswer, AgentState::Question, true)
        );
        assert_eq!(later.since, soon.since);
        assert!(later.at_rest());
    }

    #[test]
    fn a_silent_tool_run_is_busy_then_maybe_a_permission_prompt() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "test it"));
        let call = serde_json::json!({"type": "assistant", "sessionId": ID, "cwd": "/w/app",
            "timestamp": "2026-10-30T12:00:01Z", "message": {"id": "m1", "role": "assistant",
            "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "toolu_9",
            "name": "Bash", "input": {"command": "cargo test"}}]}});
        append(&path, &format!("{call}\n"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let s = tail.status(t("2026-10-30T12:00:05Z"));
        assert_eq!(
            (s.activity, s.state()),
            (Activity::RunningTool, AgentState::Busy)
        );
        assert_eq!(s.line.as_deref(), Some("$ cargo test"));
        // After 20 s with no result, it may be waiting on a permission
        // prompt: a guess, and it says so. Unread, the screen leaves it at
        // work until the guess has stood for INFERRED_QUIET, as a long tool
        // run looks the same; past that it's a question, and stays one past
        // the window.
        let s = tail.status(t("2026-10-30T12:00:30Z"));
        assert_eq!(
            (s.activity, s.certainty, s.state()),
            (
                Activity::AwaitingApproval,
                Certainty::Inferred,
                AgentState::Busy
            )
        );
        assert!(s.unconfirmed_approval() && !s.asks_approval());
        for now in ["2026-10-30T12:05:01Z", "2026-10-30T14:00:00Z"] {
            let s = tail.status(t(now));
            assert_eq!(
                (s.activity, s.certainty, s.state()),
                (
                    Activity::AwaitingApproval,
                    Certainty::Inferred,
                    AgentState::Question
                ),
                "{now}"
            );
            assert!(!s.at_rest() && s.asks_approval() && !s.unconfirmed_approval());
            // A screen read without the dialog: a long tool run, however
            // long it goes (#46).
            let mut read = s.clone();
            read.prompt_on_screen = Some(false);
            assert_eq!(read.state(), AgentState::Busy, "{now}");
            assert!(read.inferred_approval() && read.unconfirmed_approval());
        }
        // The dialog on screen confirms the guess at once.
        let mut s = tail.status(t("2026-10-30T12:00:30Z"));
        s.prompt_on_screen = Some(true);
        assert_eq!(s.state(), AgentState::Question);
        assert!(!s.unconfirmed_approval() && s.inferred_approval());
    }

    /// The false hand-up of #46: Claude in auto mode runs `sleep 60`, so
    /// its transcript stalls mid tool call for a minute with no prompt on
    /// screen. It's at work all the while, never a question.
    #[test]
    fn an_auto_mode_sleep_60_does_not_raise_the_hand_at_20s() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        let mode = serde_json::json!({"type": "permission-mode", "permissionMode": "auto",
            "sessionId": ID});
        append(&path, &format!("{mode}\n"));
        append(
            &path,
            &user("/w/app", "2026-10-30T12:00:00Z", "wait a minute"),
        );
        let call = serde_json::json!({"type": "assistant", "sessionId": ID, "cwd": "/w/app",
            "permissionMode": "auto", "timestamp": "2026-10-30T12:00:01Z",
            "message": {"id": "m1", "role": "assistant", "stop_reason": "tool_use",
                "content": [{"type": "tool_use", "id": "toolu_s", "name": "Bash",
                    "input": {"command": "sleep 60", "description": "Wait a minute"}}]}});
        append(&path, &format!("{call}\n"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let screen = "\
⏺ Bash(sleep 60)
  ⎿  Running…
✻ Waiting… (25s · esc to interrupt)
  ⏵⏵ auto mode on (shift+tab to cycle)
";
        for now in [
            "2026-10-30T12:00:21Z",
            "2026-10-30T12:00:25Z",
            "2026-10-30T12:00:45Z",
            "2026-10-30T12:01:00Z",
            // A longer run, the same: the screen shows no dialog.
            "2026-10-30T12:06:00Z",
        ] {
            let mut s = tail.status(t(now));
            s.prompt_on_screen = Some(crate::approval_on_screen(screen));
            assert_eq!(s.state(), AgentState::Busy, "{now}: {s:?}");
            assert!(!s.asks_approval(), "{now}");
        }
        // The command ends and Claude finishes its turn.
        let result = serde_json::json!({"type": "user", "sessionId": ID, "cwd": "/w/app",
            "timestamp": "2026-10-30T12:01:01Z", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_s", "content": ""}]}});
        append(&path, &format!("{result}\n"));
        append(&path, &reply("/w/app", "2026-10-30T12:01:03Z", "Waited."));
        tail.poll();
        let s = tail.status(t("2026-10-30T12:01:04Z"));
        assert_eq!((s.activity, s.state()), (Activity::Done, AgentState::Idle));
    }

    /// One of Codex's sessions under `sessions`, filed by `day`, begun at
    /// `at` in `cwd`, with a prompt and an answer.
    fn codex_session(sessions: &Path, day: &str, id: &str, cwd: &str, at: &str) -> PathBuf {
        let dir = sessions.join(day);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-2026-10-30T12-00-00-{id}.jsonl"));
        let line = |kind: &str, payload: serde_json::Value| {
            format!(
                "{}\n",
                serde_json::json!({"timestamp": at, "type": kind, "payload": payload})
            )
        };
        let mut text = line(
            "session_meta",
            serde_json::json!({"id": id, "session_id": id, "timestamp": at, "cwd": cwd}),
        );
        text += &line(
            "event_msg",
            serde_json::json!({"type": "task_started", "turn_id": "t1"}),
        );
        // As Codex 0.179 writes a prompt: the item, once it's taken.
        text += &line(
            "event_msg",
            serde_json::json!({"type": "item_completed", "turn_id": "t1", "item": {
                "type": "UserMessage", "id": "u1",
                "content": [{"type": "text", "text": "fix the build", "text_elements": []}],
            }}),
        );
        text += &line(
            "response_item",
            serde_json::json!({"type": "message", "role": "assistant",
                "content": [{"type": "output_text", "text": "Fixed."}]}),
        );
        text += &line(
            "event_msg",
            serde_json::json!({"type": "task_complete", "turn_id": "t1",
                "last_agent_message": "Fixed."}),
        );
        append(&path, &text);
        path
    }

    #[test]
    fn codex_names_its_own_session_which_is_found_by_its_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let made = t("2026-10-30T12:00:00Z").to_system_time();
        let tail = || {
            Tail::of(
                AgentKind::Codex,
                sessions.clone(),
                Path::new("/w/app"),
                ID,
                Duration::from_secs(60),
            )
            .since(made)
        };
        // Nothing of its own yet: the id it was given names no transcript.
        let mut t0 = tail();
        t0.poll();
        assert_eq!((t0.session_id(), t0.transcript()), (ID, None));

        // One an earlier agent left under the same path, and another's from
        // somewhere else: neither is this agent's.
        let before = "0000aaaa-0000-4000-8000-000000000001";
        codex_session(
            &sessions,
            "2026/10/29",
            before,
            "/w/app",
            "2026-10-29T09:00:00Z",
        );
        let elsewhere = "0000bbbb-0000-4000-8000-000000000002";
        codex_session(
            &sessions,
            "2026/10/30",
            elsewhere,
            "/w/other",
            "2026-10-30T12:00:05Z",
        );
        t0.poll();
        assert_eq!((t0.session_id(), t0.transcript()), (ID, None));

        // Its own: begun after it was, in its worktree.
        let own = "0000cccc-0000-4000-8000-000000000003";
        let path = codex_session(
            &sessions,
            "2026/10/30",
            own,
            "/w/app",
            "2026-10-30T12:00:10Z",
        );
        assert!(t0.poll());
        assert_eq!(t0.session_id(), own);
        assert_eq!(t0.transcript(), Some(path.as_path()));
        let s = t0.status(t("2026-10-30T12:00:11Z"));
        assert_eq!(s.activity, Activity::Done);
        let said = crate::last_messages(&path, 10).unwrap();
        let said: Vec<&str> = said.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(said, ["fix the build", "Fixed."]);

        // What the agent runs in its worktree isn't a session of its own: a
        // `codex exec`, or a subagent's thread, says so on its first line.
        std::thread::sleep(Duration::from_millis(20));
        for (id, source, thread) in [
            ("0000dddd-0000-4000-8000-000000000004", "exec", "user"),
            ("0000eeee-0000-4000-8000-000000000005", "cli", "subagent"),
        ] {
            let dir = sessions.join("2026/10/30");
            let at = "2026-10-30T12:05:00Z";
            let meta = serde_json::json!({"timestamp": at, "type": "session_meta", "payload": {
                "id": id, "timestamp": at, "cwd": "/w/app", "source": source,
                "thread_source": thread}});
            let said = serde_json::json!({"timestamp": at, "type": "event_msg", "payload": {
                "type": "task_started", "turn_id": "t9"}});
            append(
                &dir.join(format!("rollout-2026-10-30T12-05-00-{id}.jsonl")),
                &format!("{meta}\n{said}\n"),
            );
        }
        t0.poll();
        assert_eq!(t0.session_id(), own, "kept to its own");

        // A restart knows it by the id it found, wherever it's filed.
        let mut again = Tail::of(
            AgentKind::Codex,
            sessions.clone(),
            Path::new("/w/app"),
            own,
            Duration::from_secs(60),
        )
        .since(made);
        again.poll();
        assert_eq!(again.transcript(), Some(path.as_path()));
        assert!(again.watch_paths().contains(&path));
    }

    #[test]
    fn antigravity_says_which_conversation_is_a_worktrees() {
        let dir = tempfile::tempdir().unwrap();
        let brain = dir.path().join("brain");
        let cache = dir.path().join("cache");
        fs::create_dir_all(&brain).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let conversation = |id: &str, at: &str| {
            let path = vibe_core::transcripts::antigravity_transcript(&brain, id);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut text = format!(
                "{}\n",
                serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT",
                    "type": "USER_INPUT", "status": "DONE", "created_at": at,
                    "content": "<USER_REQUEST>\nfix the build\n</USER_REQUEST>"})
            );
            text += &format!(
                "{}\n",
                serde_json::json!({"step_index": 1, "source": "MODEL",
                    "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": at,
                    "model": "gemini", "content": "Fixed."})
            );
            fs::write(&path, text).unwrap();
            path
        };
        let named = |pairs: serde_json::Value| {
            fs::write(cache.join("last_conversations.json"), pairs.to_string()).unwrap();
        };
        let mut tail = Tail::of(
            AgentKind::Antigravity,
            brain.clone(),
            Path::new("/w/app"),
            ID,
            Duration::from_secs(60),
        )
        .since(t("2026-10-30T12:00:00Z").to_system_time());
        // Another worktree's conversation is there, and isn't this one's.
        let other = "0000aaaa-0000-4000-8000-000000000001";
        conversation(other, "2026-10-30T12:00:05Z");
        named(serde_json::json!({"/w/other": other}));
        tail.poll();
        assert_eq!((tail.session_id(), tail.transcript()), (ID, None));
        // Nor one this path had before the agent was made.
        let before = "0000bbbb-0000-4000-8000-000000000002";
        conversation(before, "2026-10-29T09:00:00Z");
        named(serde_json::json!({"/w/other": other, "/w/app": before}));
        tail.poll();
        assert_eq!((tail.session_id(), tail.transcript()), (ID, None));
        // Its own.
        let own = "0000cccc-0000-4000-8000-000000000003";
        let path = conversation(own, "2026-10-30T12:00:10Z");
        named(serde_json::json!({"/w/other": other, "/w/app": own}));
        assert!(tail.poll());
        assert_eq!(tail.session_id(), own);
        assert_eq!(tail.transcript(), Some(path.as_path()));
        assert_eq!(
            tail.status(t("2026-10-30T12:00:11Z")).activity,
            Activity::Done
        );
        // Its messages read as anyone's do.
        let said = crate::last_messages(&path, 10).unwrap();
        let said: Vec<&str> = said.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(said, ["fix the build", "Fixed."]);
    }

    #[test]
    fn after_a_clear_it_follows_the_newest_session_in_its_worktree() {
        let w = world();
        let old = w.project.join(format!("{ID}.jsonl"));
        append(&old, &user("/w/app", "2026-10-30T12:00:00Z", "first"));
        append(&old, &reply("/w/app", "2026-10-30T12:00:01Z", "ok"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        assert_eq!(tail.session_id(), ID);
        // Claude files sessions by a lossy name of their path: one from
        // another directory may share it, and isn't this agent's.
        std::thread::sleep(Duration::from_millis(20));
        let stranger = w.project.join("5e55e55e-0000-4000-8000-000000000000.jsonl");
        append(
            &stranger,
            &user("/w-app", "2026-10-30T12:01:00Z", "not mine"),
        );
        assert!(!tail.poll());
        assert_eq!(tail.session_id(), ID);
        // `/clear`: a new session in the same worktree.
        std::thread::sleep(Duration::from_millis(20));
        let new_id = "c1ea4ed0-0000-4000-8000-000000000000";
        let new = w.project.join(format!("{new_id}.jsonl"));
        append(&new, &user("/w/app", "2026-10-30T12:02:00Z", "second"));
        append(&new, &titled("2026-10-30T12:02:00Z", "Second"));
        let mark = tail.mark(t("2026-10-30T12:02:00Z"));
        assert!(tail.poll());
        assert_eq!(tail.session_id(), new_id);
        assert_eq!(tail.transcript(), Some(new.as_path()));
        let s = tail.status(t("2026-10-30T12:02:01Z"));
        assert_eq!(
            (s.activity, s.title.as_deref()),
            (Activity::Thinking, Some("Second"))
        );
        assert!(!tail.answered(&mark, t("2026-10-30T12:02:01Z")), "busy");
        append(&new, &reply("/w/app", "2026-10-30T12:02:03Z", "done"));
        tail.poll();
        assert!(tail.answered(&mark, t("2026-10-30T12:02:04Z")));
        // A new tail, as after a restart, finds the same session.
        let mut again = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        again.poll();
        assert_eq!(again.session_id(), new_id);
        assert_eq!(
            again.status(t("2026-10-30T12:02:04Z")),
            tail.status(t("2026-10-30T12:02:04Z"))
        );
    }

    #[test]
    fn an_answer_is_a_move_then_rest_not_just_quiet() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "first"));
        append(&path, &reply("/w/app", "2026-10-30T12:00:01Z", "ok"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let now = t("2026-10-30T12:00:10Z");
        let mark = tail.mark(now);
        // Right after the send, it's still done with the last turn.
        assert!(!tail.answered(&mark, now));
        // A line that moves nothing isn't an answer either.
        append(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({"type": "permission-mode", "permissionMode": "auto", "sessionId": ID})
            ),
        );
        tail.poll();
        assert!(!tail.answered(&mark, now));
        append(&path, &user("/w/app", "2026-10-30T12:00:11Z", "second"));
        tail.poll();
        assert!(!tail.answered(&mark, t("2026-10-30T12:00:12Z")), "working");
        // The prompt and its question in one read count too.
        append(&path, &ask("/w/app", "2026-10-30T12:00:13Z"));
        tail.poll();
        assert!(tail.answered(&mark, t("2026-10-30T12:00:14Z")), "asking");
        let mark = tail.mark(t("2026-10-30T12:00:14Z"));
        assert!(!tail.answered(&mark, t("2026-10-30T12:00:14Z")));
    }

    #[test]
    fn a_replaced_transcript_is_read_again() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(
            &path,
            &user("/w/app", "2026-10-30T12:00:00Z", "a long first prompt"),
        );
        append(&path, &reply("/w/app", "2026-10-30T12:00:01Z", "ok"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let mark = tail.mark(t("2026-10-30T12:00:02Z"));
        fs::remove_file(&path).unwrap();
        append(&path, &user("/w/app", "2026-10-30T12:05:00Z", "short"));
        assert!(tail.poll());
        let s = tail.status(t("2026-10-30T12:05:01Z"));
        assert_eq!(
            (s.activity, s.line.as_deref()),
            (Activity::Thinking, Some("› short"))
        );
        // Busy, so not an answer yet, but it counts as moved.
        append(&path, &reply("/w/app", "2026-10-30T12:05:02Z", "ok"));
        tail.poll();
        assert!(tail.answered(&mark, t("2026-10-30T12:05:03Z")));
    }

    #[test]
    fn a_new_idle_debounce_reads_it_again() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "go"));
        append(&path, &reply("/w/app", "2026-10-30T12:00:01Z", "ok"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let at = t("2026-10-30T12:00:31Z");
        assert!(!tail.status(at).quiet);
        tail.set_idle_debounce(Duration::from_secs(10));
        // Read again with the new window on the next poll.
        assert!(tail.poll());
        let s = tail.status(at);
        assert!(s.quiet);
        assert_eq!(s.activity, Activity::Done);
    }

    #[test]
    fn subagents_keep_it_at_work() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "go"));
        append(
            &path,
            &reply("/w/app", "2026-10-30T12:00:01Z", "started a helper"),
        );
        let helpers = w.project.join(ID).join("subagents");
        fs::create_dir_all(&helpers).unwrap();
        let helper = helpers.join("agent-a1.jsonl");
        let call = serde_json::json!({"type": "assistant", "isSidechain": true, "sessionId": ID,
            "cwd": "/w/app", "timestamp": "2026-10-30T12:00:02Z", "message": {"id": "h1",
            "role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use",
            "id": "toolu_h", "name": "Bash", "input": {"command": "sleep 100"}}]}});
        append(&helper, &format!("{call}\n"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let s = tail.status(t("2026-10-30T12:00:05Z"));
        assert_eq!(
            (s.activity, s.state()),
            (Activity::BackgroundWork, AgentState::Busy)
        );
        // Read on every poll, but not watched: a descriptor each would add
        // up on macOS.
        assert!(!tail.watch_paths().contains(&helper));
        assert!(tail.watch_paths().contains(&path));
        // Its `.meta.json` says it finished.
        fs::write(helper.with_extension("meta.json"), r#"{"finished":true}"#).unwrap();
        assert!(tail.poll());
        assert_eq!(
            tail.status(t("2026-10-30T12:00:06Z")).activity,
            Activity::Done
        );
    }

    #[test]
    fn background_work_answers_unless_waited_for() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        let mark = tail.mark(t("2026-10-30T12:00:00Z"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "go"));
        append(
            &path,
            &reply("/w/app", "2026-10-30T12:00:01Z", "started a helper"),
        );
        let helpers = w.project.join(ID).join("subagents");
        fs::create_dir_all(&helpers).unwrap();
        let helper = helpers.join("agent-a1.jsonl");
        let call = serde_json::json!({"type": "assistant", "isSidechain": true, "sessionId": ID,
            "cwd": "/w/app", "timestamp": "2026-10-30T12:00:02Z", "message": {"id": "h1",
            "role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use",
            "id": "toolu_h", "name": "Bash", "input": {"command": "sleep 100"}}]}});
        append(&helper, &format!("{call}\n"));
        tail.poll();
        let now = t("2026-10-30T12:00:05Z");
        assert_eq!(tail.status(now).activity, Activity::BackgroundWork);
        assert!(tail.answered_after(&mark, now, false));
        assert!(!tail.answered_after(&mark, now, true));
        assert!(!tail.answered(&mark, now));
        fs::write(helper.with_extension("meta.json"), r#"{"finished":true}"#).unwrap();
        tail.poll();
        let now = t("2026-10-30T12:00:06Z");
        assert!(tail.answered_after(&mark, now, true));
        assert!(tail.answered(&mark, now));
    }

    fn bash(at: &str, id: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "assistant", "sessionId": ID, "cwd": "/w/app", "timestamp": at,
                "message": {"id": format!("m-{id}"), "role": "assistant", "stop_reason": "tool_use",
                    "content": [{"type": "tool_use", "id": id, "name": "Bash",
                        "input": {"command": "cargo build"}}]}})
        )
    }

    fn result(at: &str, id: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "sessionId": ID, "cwd": "/w/app", "timestamp": at,
                "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id,
                    "content": "ok"}]}})
        )
    }

    #[test]
    fn a_long_silent_tool_run_is_no_answer_until_it_is_quiet_for_long() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "first"));
        append(&path, &reply("/w/app", "2026-10-30T12:00:01Z", "ok"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let mark = tail.mark(t("2026-10-30T12:00:02Z"));
        append(&path, &user("/w/app", "2026-10-30T12:00:03Z", "build it"));
        append(&path, &bash("2026-10-30T12:00:04Z", "toolu_b"));
        tail.poll();
        // 30 s without a result: maybe a permission prompt, maybe a long
        // build. Not an answer yet; after five quiet minutes, it is.
        let s = tail.status(t("2026-10-30T12:00:34Z"));
        assert_eq!(
            (s.activity, s.certainty),
            (Activity::AwaitingApproval, Certainty::Inferred)
        );
        assert!(!tail.answered(&mark, t("2026-10-30T12:00:34Z")));
        assert!(!tail.answered(&mark, t("2026-10-30T12:04:00Z")));
        assert!(tail.answered(&mark, t("2026-10-30T12:05:05Z")));
        // A wait, which can't outlast five minutes, takes the prompt once
        // agent-tail infers it, and not before.
        assert!(!tail.answered_after(&mark, t("2026-10-30T12:00:10Z"), false));
        assert!(tail.answered_after(&mark, t("2026-10-30T12:00:34Z"), false));
        assert!(tail.answered_after(&mark, t("2026-10-30T12:00:34Z"), true));
    }

    #[test]
    fn a_short_debounce_still_sees_a_permission_prompt() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "build it"));
        append(&path, &bash("2026-10-30T12:00:01Z", "toolu_b"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::ZERO);
        tail.poll();
        let s = tail.status(t("2026-10-30T12:00:10Z"));
        assert_eq!((s.activity, s.quiet), (Activity::RunningTool, true));
        let s = tail.status(t("2026-10-30T12:00:40Z"));
        assert_eq!(
            (s.activity, s.certainty, s.quiet),
            (Activity::AwaitingApproval, Certainty::Inferred, true)
        );
    }

    #[test]
    fn a_send_while_at_work_waits_for_its_own_turn() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "build it"));
        append(&path, &bash("2026-10-30T12:00:01Z", "toolu_b"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let mark = tail.mark(t("2026-10-30T12:00:02Z"));
        // The turn it was in ends: no answer to what was sent during it.
        append(&path, &result("2026-10-30T12:00:05Z", "toolu_b"));
        append(&path, &reply("/w/app", "2026-10-30T12:00:06Z", "built"));
        tail.poll();
        assert_eq!(
            tail.status(t("2026-10-30T12:00:07Z")).activity,
            Activity::Done
        );
        assert!(!tail.answered(&mark, t("2026-10-30T12:00:07Z")));
        // Then Claude reads the send, as a prompt of its own, and answers.
        append(
            &path,
            &user("/w/app", "2026-10-30T12:00:08Z", "and test it"),
        );
        append(&path, &reply("/w/app", "2026-10-30T12:00:09Z", "tested"));
        tail.poll();
        assert!(tail.answered(&mark, t("2026-10-30T12:00:10Z")));
    }

    #[test]
    fn a_clear_alone_keeps_the_session_that_says_something() {
        let w = world();
        let old = w.project.join(format!("{ID}.jsonl"));
        append(&old, &user("/w/app", "2026-10-30T12:00:00Z", "first"));
        append(&old, &reply("/w/app", "2026-10-30T12:00:01Z", "ok"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        // `/clear` writes a new session with only its command, which moves
        // nothing: the agent is still done, not starting.
        std::thread::sleep(Duration::from_millis(20));
        let new_id = "c1ea4ed0-0000-4000-8000-000000000000";
        let new = w.project.join(format!("{new_id}.jsonl"));
        let clear = serde_json::json!({"type": "user", "sessionId": new_id, "cwd": "/w/app",
            "timestamp": "2026-10-30T12:01:00Z", "message": {"role": "user",
            "content": "<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>"}});
        append(&new, &format!("{clear}\n"));
        let mark = tail.mark(t("2026-10-30T12:01:00Z"));
        tail.poll();
        assert_eq!(tail.session_id(), ID);
        let s = tail.status(t("2026-10-30T12:01:01Z"));
        assert_eq!((s.activity, s.state()), (Activity::Done, AgentState::Idle));
        assert!(!tail.answered(&mark, t("2026-10-30T12:01:01Z")));
        // The old session written to again later, by a late title, isn't
        // gone back to once the new one says something.
        append(&new, &user("/w/app", "2026-10-30T12:02:00Z", "second"));
        tail.poll();
        assert_eq!(tail.session_id(), new_id);
        std::thread::sleep(Duration::from_millis(20));
        append(&old, &titled("2026-10-30T12:03:00Z", "First"));
        assert!(!tail.poll());
        assert_eq!(tail.session_id(), new_id);
        // Nor after a restart, when the record says the new session.
        let mut again = Tail::new(
            w.project.clone(),
            &w.worktree,
            new_id,
            Duration::from_secs(60),
        );
        again.poll();
        assert_eq!(again.session_id(), new_id);
    }

    #[test]
    fn a_transcript_replaced_by_one_as_long_is_read_again() {
        let w = world();
        let path = w.project.join(format!("{ID}.jsonl"));
        append(&path, &user("/w/app", "2026-10-30T12:00:00Z", "aaaa"));
        let mut tail = Tail::new(w.project.clone(), &w.worktree, ID, Duration::from_secs(60));
        tail.poll();
        let other = w.project.join("other.tmp");
        append(&other, &user("/w/app", "2026-10-30T12:00:05Z", "bbbbbbbb"));
        fs::rename(&other, &path).unwrap();
        assert!(tail.poll());
        assert_eq!(
            tail.status(t("2026-10-30T12:00:06Z")).line.as_deref(),
            Some("› bbbbbbbb")
        );
    }

    #[test]
    fn states_fold_activities() {
        use Activity::*;
        for (a, s) in [
            (AwaitingAnswer, AgentState::Question),
            (AwaitingApproval, AgentState::Question),
            (RunningTool, AgentState::Busy),
            (Thinking, AgentState::Busy),
            (BackgroundWork, AgentState::Busy),
            (Done, AgentState::Idle),
            (Interrupted, AgentState::Idle),
            (Errored, AgentState::Idle),
            (Unknown, AgentState::Busy),
        ] {
            assert_eq!(state_of(a), s, "{a}");
        }
        assert_eq!(Activity::ALL.len(), 9, "one case per activity");
    }

    #[test]
    fn a_usage_limit_says_until_when() {
        let mut s = Status::unknown();
        assert_eq!(s.limited_until(), None);
        s.stop_reason = Some(StopReason::UsageLimit);
        assert_eq!(
            s.limited_until().as_deref(),
            Some("limited until its usage limit resets")
        );
        s.resets_at = Some(t("2026-10-30T15:00:00.500Z"));
        assert_eq!(
            s.limited_until().as_deref(),
            Some("limited until 2026-10-30T15:00:00Z")
        );
    }
}
