//! The standard tool executor: confined files and sandboxed commands.
use crate::sandbox::Sandbox;
use crate::sha256_hex;
use crate::{fsops, git};
use koppa_domain::Finding;
use koppa_harness::{Execution, Grant, Refusal, Scope, ToolExecutor, ToolRequest, MAX_FILE_BYTES};
use serde_json::{json, Value};

pub struct LocalTools {
    pub sandbox: Sandbox,
}

fn failed(error: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": error.to_string()})
}

impl ToolExecutor for LocalTools {
    fn ready(&self, request: &ToolRequest, scope: Scope<'_>) -> Result<(), Refusal> {
        match request {
            ToolRequest::ReadFile { path } | ToolRequest::WriteFile { path, .. } => {
                let parts = fsops::components(path).map_err(|e| Refusal::Denied(e.to_string()))?;
                // Git run by the owner in the worktree would follow this pointer.
                if scope.repository.is_some() && parts.first().is_some_and(|p| *p == ".git") {
                    return Err(Refusal::Denied(".git belongs to the owner".into()));
                }
                Ok(())
            }
            ToolRequest::GitDiff if scope.repository.is_none() => Err(Refusal::Denied(
                "the workspace is not a Git worktree".into(),
            )),
            ToolRequest::RunCommand { .. } | ToolRequest::GitDiff => self
                .sandbox
                .probe()
                .map_err(|e| Refusal::Unavailable(e.to_string())),
        }
    }

    fn preimage(&self, request: &ToolRequest, scope: Scope<'_>) -> Result<Option<String>, Refusal> {
        match request {
            ToolRequest::WriteFile { path, .. } => {
                fsops::fingerprint(scope.workspace, path, MAX_FILE_BYTES)
                    .map(Some)
                    .map_err(|e| Refusal::Denied(e.to_string()))
            }
            _ => Ok(None),
        }
    }

    fn execute(
        &self,
        _grant: Grant,
        request: &ToolRequest,
        scope: Scope<'_>,
        cancelled: &dyn Fn() -> bool,
    ) -> Execution {
        let workspace = scope.workspace;
        match request {
            ToolRequest::ReadFile { path } => {
                Execution::Known(match fsops::read(workspace, path, MAX_FILE_BYTES) {
                    Ok(Some(bytes)) => match String::from_utf8(bytes) {
                        Ok(content) => json!({"ok": true, "content": content}),
                        Err(_) => failed("file is not UTF-8"),
                    },
                    Ok(None) => failed("file does not exist"),
                    Err(e) => failed(e),
                })
            }
            ToolRequest::WriteFile { path, content } => {
                let now = || fsops::fingerprint(workspace, path, MAX_FILE_BYTES).ok();
                let before = now();
                match fsops::write(workspace, path, content.as_bytes()) {
                    Ok(()) => Execution::Known(
                        json!({"ok": true, "sha256": sha256_hex(content.as_bytes())}),
                    ),
                    // The rename may have happened before the error.
                    Err(e) if before.is_some() && before == now() => Execution::Known(failed(e)),
                    Err(e) => Execution::Unknown(failed(e)),
                }
            }
            ToolRequest::GitDiff => Execution::Known(match scope.repository {
                None => failed("the workspace is not a Git worktree"),
                Some(r) => match git::diff(
                    &self.sandbox,
                    r,
                    workspace,
                    false,
                    scope.limits.output_bytes,
                ) {
                    Ok(patch) => {
                        json!({"ok": true, "truncated": patch.truncated, "notes": patch.notes,
                               "diff": String::from_utf8_lossy(&patch.bytes)})
                    }
                    Err(e) => failed(e),
                },
            }),
            ToolRequest::RunCommand { argv } => {
                match self
                    .sandbox
                    .run(argv, Some(workspace), scope.limits, cancelled)
                {
                    // Refused before anything started.
                    Err(e) => Execution::Known(failed(e)),
                    Ok(out) => {
                        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                        let seen = json!({"ok": out.code == Some(0), "exit_code": out.code,
                                          "stdout": text(&out.stdout), "stderr": text(&out.stderr),
                                          "truncated": out.truncated});
                        // Killed by us or by a signal: it may have stopped halfway.
                        if out.code.is_some() {
                            Execution::Known(seen)
                        } else {
                            Execution::Unknown(seen)
                        }
                    }
                }
            }
        }
    }

    fn reconcile(
        &self,
        request: &ToolRequest,
        preimage: Option<&str>,
        scope: Scope<'_>,
    ) -> Finding {
        let ToolRequest::WriteFile { path, content } = request else {
            return Finding::Unknown;
        };
        // Not needed if the write runs again, but it may never do so.
        let _ = fsops::discard_partial(scope.workspace, path);
        match fsops::fingerprint(scope.workspace, path, MAX_FILE_BYTES) {
            Ok(now) if now == sha256_hex(content.as_bytes()) => Finding::Applied,
            Ok(now) if Some(now.as_str()) == preimage => Finding::NotApplied,
            _ => Finding::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koppa_domain::{decide, Command, Task};
    use koppa_harness::Limits;
    use std::fs::DirBuilder;
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn a_failed_write_is_known_only_if_nothing_changed() {
        let ws = tempfile::tempdir().unwrap();
        let locked = ws.path().join("locked");
        DirBuilder::new().mode(0o500).create(locked).unwrap();
        std::fs::create_dir(ws.path().join("dir")).unwrap();
        let write = |path: &str| {
            let mut t = decide(Task::new(1), Command::Start).unwrap().task();
            let class = koppa_domain::Class::Reconcilable;
            let d = decide(t, Command::Propose { attempt: 1, class }).unwrap();
            t = d.task();
            assert_eq!(t.effects, 1);
            let grant = Grant::from_decision(&d).unwrap();
            let request = json!({"tool": "write_file", "path": path, "content": "new"});
            let request = ToolRequest::parse(&request).unwrap();
            let tools = LocalTools {
                sandbox: Sandbox::detect("/nonexistent".into()),
            };
            let scope = Scope {
                workspace: ws.path(),
                repository: None,
                limits: &Limits::default(),
            };
            tools.execute(grant, &request, scope, &|| false)
        };
        assert!(matches!(write("ok"), Execution::Known(v) if v["ok"] == true));
        assert!(matches!(write("locked/new"), Execution::Known(v) if v["ok"] == false));
        // What is there cannot be compared, so nobody knows.
        assert!(matches!(write("dir"), Execution::Unknown(v) if v["ok"] == false));
    }
}
