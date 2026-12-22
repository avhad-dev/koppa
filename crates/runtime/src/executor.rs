//! The standard tool executor: confined file access in the task workspace.
use crate::fsops;
use crate::sha256_hex;
use koppa_domain::Finding;
use koppa_harness::{Execution, Grant, ToolExecutor, ToolRequest, MAX_FILE_BYTES};
use serde_json::json;
use std::path::Path;

pub struct LocalTools;

impl ToolExecutor for LocalTools {
    fn ready(&self, request: &ToolRequest) -> Result<(), String> {
        let (ToolRequest::ReadFile { path } | ToolRequest::WriteFile { path, .. }) = request;
        fsops::components(path).map(drop).map_err(|e| e.to_string())
    }

    fn preimage(&self, request: &ToolRequest, workspace: &Path) -> Result<Option<String>, String> {
        match request {
            ToolRequest::WriteFile { path, .. } => {
                fsops::fingerprint(workspace, path, MAX_FILE_BYTES)
                    .map(Some)
                    .map_err(|e| e.to_string())
            }
            ToolRequest::ReadFile { .. } => Ok(None),
        }
    }

    fn execute(
        &self,
        _grant: Grant,
        request: &ToolRequest,
        workspace: &Path,
        _cancelled: &dyn Fn() -> bool,
    ) -> Execution {
        match request {
            ToolRequest::ReadFile { path } => {
                Execution::Known(match fsops::read(workspace, path, MAX_FILE_BYTES) {
                    Ok(Some(bytes)) => match String::from_utf8(bytes) {
                        Ok(content) => json!({"ok": true, "content": content}),
                        Err(_) => json!({"ok": false, "error": "file is not UTF-8"}),
                    },
                    Ok(None) => json!({"ok": false, "error": "file does not exist"}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                })
            }
            ToolRequest::WriteFile { path, content } => {
                let before = fsops::fingerprint(workspace, path, MAX_FILE_BYTES).ok();
                match fsops::write(workspace, path, content.as_bytes()) {
                    Ok(()) => Execution::Known(
                        json!({"ok": true, "sha256": sha256_hex(content.as_bytes())}),
                    ),
                    Err(e) => {
                        // The rename may have happened before the error.
                        let after = fsops::fingerprint(workspace, path, MAX_FILE_BYTES).ok();
                        let result = json!({"ok": false, "error": e.to_string()});
                        if before.is_some() && before == after {
                            Execution::Known(result)
                        } else {
                            Execution::Unknown(result)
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
        workspace: &Path,
    ) -> Finding {
        let ToolRequest::WriteFile { path, content } = request else {
            return Finding::Unknown;
        };
        // Not needed if the write runs again, but it may never do so.
        let _ = fsops::discard_partial(workspace, path);
        match fsops::fingerprint(workspace, path, MAX_FILE_BYTES) {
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
            LocalTools.execute(grant, &request, ws.path(), &|| false)
        };
        assert!(matches!(write("ok"), Execution::Known(v) if v["ok"] == true));
        assert!(matches!(write("locked/new"), Execution::Known(v) if v["ok"] == false));
        // What is there cannot be compared, so nobody knows.
        assert!(matches!(write("dir"), Execution::Unknown(v) if v["ok"] == false));
    }
}
