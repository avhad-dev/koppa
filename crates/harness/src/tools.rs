use koppa_domain::{Class, Decision, Finding, Intent};
use serde_json::Value;
use std::path::Path;

pub const TOOLS: [&str; 2] = ["read_file", "write_file"];
pub const MAX_FILE_BYTES: u64 = 1 << 20;

/// A validated tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRequest {
    ReadFile { path: String },
    WriteFile { path: String, content: String },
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
            ToolRequest::ReadFile { .. } => Class::Read,
            ToolRequest::WriteFile { .. } => Class::Reconcilable,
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
    fn ready(&self, request: &ToolRequest) -> Result<(), String>;
    /// State recorded with the intent, for later reconciliation.
    fn preimage(&self, request: &ToolRequest, workspace: &Path) -> Result<Option<String>, String>;
    fn execute(
        &self,
        grant: Grant,
        request: &ToolRequest,
        workspace: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Execution;
    /// Compare the world with the recorded intent after a lost observation.
    fn reconcile(&self, request: &ToolRequest, preimage: Option<&str>, workspace: &Path)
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
