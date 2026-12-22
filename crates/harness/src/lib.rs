//! Embeddable agent loop. Providers propose, the [`Host`] decides and records,
//! and executors act only with a [`Grant`] that the kernel authorized.
#![forbid(unsafe_code)]

mod provider;
mod skill;
mod tools;

pub use provider::{
    parse_reply, Context, Exchange, Proposal, Provider, ProviderError, Reply, ScriptProvider,
    SkillProvider, Usage,
};
pub use skill::{Skill, MAX_SKILL_BYTES};
pub use tools::{
    Execution, Grant, Limits, Refusal, Repository, Scope, ToolExecutor, ToolRequest,
    MAX_FILE_BYTES, TOOLS,
};

use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    /// The task ended, blocked, or now belongs to someone else.
    Stop,
}

/// One provider step, reported to the host for observation only.
#[derive(Debug)]
pub struct StepReport<'a> {
    pub elapsed: Duration,
    pub context: &'a Context,
    pub reply: Result<&'a Reply, &'a ProviderError>,
}

/// The authority around the loop: policy, durable checkpoints, cancellation
/// and observation. The loop itself keeps no state that recovery would need.
pub trait Host {
    type Error;
    /// Whether this worker may still act. Checked before every provider call.
    fn active(&mut self) -> Result<Flow, Self::Error>;
    /// Polled during a provider call, which should end early once this is true.
    fn cancelled(&self) -> bool;
    /// Rebuilt from durable state, so a new process continues where one died.
    fn context(&mut self) -> Result<Context, Self::Error>;
    fn observe(&mut self, step: StepReport<'_>) -> Result<(), Self::Error>;
    /// Validate, authorize, journal and execute an untrusted tool call.
    fn call(&mut self, call: &Value) -> Result<Flow, Self::Error>;
    /// The provider claims to be done; the host verifies that itself.
    fn finish(&mut self) -> Result<Flow, Self::Error>;
    fn give_up(&mut self, reason: &'static str) -> Result<Flow, Self::Error>;
}

/// Run one task until the host stops it.
pub fn run<H: Host>(
    provider: &mut dyn Provider,
    host: &mut H,
    max_steps: usize,
) -> Result<(), H::Error> {
    while host.active()? == Flow::Continue {
        let context = host.context()?;
        let flow = if context.history.len() >= max_steps {
            host.give_up("step_limit")?
        } else {
            let start = Instant::now();
            let reply = provider.propose(&context, &|| host.cancelled());
            host.observe(StepReport {
                elapsed: start.elapsed(),
                context: &context,
                reply: reply.as_ref(),
            })?;
            match reply {
                Ok(Reply {
                    proposal: Proposal::Call(call),
                    ..
                }) => host.call(&call)?,
                Ok(Reply {
                    proposal: Proposal::Finish,
                    ..
                }) => host.finish()?,
                Err(e) => host.give_up(e.category())?,
            }
        };
        if flow == Flow::Stop {
            break;
        }
    }
    Ok(())
}
