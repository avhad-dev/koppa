//! Pure decision kernel: `(state, command) -> (state, intents) | rejection`.
//!
//! No I/O, clock or randomness. `formal/lean/TaskKernel.lean` mirrors this file
//! and `scripts/conformance` compares the two exhaustively on a bounded domain.
#![forbid(unsafe_code)]

/// Lifecycle phase of a task.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    Queued,
    Running,
    Blocked,
    Paused,
    Recovering,
    Verifying,
    Succeeded,
    Failed,
    Cancelled,
}

impl Phase {
    pub const ALL: [Phase; 9] = [
        Phase::Queued,
        Phase::Running,
        Phase::Blocked,
        Phase::Paused,
        Phase::Recovering,
        Phase::Verifying,
        Phase::Succeeded,
        Phase::Failed,
        Phase::Cancelled,
    ];
    pub fn terminal(self) -> bool {
        matches!(self, Phase::Succeeded | Phase::Failed | Phase::Cancelled)
    }
    pub fn name(self) -> &'static str {
        match self {
            Phase::Queued => "queued",
            Phase::Running => "running",
            Phase::Blocked => "blocked",
            Phase::Paused => "paused",
            Phase::Recovering => "recovering",
            Phase::Verifying => "verifying",
            Phase::Succeeded => "succeeded",
            Phase::Failed => "failed",
            Phase::Cancelled => "cancelled",
        }
    }
    pub fn parse(s: &str) -> Option<Phase> {
        Phase::ALL.into_iter().find(|p| p.name() == s)
    }
}

/// What recovery may do with an effect whose observation was lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    Pure,
    Read,
    Idempotent,
    Reconcilable,
    Uncertain,
}

impl Class {
    pub const ALL: [Class; 5] = [
        Class::Pure,
        Class::Read,
        Class::Idempotent,
        Class::Reconcilable,
        Class::Uncertain,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Class::Pure => "pure",
            Class::Read => "read",
            Class::Idempotent => "idempotent",
            Class::Reconcilable => "reconcilable",
            Class::Uncertain => "uncertain",
        }
    }
    pub fn parse(s: &str) -> Option<Class> {
        Class::ALL.into_iter().find(|c| c.name() == s)
    }
}

/// Kernel state. `effects` counts effects ever authorized; while `open` is
/// `Some`, the open effect's id is `effects`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Task {
    pub phase: Phase,
    pub attempt: u64,
    pub effects: u64,
    pub open: Option<Class>,
    pub cancelling: bool,
    /// Number of acceptance criteria that must pass.
    pub criteria: u64,
}

impl Task {
    pub fn new(criteria: u64) -> Task {
        Task {
            phase: Phase::Queued,
            attempt: 0,
            effects: 0,
            open: None,
            cancelling: false,
            criteria,
        }
    }
}

/// Result of comparing an effect's intended outcome with the actual world.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Finding {
    Applied,
    NotApplied,
    Unknown,
}

/// Commands carrying `attempt` come from a worker and are fenced against it;
/// the others come from the owner or from startup recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    Start,
    Pause,
    Resume,
    Recover,
    Cancel,
    Propose {
        attempt: u64,
        class: Class,
    },
    /// Policy refused a proposal. Changes nothing but is fenced and recorded.
    Deny {
        attempt: u64,
    },
    Observe {
        attempt: u64,
        effect: u64,
        known: bool,
    },
    Reconcile {
        attempt: u64,
        effect: u64,
        finding: Finding,
    },
    /// Owner states what really happened to a blocked effect.
    Resolve {
        effect: u64,
        applied: bool,
    },
    Verify {
        attempt: u64,
    },
    Accept {
        attempt: u64,
        passed: u64,
    },
    Fail {
        attempt: u64,
    },
    Block {
        attempt: u64,
    },
}

