//! Drives tasks: owns the state directory, the per-task process lock and the
//! shell side of every kernel intent.
use crate::executor::LocalTools;
use crate::git::{self, Origin, Patch};
use crate::process::ProcessProvider;
use crate::sandbox::Sandbox;
use crate::store::{
    Action, Attached, Note, Source, Step, Store, StoreError, TaskRow, Worktree, WorktreeState,
};
use crate::submission::{Criterion, Pricing, ProviderSpec, Submission};
use crate::{checkpoint, fsops, sha256_hex};
use koppa_domain::{Command, Decision, Finding, Intent, Phase, Rejection, Task};
use koppa_harness::{
    Context, Exchange, Execution, Flow, Grant, Host, Limits, Provider, Refusal, Repository, Scope,
    ScriptProvider, Skill, SkillProvider, StepReport, ToolExecutor, ToolRequest, Usage,
};
use serde_json::{json, Value};
use std::fs::{DirBuilder, File, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SCHEDULE: &str = "schedule:";
const RANDOM: &str = "random:";
/// Larger patches must be read in the worktree itself.
const MAX_DIFF_BYTES: usize = 64 << 20;

#[derive(Debug)]
pub enum EngineError {
    Invalid(String),
    /// Another live process is working on this task.
    Busy,
    Store(StoreError),
    Io(std::io::Error),
    Git(String),
    /// Refused to delete work the owner has not looked at.
    Unsaved(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Invalid(why) => write!(f, "invalid submission: {why}"),
            EngineError::Busy => write!(f, "another process is working on this task"),
            EngineError::Store(e) => e.fmt(f),
            EngineError::Io(e) => e.fmt(f),
            EngineError::Git(why) => f.write_str(why),
            EngineError::Unsaved(why) => write!(f, "not removed: {why}"),
        }
    }
}
impl std::error::Error for EngineError {}
impl From<StoreError> for EngineError {
    fn from(e: StoreError) -> Self {
        EngineError::Store(e)
    }
}
impl From<std::io::Error> for EngineError {
    fn from(e: std::io::Error) -> Self {
        EngineError::Io(e)
    }
}
type Result<T> = std::result::Result<T, EngineError>;

fn private(dir: &Path) -> std::io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// What the caller wants from a task that is not simply queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// Start or recover; leave paused and blocked tasks alone.
    Continue,
    /// Also resume a paused task, or a blocked one with no open effect.
    Resume,
    /// Settle a blocked effect as the owner says, then continue.
    Resolve { applied: bool },
}

pub struct Engine {
    root: PathBuf,
    sandbox: Sandbox,
    tools: Box<dyn ToolExecutor + Send + Sync>,
}

impl Engine {
    /// `helper` is the `koppa` binary, needed to confine commands.
    pub fn open(root: &Path, helper: PathBuf) -> Result<Engine> {
        let sandbox = Sandbox::detect(helper);
        let tools = LocalTools {
            sandbox: sandbox.clone(),
        };
        Engine::with_tools(root, sandbox, Box::new(tools))
    }

