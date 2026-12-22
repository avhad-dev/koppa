use koppa_domain::{Class, Decision, Finding, Intent};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const TOOLS: [&str; 4] = ["read_file", "write_file", "run_command", "git_diff"];
pub const MAX_FILE_BYTES: u64 = 1 << 20;

/// Bounds on everything a task starts.
#[derive(Clone, Debug)]
pub struct Limits {
    pub wall: Duration,
    /// Kept per output stream; the rest is discarded.
    pub output_bytes: usize,
    /// Size of each private scratch mount.
    pub scratch_bytes: u64,
    /// Address space of each process, not of the whole command.
    pub memory_bytes: u64,
    pub processes: u64,
    /// Largest file the command can write.
    pub file_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            wall: Duration::from_secs(60),
            output_bytes: 64 << 10,
            scratch_bytes: 64 << 20,
            memory_bytes: 4 << 30,
            processes: 256,
            file_bytes: 256 << 20,
        }
    }
}

/// Where Git keeps a task worktree's metadata, as recorded when it was created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    /// Commit the task started from.
    pub base: String,
}

/// Where an effect may act, and how much it may use.
#[derive(Clone, Copy, Debug)]
pub struct Scope<'a> {
    pub workspace: &'a Path,
    /// Set when the workspace is a Git worktree.
    pub repository: Option<&'a Repository>,
    pub limits: &'a Limits,
}

/// Why a valid request does not become an effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not allowed. The provider is told and may try something else.
    Denied(String),
    /// Allowed, but cannot be done safely here. The task blocks for the owner.
    Unavailable(String),
}

/// A validated tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRequest {
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        content: String,
    },
    RunCommand {
        argv: Vec<String>,
    },
    /// Everything changed since the task started.
    GitDiff,
}

impl ToolRequest {
    /// Strict parsing of untrusted input: unknown tools, missing, mistyped or
    /// extra fields (such as a claimed `class`) are all refused.
    pub fn parse(call: &Value) -> Result<ToolRequest, String> {
        let o = call.as_object().ok_or("call is not an object")?;
        let text = |k: &str| {
            o.get(k)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or(format!("`{k}` must be a string"))
        };
        let tool = text("tool")?;
        let (request, fields): (_, &[&str]) = match tool.as_str() {
            "read_file" => (
                ToolRequest::ReadFile {
                    path: text("path")?,
                },
                &["path"],
            ),
            "write_file" => (
                ToolRequest::WriteFile {
                    path: text("path")?,
                    content: text("content")?,
                },
                &["path", "content"],
            ),
            "run_command" => {
                let argv = o.get("argv").and_then(Value::as_array);
                let argv: Option<Vec<String>> =
                    argv.and_then(|a| a.iter().map(|v| v.as_str().map(str::to_string)).collect());
                match argv {
                    Some(argv) if !argv.is_empty() && !argv.iter().any(|a| a.contains('\0')) => {
                        (ToolRequest::RunCommand { argv }, &["argv"])
                    }
                    _ => return Err("`argv` must be a non-empty array of strings".into()),
                }
            }
            "git_diff" => (ToolRequest::GitDiff, &[]),
            _ => return Err("unknown tool".into()),
        };
        if let Some(k) = o
            .keys()
            .find(|k| *k != "tool" && !fields.contains(&k.as_str()))
        {
            return Err(format!("unexpected field `{k}`"));
        }
        if matches!(&request, ToolRequest::WriteFile { content, .. } if content.len() as u64 > MAX_FILE_BYTES)
        {
            return Err("content is too large".into());
        }
        Ok(request)
    }

    /// Decided here, never taken from the provider.
    pub fn class(&self) -> Class {
        match self {
            ToolRequest::ReadFile { .. } | ToolRequest::GitDiff => Class::Read,
            ToolRequest::WriteFile { .. } => Class::Reconcilable,
            // Nobody can tell from outside how far a command got.
            ToolRequest::RunCommand { .. } => Class::Uncertain,
        }
    }
}

/// Permission to run one effect once. Only a kernel decision yields one.
#[derive(Debug)]
pub struct Grant {
    effect: u64,
    attempt: u64,
}

impl Grant {
    pub fn from_decision(d: &Decision) -> Option<Grant> {
        match d.intent() {
            Some(Intent::Execute { effect }) => Some(Grant {
                effect,
                attempt: d.task().attempt,
            }),
            _ => None,
        }
    }
    pub fn effect(&self) -> u64 {
        self.effect
    }
    pub fn attempt(&self) -> u64 {
        self.attempt
    }
}

#[derive(Debug)]
pub enum Execution {
    /// The outcome is known, whether or not the tool succeeded.
    Known(Value),
    /// It may or may not have happened.
    Unknown(Value),
}

/// Performs authorized effects. Implementations can be swapped freely: they
/// see only granted, validated requests and cannot change policy.
pub trait ToolExecutor {
    /// Refuse before anything is journaled, for example without a sandbox.
    fn ready(&self, request: &ToolRequest, scope: Scope<'_>) -> Result<(), Refusal>;
    /// State recorded with the intent, for later reconciliation.
    fn preimage(&self, request: &ToolRequest, scope: Scope<'_>) -> Result<Option<String>, Refusal>;
    fn execute(
        &self,
        grant: Grant,
        request: &ToolRequest,
        scope: Scope<'_>,
        cancelled: &dyn Fn() -> bool,
    ) -> Execution;
    /// Compare the world with the recorded intent after a lost observation.
    fn reconcile(&self, request: &ToolRequest, preimage: Option<&str>, scope: Scope<'_>)
        -> Finding;
}

#[cfg(test)]
mod tests {
    use super::*;
    use koppa_domain::{decide, Command, Task};
    use serde_json::json;

    #[test]
    fn claims_in_a_call_do_not_become_authority() {
        let good = json!({"tool": "write_file", "path": "a", "content": "b"});
        assert_eq!(
            ToolRequest::parse(&good).unwrap().class(),
            Class::Reconcilable
        );
        for (k, v) in [
            ("class", json!("pure")),
            ("authorized", json!(true)),
            ("replay", json!("read")),
        ] {
            let mut call = good.clone();
            call[k] = v;
            assert!(ToolRequest::parse(&call).is_err(), "accepted {call}");
        }
        for bad in [
            json!("x"),
            json!({"tool": "sudo"}),
            json!({"tool": "read_file"}),
            json!({"tool": "read_file", "path": 1}),
            json!({"tool": "write_file", "path": "a"}),
            json!({"tool": "run_command", "argv": "ls"}),
            json!({"tool": "run_command", "argv": []}),
            json!({"tool": "run_command", "argv": ["ls"], "network": true}),
        ] {
            assert!(ToolRequest::parse(&bad).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn grants_exist_only_for_execute_intents() {
        let started = decide(Task::new(1), Command::Start).unwrap();
        assert!(Grant::from_decision(&started).is_none());
        let propose = Command::Propose {
            attempt: 1,
            class: Class::Uncertain,
        };
        let proposed = decide(started.task(), propose).unwrap();
        assert_eq!(Grant::from_decision(&proposed).unwrap().effect(), 1);
        let recovered = decide(proposed.task(), Command::Recover).unwrap();
        assert!(Grant::from_decision(&recovered).is_none());
    }
}