impl Command {
    pub fn name(self) -> &'static str {
        match self {
            Command::Start => "start",
            Command::Pause => "pause",
            Command::Resume => "resume",
            Command::Recover => "recover",
            Command::Cancel => "cancel",
            Command::Propose { .. } => "propose",
            Command::Deny { .. } => "deny",
            Command::Observe { .. } => "observe",
            Command::Reconcile { .. } => "reconcile",
            Command::Resolve { .. } => "resolve",
            Command::Verify { .. } => "verify",
            Command::Accept { .. } => "accept",
            Command::Fail { .. } => "fail",
            Command::Block { .. } => "block",
        }
    }
    fn attempt(self) -> Option<u64> {
        match self {
            Command::Propose { attempt, .. }
            | Command::Deny { attempt }
            | Command::Observe { attempt, .. }
            | Command::Reconcile { attempt, .. }
            | Command::Verify { attempt }
            | Command::Accept { attempt, .. }
            | Command::Fail { attempt }
            | Command::Block { attempt } => Some(attempt),
            _ => None,
        }
    }
}

/// Work the shell is authorized to perform after committing the new state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Intent {
    Execute { effect: u64 },
    Reconcile { effect: u64 },
    CheckAcceptance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rejection {
    Terminal,
    StaleAttempt,
    WrongPhase,
    EffectOpen,
    WrongEffect,
    AcceptanceUnmet,
}

impl Rejection {
    pub fn name(self) -> &'static str {
        match self {
            Rejection::Terminal => "terminal",
            Rejection::StaleAttempt => "stale_attempt",
            Rejection::WrongPhase => "wrong_phase",
            Rejection::EffectOpen => "effect_open",
            Rejection::WrongEffect => "wrong_effect",
            Rejection::AcceptanceUnmet => "acceptance_unmet",
        }
    }
}

/// Fields are private so that only [`decide`] can produce an authorization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    task: Task,
    intent: Option<Intent>,
}

impl Decision {
    pub fn task(&self) -> Task {
        self.task
    }
    pub fn intent(&self) -> Option<Intent> {
        self.intent
    }
}

/// Close or re-authorize the open effect once its real outcome is known.
fn settle(t: Task, finding: Finding) -> (Task, Option<Intent>) {
    let closed = Task { open: None, ..t };
    match finding {
        Finding::Unknown => (
            Task {
                phase: Phase::Blocked,
                ..t
            },
            None,
        ),
        _ if t.cancelling => (
            Task {
                phase: Phase::Cancelled,
                ..closed
            },
            None,
        ),
        Finding::Applied => (
            Task {
                phase: Phase::Running,
                ..closed
            },
            None,
        ),
        Finding::NotApplied => (
            Task {
                phase: Phase::Running,
                ..t
            },
            Some(Intent::Execute { effect: t.effects }),
        ),
    }
}