    /// Use another executor. Policy, journaling and the kernel stay the same.
    pub fn with_tools(
        root: &Path,
        sandbox: Sandbox,
        tools: Box<dyn ToolExecutor + Send + Sync>,
    ) -> Result<Engine> {
        private(root)?;
        let root = root.canonicalize()?;
        private(&root.join("workspaces"))?;
        private(&root.join("locks"))?;
        private(&root.join("skills"))?;
        Ok(Engine {
            root,
            sandbox,
            tools,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn store(&self) -> Result<Store> {
        Ok(Store::open(&self.root.join("state.sqlite"))?)
    }

    pub fn workspace(&self, id: &str) -> PathBuf {
        self.root.join("workspaces").join(id)
    }

    /// Create a task, or find the one this key already created.
    pub fn submit(&self, key: Option<&str>, submission: &Value) -> Result<(String, bool)> {
        let key = match key {
            Some(k) if k.is_empty() || k.len() > 200 => {
                return Err(EngineError::Invalid("key must have 1 to 200 bytes".into()))
            }
            Some(k) if k.starts_with(SCHEDULE) || k.starts_with(RANDOM) => {
                return Err(EngineError::Invalid("key uses a reserved prefix".into()))
            }
            Some(k) => k.to_string(),
            None => {
                let mut raw = [0u8; 16];
                File::open("/dev/urandom")?.read_exact(&mut raw)?;
                format!("{RANDOM}{}", sha256_hex(&raw))
            }
        };
        self.create(&key, submission)
    }

    /// Create the task for the period of `every` seconds that contains `now`.
    /// However often this is called, one period yields one task.
    pub fn submit_occurrence(
        &self,
        name: &str,
        every: u64,
        now: u64,
        submission: &Value,
    ) -> Result<(String, bool)> {
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if name.is_empty() || name.len() > 100 || !name.chars().all(plain) {
            return Err(EngineError::Invalid(
                "schedule names use letters, digits, - and _".into(),
            ));
        }
        let Some(period) = now.checked_div(every) else {
            return Err(EngineError::Invalid(
                "the interval must be at least one second".into(),
            ));
        };
        self.create(
            &format!("{SCHEDULE}{name}:{every}:{}", period * every),
            submission,
        )
    }

    fn create(&self, key: &str, submission: &Value) -> Result<(String, bool)> {
        let s = Submission::parse(submission).map_err(EngineError::Invalid)?;
        let criteria = s.acceptance.len() as u64;
        let mut store = self.store()?;
        // A repeated submission keeps the skills and commit it started with.
        if let Some(id) = store.find(key, submission, None, criteria)? {
            return Ok((id, false));
        }
        let skills = s
            .skills
            .iter()
            .map(|n| self.skill(n))
            .collect::<Result<_>>()?;
        let origin = s.repo.as_deref().map(Origin::find).transpose();
        let attached = Attached {
            skills,
            origin: origin.map_err(EngineError::Invalid)?,
        };
        Ok(store.submit(key, submission, None, criteria, &attached)?)
    }

    fn skill_path(&self, name: &str) -> PathBuf {
        self.root.join("skills").join(format!("{name}.md"))
    }

    /// Read an installed skill.
    pub fn skill(&self, name: &str) -> Result<Skill> {
        if !Skill::valid_name(name) {
            return Err(EngineError::Invalid(format!("bad skill name {name:?}")));
        }
        let text = std::fs::read_to_string(self.skill_path(name))
            .map_err(|e| EngineError::Invalid(format!("skill {name}: {e}")))?;
        Skill::parse(name, &text).map_err(EngineError::Invalid)
    }

    pub fn skills(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(self.root.join("skills"))? {
            let file = entry?.file_name();
            let name = file.to_str().and_then(|f| f.strip_suffix(".md"));
            names.extend(name.filter(|n| self.skill(n).is_ok()).map(String::from));
        }
        names.sort();
        Ok(names)
    }

    /// Install a skill. Existing tasks keep the text they were submitted with.
    pub fn add_skill(&self, name: &str, text: &str, replace: bool) -> Result<()> {
        let skill = Skill::parse(name, text).map_err(EngineError::Invalid)?;
        let path = self.skill_path(name);
        // Written beside the target, so that readers never see a partial file.
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut f = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(skill.text.as_bytes())?;
        f.sync_all()?;
        let placed = if replace {
            std::fs::rename(&tmp, &path)
        } else {
            // Unlike rename, a link never replaces an existing file.
            let linked = std::fs::hard_link(&tmp, &path);
            std::fs::remove_file(&tmp).and(linked)
        };
        placed.map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                EngineError::Invalid(format!("skill {name} exists; use --replace"))
            }
            _ => e.into(),
        })?;
        File::open(self.root.join("skills"))?.sync_all()?;
        Ok(())
    }

