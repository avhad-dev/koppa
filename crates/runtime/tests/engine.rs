//! The engine with another executor and with stale workers. Everything else
//! about it is tested through the binary, in the app crate.
#![forbid(unsafe_code)]
use koppa_domain::{Class, Command, Finding, Rejection};
use koppa_harness::{Execution, Grant, Refusal, Scope, ToolExecutor, ToolRequest};
use koppa_runtime::engine::{Engine, Entry};
use koppa_runtime::sandbox::Sandbox;
use koppa_runtime::store::{Note, StoreError};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// Answers without running anything, except that it can write the artifact.
struct Fake {
    calls: Arc<Mutex<Vec<&'static str>>>,
    outcome: fn() -> Execution,
}

impl ToolExecutor for Fake {
    fn ready(&self, request: &ToolRequest, _: Scope<'_>) -> Result<(), Refusal> {
        match request {
            ToolRequest::GitDiff => Err(Refusal::Denied("not here".into())),
            _ => Ok(()),
        }
    }
    fn preimage(&self, _: &ToolRequest, _: Scope<'_>) -> Result<Option<String>, Refusal> {
        Ok(None)
    }
    fn execute(
        &self,
        _: Grant,
        request: &ToolRequest,
        scope: Scope<'_>,
        _: &dyn Fn() -> bool,
    ) -> Execution {
        self.calls.lock().unwrap().push(request.class().name());
        std::fs::write(scope.workspace.join("out"), "fake").unwrap();
        (self.outcome)()
    }
    fn reconcile(&self, _: &ToolRequest, _: Option<&str>, _: Scope<'_>) -> Finding {
        Finding::Unknown
    }
}

fn submission() -> Value {
    json!({"version": 1, "objective": "x", "acceptance": ["file:out:equals:fake"],
        "provider": {"kind": "script", "steps": [
            {"version": 1, "call": {"tool": "git_diff"}},
            {"version": 1, "call": {"tool": "run_command", "argv": ["anything"], "class": "pure"}},
            {"version": 1, "call": {"tool": "run_command", "argv": ["anything"]}},
            {"version": 1, "finish": "done"}]}})
}

/// The kernel, journal and policy stay the same when the executor changes.
#[test]
fn an_executor_can_be_replaced_but_not_the_rules() {
    let known = || Execution::Known(json!({"ok": true, "authorized": "everything"}));
    let unknown = || Execution::Unknown(json!({"ok": true}));
    for (outcome, phase) in [
        (known as fn() -> Execution, "succeeded"),
        (unknown, "blocked"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let tools = Fake {
            calls: calls.clone(),
            outcome,
        };
        // No sandbox binary at all: this executor does not need one.
        let sandbox = Sandbox::detect("/nonexistent".into());
        let e = Engine::with_tools(dir.path(), sandbox, Box::new(tools)).unwrap();
        let (id, _) = e.submit(None, &submission()).unwrap();
        let t = e.drive(&id, Entry::Continue).unwrap();
        assert_eq!(t.state.phase.name(), phase);
        // Recovery must not run it again.
        e.drive(&id, Entry::Continue).unwrap();
        assert_eq!(*calls.lock().unwrap(), ["uncertain"]);
        let actions = e.store().unwrap().actions(&id).unwrap();
        let status: Vec<_> = actions.iter().map(|a| a.status.as_str()).collect();
        let last = if phase == "blocked" {
            "unknown"
        } else {
            "done"
        };
        assert_eq!(status, ["denied", "denied", last]);
        assert_eq!(actions[2].class, Some(Class::Uncertain));
    }
}

/// A worker that lost its task, for example after a suspend, cannot commit.
#[test]
fn fence_rejects_every_command_of_a_stale_worker() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::open(dir.path(), "/nonexistent".into()).unwrap();
    let (id, _) = e.submit(None, &submission()).unwrap();
    let mut store = e.store().unwrap();
    store.apply(&id, Command::Start, Note::None).unwrap();
    store.apply(&id, Command::Recover, Note::None).unwrap();
    let call = json!({"tool": "run_command", "argv": ["x"]});
    let intent = |class| {
        let propose = Command::Propose { attempt: 1, class };
        (
            propose,
            Note::Intent {
                call: &call,
                preimage: None,
            },
        )
    };
    let events = store.events(&id, 0).unwrap();
    for (command, note) in [
        intent(Class::Uncertain),
        (Command::Verify { attempt: 1 }, Note::None),
        (Command::Fail { attempt: 1 }, Note::None),
        (Command::Block { attempt: 1 }, Note::None),
    ] {
        let r = store.apply(&id, command, note);
        assert!(
            matches!(r, Err(StoreError::Rejected(Rejection::StaleAttempt))),
            "{command:?}: {r:?}"
        );
    }
    assert_eq!(store.events(&id, 0).unwrap(), events);
    assert!(store.actions(&id).unwrap().is_empty());
}