/// The only authority for state changes and effects.
pub fn decide(t: Task, command: Command) -> Result<Decision, Rejection> {
    use Phase::*;
    if t.phase.terminal() {
        return Err(Rejection::Terminal);
    }
    if command.attempt().is_some_and(|a| a != t.attempt) {
        return Err(Rejection::StaleAttempt);
    }
    let within = |phases: &[Phase]| {
        if phases.contains(&t.phase) {
            Ok(())
        } else {
            Err(Rejection::WrongPhase)
        }
    };
    let closed = || {
        if t.open.is_none() {
            Ok(())
        } else {
            Err(Rejection::EffectOpen)
        }
    };
    let current = |effect: u64| {
        if t.open.is_some() && effect == t.effects {
            Ok(())
        } else {
            Err(Rejection::WrongEffect)
        }
    };
    let to = |phase: Phase| (Task { phase, ..t }, None);
    let next = Task {
        attempt: t.attempt + 1,
        ..t
    };

    let (task, intent) = match command {
        Command::Start => {
            within(&[Queued])?;
            closed()?;
            (
                Task {
                    phase: Running,
                    ..next
                },
                None,
            )
        }
        Command::Pause => {
            within(&[Queued, Running])?;
            closed()?;
            to(Paused)
        }
        Command::Resume => {
            within(&[Paused, Blocked])?;
            closed()?;
            (
                Task {
                    phase: Running,
                    ..next
                },
                None,
            )
        }
        Command::Recover => {
            within(&[Running, Verifying, Recovering])?;
            match t.open {
                None if t.phase == Verifying => (next, Some(Intent::CheckAcceptance)),
                None => (
                    Task {
                        phase: Running,
                        ..next
                    },
                    None,
                ),
                Some(Class::Pure | Class::Read | Class::Idempotent) => {
                    settle(next, Finding::NotApplied)
                }
                Some(Class::Reconcilable) => (
                    Task {
                        phase: Recovering,
                        ..next
                    },
                    Some(Intent::Reconcile { effect: t.effects }),
                ),
                Some(Class::Uncertain) => settle(next, Finding::Unknown),
            }
        }
        Command::Cancel => match t.open {
            None => (
                Task {
                    phase: Cancelled,
                    cancelling: true,
                    ..t
                },
                None,
            ),
            Some(_) if t.phase == Blocked => (
                Task {
                    cancelling: true,
                    ..t
                },
                None,
            ),
            // Fence the worker; recovery then settles the open effect.
            Some(_) => (
                Task {
                    phase: Recovering,
                    cancelling: true,
                    ..next
                },
                None,
            ),
        },
        Command::Propose { class, .. } => {
            within(&[Running])?;
            closed()?;
            let effect = t.effects + 1;
            (
                Task {
                    effects: effect,
                    open: Some(class),
                    ..t
                },
                Some(Intent::Execute { effect }),
            )
        }
        Command::Deny { .. } => {
            within(&[Running])?;
            closed()?;
            (t, None)
        }
        Command::Observe { effect, known, .. } => {
            within(&[Running])?;
            current(effect)?;
            if known {
                (Task { open: None, ..t }, None)
            } else {
                to(Blocked)
            }
        }
        Command::Reconcile {
            effect, finding, ..
        } => {
            within(&[Recovering])?;
            current(effect)?;
            settle(t, finding)
        }
        Command::Resolve { effect, applied } => {
            within(&[Blocked])?;
            current(effect)?;
            settle(
                next,
                if applied {
                    Finding::Applied
                } else {
                    Finding::NotApplied
                },
            )
        }
        Command::Verify { .. } => {
            within(&[Running])?;
            closed()?;
            (
                Task {
                    phase: Verifying,
                    ..t
                },
                Some(Intent::CheckAcceptance),
            )
        }
        Command::Accept { passed, .. } => {
            within(&[Verifying])?;
            closed()?;
            if t.criteria == 0 || passed != t.criteria {
                return Err(Rejection::AcceptanceUnmet);
            }
            to(Succeeded)
        }
        Command::Fail { .. } => {
            within(&[Running, Verifying])?;
            closed()?;
            to(Failed)
        }
        Command::Block { .. } => {
            within(&[Running, Verifying])?;
            closed()?;
            to(Blocked)
        }
    };
    Ok(Decision { task, intent })
}

/// Canonical text form shared with the Lean model.
pub fn canonical(result: &Result<Decision, Rejection>) -> String {
    match result {
        Err(r) => format!("reject {}", r.name()),
        Ok(d) => {
            let t = d.task;
            let intent = match d.intent {
                None => "none".to_string(),
                Some(Intent::Execute { effect }) => format!("execute:{effect}"),
                Some(Intent::Reconcile { effect }) => format!("reconcile:{effect}"),
                Some(Intent::CheckAcceptance) => "check".to_string(),
            };
            format!(
                "{} {} {} {} {} {} {}",
                t.phase.name(),
                t.attempt,
                t.effects,
                t.open.map_or("closed", Class::name),
                t.cancelling,
                t.criteria,
                intent
            )
        }
    }
}