    /// Everything a task changed since its base commit, as a binary patch.
    pub fn diff(&self, id: &str, ignored: bool) -> Result<Patch> {
        let store = self.store()?;
        store.task(id)?;
        let repository = match store.worktree(id)?.map(|w| w.state) {
            None => return Err(EngineError::Git("the task has no Git worktree".into())),
            Some(WorktreeState::Planned) => {
                return Err(EngineError::Git("the worktree does not exist yet".into()))
            }
            Some(WorktreeState::Removed) => {
                return Err(EngineError::Git("the worktree was removed".into()))
            }
            Some(WorktreeState::Ready(c)) => c.repository,
        };
        let workspace = self.workspace(id);
        let patch = git::diff(
            &self.sandbox,
            &repository,
            &workspace,
            ignored,
            MAX_DIFF_BYTES,
        )
        .map_err(EngineError::Git)?;
        if patch.truncated {
            let why = format!("the diff is too large; look in {}", workspace.display());
            return Err(EngineError::Git(why));
        }
        Ok(patch)
    }

    /// Whether anything differs from the checkout a task started from, down to
    /// what Git ignores. What cannot be read counts as different.
    pub fn changed(&self, id: &str) -> Result<bool> {
        let checkout = match self.store()?.worktree(id)?.map(|w| w.state) {
            Some(WorktreeState::Ready(c)) => c,
            _ => return Ok(true),
        };
        let now = git::files_fingerprint(&self.workspace(id));
        Ok(now.map_or(true, |files| files != checkout.files))
    }

    /// Delete an ended task's workspace. Its records stay. Without `discard`
    /// this only deletes what is certain to be as Koppa made it, whatever state
    /// the worktree is in. What cannot be checked is not certain.
    pub fn cleanup(&self, id: &str, discard: bool) -> Result<()> {
        let store = self.store()?;
        store.task(id)?;
        let _lock = self.lock(id)?;
        if !store.task(id)?.state.phase.terminal() {
            return Err(EngineError::Unsaved("the task has not ended".into()));
        }
        let workspace = self.workspace(id);
        let left = fsops::siblings(&workspace, git::LEFT)?;
        let keep = |place: &Path, why: &str| {
            let why = format!("{}: {why}; use --discard to delete", place.display());
            Err(EngineError::Unsaved(why))
        };
        if let (false, Some(files)) = (discard, left.first()) {
            return keep(files, "found in place of the worktree");
        }
        let Some(Worktree { origin, state }) = store.worktree(id)? else {
            let empty = || std::fs::read_dir(&workspace).is_ok_and(|mut d| d.next().is_none());
            if !discard && !fsops::is_absent(&workspace) && !empty() {
                return keep(&workspace, "the task left files");
            }
            return Ok(fsops::remove_tree(&workspace)?);
        };
        let made = match &state {
            WorktreeState::Ready(c) => Some(c),
            _ => None,
        };
        // Records already lead here if a move was interrupted before the rename.
        let next = fsops::free_name(&workspace, git::LEFT);
        if !discard {
            match origin.doubt(&self.sandbox, &workspace, made) {
                Ok(None) => {}
                Ok(Some(why)) => return keep(&workspace, why),
                // It is done already, and this deletes nothing.
                Err(_) if state == WorktreeState::Removed && fsops::is_absent(&workspace) => {
                    return Ok(())
                }
                Err(why) => return keep(&workspace, &why),
            }
            match origin.doubt(&self.sandbox, &next, made) {
                Ok(None) => {}
                Ok(Some(why)) => return keep(&workspace, why),
                Err(why) => return keep(&workspace, &why),
            }
        }
        for path in left.iter().chain([&next, &workspace]) {
            origin.remove(path, made).map_err(EngineError::Git)?;
        }
        store.set_worktree(id, &WorktreeState::Removed)?;
        Ok(())
    }

