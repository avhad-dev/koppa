//! Drives tasks: owns the state directory, the per-task process lock and the
//! shell side of every kernel intent.
use crate::executor::LocalTools;
use crate::process::ProcessProvider;
use crate::sandbox::Sandbox;
use crate::store::{Action, Note, Store, StoreError, TaskRow};
use crate::submission::{Criterion, ProviderSpec, Submission};
use crate::{checkpoint, sha256_hex};
use koppa_domain::{Command, Decision, Finding, Intent, Phase, Rejection, Task};
use koppa_harness::{
    Context, Exchange, Execution, Flow, Grant, Host, Limits, Provider, Refusal, Scope,
    ScriptProvider, StepReport, ToolExecutor, ToolRequest,
};
use serde_json::{json, Value};
use std::fs::{DirBuilder, File, TryLockError};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SCHEDULE: &str = "schedule:";
const RANDOM: &str = "random:";

#[derive(Debug)]
pub enum EngineError {
    Invalid(String),
    /// Another live process is working on this task.
    Busy,
    Store(StoreError),
    Io(std::io::Error),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Invalid(why) => write!(f, "invalid submission: {why}"),
            EngineError::Busy => write!(f, "another process is working on this task"),
            EngineError::Store(e) => e.fmt(f),
            EngineError::Io(e) => e.fmt(f),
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
        Ok(self
            .store()?
            .submit(key, submission, None, s.acceptance.len() as u64)?)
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
        if state.attempt == 0 && !state.phase.terminal() {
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
        let decision = store.apply(id, command, note)?;
        let mut worker = Worker {
            engine: self,
            store,
            id,
            attempt: decision.task().attempt,
            submission: &submission,
            limits: submission.limits.commands(),
            workspace,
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
}

impl Worker<'_> {
    fn scope(&self) -> Scope<'_> {
        Scope {
            workspace: &self.workspace,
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
        let execution = self
            .engine
            .tools
            .execute(grant, &request, self.scope(), &|| self.cancelled());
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
        self.apply(observe, note)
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
        let criteria = &self.submission.acceptance;
        let holds = |c: &&String| Criterion::parse(c).is_ok_and(|c| c.holds(&self.workspace));
        let passed = criteria.iter().filter(holds).count() as u64;
        let attempt = self.attempt;
        if passed == criteria.len() as u64 {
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
        if !self.workspace.is_dir() {
            let block = Command::Block {
                attempt: self.attempt,
            };
            return self.propose_and_run(block, Note::Reason("workspace_missing"));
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
            history: history.collect(),
        })
    }

    fn observe(&mut self, step: StepReport<'_>) -> Result<()> {
        if let Err(e) = step.reply {
            eprintln!("koppa: {}: {e}", self.id);
        }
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
            .ready(&request)
            .and_then(|()| tools.preimage(&request, self.scope()));
        let preimage = match preimage {
            Ok(p) => p,
            Err(Refusal::Denied(why)) => return self.deny(call, why),
            Err(Refusal::Unavailable(why)) => {
                eprintln!("koppa: {}: {why}", self.id);
                let block = Command::Block {
                    attempt: self.attempt,
                };
                return self.propose_and_run(block, Note::Reason("sandbox_unavailable"));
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