    /// Held while working on a task; the OS releases it when the process dies.
    fn lock(&self, id: &str) -> Result<File> {
        let f = File::options()
            .create(true)
            .append(true)
            .open(self.root.join("locks").join(id))?;
        match f.try_lock() {
            Ok(()) => Ok(f),
            Err(TryLockError::WouldBlock) => Err(EngineError::Busy),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Work on a task until it ends, blocks or pauses.
    pub fn drive(&self, id: &str, entry: Entry) -> Result<TaskRow> {
        self.drive_from(id, entry, None)
    }

    /// `drive`, but only from the state the caller has seen, if given.
    fn drive_from(&self, id: &str, entry: Entry, seen: Option<Task>) -> Result<TaskRow> {
        let mut store = self.store()?;
        store.task(id)?; // Unknown ids must not create lock files.
        let _lock = self.lock(id)?;
        let row = store.task(id)?;
        if seen.is_some_and(|s| s != row.state) {
            return Ok(row);
        }
        let submission = Submission::parse(&row.submission).map_err(EngineError::Invalid)?;
        let workspace = self.workspace(id);
        let state = row.state;
        let worktree = store.worktree(id)?;
        if worktree.is_none() && state.attempt == 0 && !state.phase.terminal() {
            private(&workspace)?;
            // Without this, a power loss could drop a finished task's files.
            File::open(self.root.join("workspaces"))?.sync_all()?;
        }
        let command = match (state.phase, entry) {
            (Phase::Blocked, Entry::Resolve { applied }) => Command::Resolve {
                effect: state.effects,
                applied,
            },
            (_, Entry::Resolve { .. }) => {
                return Err(StoreError::Rejected(Rejection::WrongPhase).into())
            }
            (p, _) if p.terminal() => return Ok(row),
            (Phase::Queued, _) => Command::Start,
            (Phase::Paused | Phase::Blocked, Entry::Resume) => Command::Resume,
            (Phase::Paused | Phase::Blocked, _) => return Ok(row),
            _ => Command::Recover,
        };
        // Tell the provider why this observation is not a normal one.
        let resolved = match command {
            Command::Resolve { applied: true, .. } => {
                let mut o = store.open_action(id)?.observation.unwrap_or(json!({}));
                o["resolved"] = json!("applied");
                Some(o)
            }
            _ => None,
        };
        let note = resolved.as_ref().map_or(Note::None, Note::Observation);
        let skills = store.skills(id)?;
        let decision = store.apply(id, command, note)?;
        let mut worker = Worker {
            engine: self,
            store,
            id,
            attempt: decision.task().attempt,
            submission: &submission,
            limits: submission.limits.commands(),
            workspace,
            worktree,
            skills,
        };
        if worker.settle(decision)? == Flow::Continue {
            let mut provider = self.provider(&submission);
            koppa_harness::run(&mut *provider, &mut worker, submission.limits.max_steps)?;
        }
        Ok(worker.store.task(id)?)
    }

    fn provider(&self, s: &Submission) -> Box<dyn Provider> {
        match &s.provider {
            ProviderSpec::Script { steps } => Box::new(ScriptProvider {
                steps: steps.clone(),
            }),
            ProviderSpec::Skill {} => Box::new(SkillProvider),
            ProviderSpec::Process { argv } => Box::new(ProcessProvider {
                sandbox: self.sandbox.clone(),
                argv: argv.clone(),
                limits: s.limits.commands(),
            }),
        }
    }

    /// Stop a task and what it is running. An interrupted effect is settled
    /// first, which can leave the task blocked until the owner resolves it.
    /// The flag tells whether its worker is really gone.
    pub fn cancel(&self, id: &str) -> Result<(TaskRow, bool)> {
        let mut store = self.store()?;
        store.apply(id, Command::Cancel, Note::None)?;
        // The worker is now fenced, kills its provider or command and lets go.
        // Driving then settles the effect, or finds the task already ended.
        match self.drive_when_free(id, Entry::Continue, None) {
            Err(EngineError::Busy) => Ok((store.task(id)?, false)),
            other => Ok((other?, true)),
        }
    }

    /// Carry out an owner's request made when the task was in state `seen`. If
    /// it has moved on since, that request is outdated and changes nothing.
    pub fn drive_if_idle(&self, id: &str, entry: Entry, seen: Task) -> Result<TaskRow> {
        // Continuing never overrides the owner, so it is never outdated.
        let expected = (entry != Entry::Continue).then_some(seen);
        match self.drive_from(id, entry, expected) {
            // A worker that was only just told to stop still holds the lock.
            Err(EngineError::Busy)
                if matches!(seen.phase, Phase::Queued | Phase::Paused | Phase::Blocked) =>
            {
                self.drive_when_free(id, entry, expected)
            }
            other => other,
        }
    }

    /// `drive`, after giving a worker that was just stopped time to let go.
    fn drive_when_free(&self, id: &str, entry: Entry, seen: Option<Task>) -> Result<TaskRow> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.drive_from(id, entry, seen) {
                Err(EngineError::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                other => return other,
            }
        }
    }

    pub fn pause(&self, id: &str) -> Result<TaskRow> {
        let mut store = self.store()?;
        store.apply(id, Command::Pause, Note::None)?;
        Ok(store.task(id)?)
    }

    /// Queued and interrupted tasks, for a restarted server.
    pub fn unfinished(&self) -> Result<Vec<TaskRow>> {
        let live = |p| !matches!(p, Phase::Paused | Phase::Blocked) && !p.terminal();
        let rows = self.store()?.tasks()?;
        Ok(rows.into_iter().filter(|t| live(t.state.phase)).collect())
    }
}

/// One attempt at one task.
struct Worker<'a> {
    engine: &'a Engine,
    store: Store,
    id: &'a str,
    attempt: u64,
    submission: &'a Submission,
    limits: Limits,
    workspace: PathBuf,
    worktree: Option<Worktree>,
    skills: Vec<Skill>,
}

impl Worker<'_> {
    fn repository(&self) -> Option<&Repository> {
        match self.worktree.as_ref().map(|w| &w.state) {
            Some(WorktreeState::Ready(c)) => Some(&c.repository),
            _ => None,
        }
    }

    /// Create the worktree before the first step. No task has run in it while
    /// it is only planned, so an interrupted creation is repeated.
    fn provision(&mut self) -> std::result::Result<(), String> {
        let Some(w) = &mut self.worktree else {
            return Ok(());
        };
        if w.state == WorktreeState::Planned {
            let checkout = w.origin.provision(&self.engine.sandbox, &self.workspace);
            // Also if that failed: the old one may have been moved before.
            let left = fsops::siblings(&self.workspace, git::LEFT);
            for old in left.map_err(|e| e.to_string())? {
                let (id, old) = (self.id, old.display());
                crate::warning!("{id}: what was in its unfinished worktree is in {old}");
            }
            let checkout = checkout?;
            checkpoint("provisioned");
            let ready = WorktreeState::Ready(checkout);
            let saved = self.store.set_worktree(self.id, &ready);
            saved.map_err(|e| e.to_string())?;
            w.state = ready;
        }
        Ok(())
    }

    fn measure(&self, step: Step) -> Result<()> {
        let attempt = self.attempt;
        Ok(self.store.record_step(self.id, &Step { attempt, ..step })?)
    }

    fn block(&mut self, reason: &'static str) -> Result<Flow> {
        let attempt = self.attempt;
        self.propose_and_run(Command::Block { attempt }, Note::Reason(reason))
    }

    fn scope(&self) -> Scope<'_> {
        Scope {
            workspace: &self.workspace,
            repository: self.repository(),
            limits: &self.limits,
        }
    }

    /// Commit a decision, or learn that this attempt no longer owns the task.
    fn apply(&mut self, command: Command, note: Note<'_>) -> Result<Option<Decision>> {
        match self.store.apply(self.id, command, note) {
            Ok(d) => Ok(Some(d)),
            Err(StoreError::Rejected(Rejection::StaleAttempt | Rejection::Terminal)) => Ok(None),
            // Paused between two steps.
            Err(StoreError::Rejected(Rejection::WrongPhase)) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Carry out intents until the kernel asks for nothing more.
    fn settle(&mut self, mut decision: Decision) -> Result<Flow> {
        loop {
            let next = match decision.intent() {
                None => {
                    let running = decision.task().phase == Phase::Running;
                    return Ok(if running { Flow::Continue } else { Flow::Stop });
                }
                Some(Intent::Execute { effect }) => self.execute(&decision, effect)?,
                Some(Intent::Reconcile { effect }) => self.reconcile(effect)?,
                Some(Intent::CheckAcceptance) => self.check()?,
            };
            match next {
                Some(d) => decision = d,
                None => return Ok(Flow::Stop),
            }
        }
    }

    fn recorded(&self) -> Result<(ToolRequest, Action)> {
        let action = self.store.open_action(self.id)?;
        let request = ToolRequest::parse(&action.call)
            .map_err(|e| StoreError::Corrupt(format!("journaled call: {e}")))?;
        Ok((request, action))
    }

    fn execute(&mut self, decision: &Decision, effect: u64) -> Result<Option<Decision>> {
        let (request, _) = self.recorded()?;
        let grant = Grant::from_decision(decision)
            .ok_or_else(|| StoreError::Corrupt("execution without a grant".into()))?;
        checkpoint("before_effect");
        let start = Instant::now();
        let execution = self
            .engine
            .tools
            .execute(grant, &request, self.scope(), &|| self.cancelled());
        let elapsed = start.elapsed();
        checkpoint("after_effect");
        let (known, observation) = match &execution {
            Execution::Known(v) => (true, v),
            Execution::Unknown(v) => (false, v),
        };
        let observe = Command::Observe {
            attempt: self.attempt,
            effect,
            known,
        };
        let note = if known {
            Note::Observation(observation)
        } else {
            Note::Unknown {
                observation,
                reason: "effect_unknown",
            }
        };
        let failure = match &execution {
            Execution::Unknown(_) => Some("effect_unknown"),
            Execution::Known(v) if v["ok"] == false => Some("tool_failed"),
            Execution::Known(_) => None,
        };
        let next = self.apply(observe, note)?;
        self.measure(Step {
            kind: "tool",
            effect: Some(effect),
            elapsed,
            failure,
            ..Step::default()
        })?;
        Ok(next)
    }

    fn reconcile(&mut self, effect: u64) -> Result<Option<Decision>> {
        let (request, action) = self.recorded()?;
        let finding =
            self.engine
                .tools
                .reconcile(&request, action.preimage.as_deref(), self.scope());
        let command = Command::Reconcile {
            attempt: self.attempt,
            effect,
            finding,
        };
        let applied = json!({"ok": true, "reconciled": true});
        let note = match finding {
            Finding::Applied => Note::Observation(&applied),
            Finding::NotApplied => Note::None,
            Finding::Unknown => Note::Reason("effect_unknown"),
        };
        self.apply(command, note)
    }

    fn check(&mut self) -> Result<Option<Decision>> {
        checkpoint("verifying");
        if !self.workspace.is_dir() {
            // Absent evidence is not failed evidence: the owner may restore it.
            let attempt = self.attempt;
            return self.apply(
                Command::Block { attempt },
                Note::Reason("workspace_missing"),
            );
        }
        let start = Instant::now();
        let criteria = &self.submission.acceptance;
        let holds = |c: &&String| Criterion::parse(c).is_ok_and(|c| c.holds(&self.workspace));
        let passed = criteria.iter().filter(holds).count() as u64;
        let attempt = self.attempt;
        let met = passed == criteria.len() as u64;
        self.measure(Step {
            kind: "verify",
            elapsed: start.elapsed(),
            failure: (!met).then_some("acceptance_unmet"),
            ..Step::default()
        })?;
        if met {
            self.apply(Command::Accept { attempt, passed }, Note::None)
        } else {
            self.apply(Command::Fail { attempt }, Note::Reason("acceptance_unmet"))
        }
    }

    fn propose_and_run(&mut self, command: Command, note: Note<'_>) -> Result<Flow> {
        match self.apply(command, note)? {
            Some(d) => self.settle(d),
            None => Ok(Flow::Stop),
        }
    }

    fn deny(&mut self, call: &Value, why: String) -> Result<Flow> {
        let observation = json!({"ok": false, "denied": why});
        let deny = Command::Deny {
            attempt: self.attempt,
        };
        self.propose_and_run(
            deny,
            Note::Denied {
                call,
                observation: &observation,
            },
        )
    }
}

impl Host for Worker<'_> {
    type Error = EngineError;

    fn active(&mut self) -> Result<Flow> {
        let t = self.store.task(self.id)?.state;
        if t.attempt != self.attempt || t.phase != Phase::Running {
            return Ok(Flow::Stop);
        }
        if let Err(why) = self.provision() {
            crate::warning!("{}: {why}", self.id);
            return self.block("worktree_unavailable");
        }
        if !self.workspace.is_dir() {
            return self.block("workspace_missing");
        }
        Ok(Flow::Continue)
    }

    fn cancelled(&self) -> bool {
        // Losing the database is no reason to kill what is running.
        let state = self.store.task(self.id).map(|t| t.state);
        state.is_ok_and(|t| t.attempt != self.attempt || t.phase != Phase::Running)
    }

    fn context(&mut self) -> Result<Context> {
        let history = self.store.actions(self.id)?.into_iter().map(|a| Exchange {
            call: a.call,
            observation: a.observation.unwrap_or(Value::Null),
        });
        Ok(Context {
            objective: self.submission.objective.clone(),
            acceptance: self.submission.acceptance.clone(),
            skills: self.skills.clone(),
            history: history.collect(),
        })
    }

    fn observe(&mut self, step: StepReport<'_>) -> Result<()> {
        if let Err(e) = step.reply {
            crate::warning!("{}: {e}", self.id);
        }
        let (usage, token_source, cost_source) = consumption(&step, self.submission.pricing);
        self.measure(Step {
            kind: "provider",
            elapsed: step.elapsed,
            failure: step.reply.err().map(|e| e.category()),
            usage,
            token_source,
            cost_source,
            ..Step::default()
        })?;
        checkpoint("proposed");
        Ok(())
    }

    fn call(&mut self, call: &Value) -> Result<Flow> {
        let request = match ToolRequest::parse(call) {
            Ok(r) => r,
            Err(why) => return self.deny(call, why),
        };
        let tools = &self.engine.tools;
        let preimage = tools
            .ready(&request, self.scope())
            .and_then(|()| tools.preimage(&request, self.scope()));
        let preimage = match preimage {
            Ok(p) => p,
            Err(Refusal::Denied(why)) => return self.deny(call, why),
            Err(Refusal::Unavailable(why)) => {
                crate::warning!("{}: {why}", self.id);
                return self.block("sandbox_unavailable");
            }
        };
        let propose = Command::Propose {
            attempt: self.attempt,
            class: request.class(),
        };
        self.propose_and_run(
            propose,
            Note::Intent {
                call,
                preimage: preimage.as_deref(),
            },
        )
    }

    fn finish(&mut self) -> Result<Flow> {
        let verify = Command::Verify {
            attempt: self.attempt,
        };
        self.propose_and_run(verify, Note::None)
    }

    fn give_up(&mut self, reason: &'static str) -> Result<Flow> {
        let attempt = self.attempt;
        // An unreachable provider says nothing about the task: let it be resumed.
        let command = if reason == "provider_unavailable" {
            Command::Block { attempt }
        } else {
            Command::Fail { attempt }
        };
        self.propose_and_run(command, Note::Reason(reason))
    }
}

/// Reported numbers if the provider sent any, otherwise a labelled estimate.
fn consumption(step: &StepReport<'_>, pricing: Option<Pricing>) -> (Usage, Source, Source) {
    // Roughly four bytes per token for English text.
    let estimate = |bytes: usize| Some(bytes.div_ceil(4) as u64);
    let Ok(reply) = step.reply else {
        return (Usage::default(), Source::Unavailable, Source::Unavailable);
    };
    let mut usage = reply.usage;
    let mut tokens = Source::Reported;
    if usage.input_tokens.is_none() && usage.output_tokens.is_none() {
        usage.input_tokens = estimate(step.context.wire().to_string().len());
        usage.output_tokens = estimate(reply.bytes);
        tokens = Source::Estimated;
    }
    let cost = match (usage, pricing) {
        (u, _) if u.cost_microusd.is_some() => Source::Reported,
        (
            Usage {
                input_tokens: Some(i),
                output_tokens: Some(o),
                ..
            },
            Some(p),
        ) => {
            let total = u128::from(i) * u128::from(p.input) + u128::from(o) * u128::from(p.output);
            // Rounded up, so that a small cost never reads as free.
            match i64::try_from(total.div_ceil(1_000_000)) {
                Ok(cost) => {
                    usage.cost_microusd = Some(cost as u64);
                    Source::Estimated
                }
                Err(_) => Source::Unavailable,
            }
        }
        _ => Source::Unavailable,
    };
    (usage, tokens, cost)
}
