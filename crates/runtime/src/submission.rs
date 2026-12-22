//! Validated task submissions (`contracts/submission.schema.json`).
use crate::{fsops, sha256_hex};
use koppa_harness::{Limits, Skill, MAX_FILE_BYTES};
use serde::Deserialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    version: u32,
    pub objective: String,
    pub acceptance: Vec<String>,
    pub provider: ProviderSpec,
    /// Work in a new worktree of this repository instead of an empty directory.
    #[serde(default)]
    pub repo: Option<PathBuf>,
    /// Names of installed skills the provider should see.
    #[serde(default)]
    pub skills: Vec<String>,
    /// Only used to estimate cost when the provider does not report it.
    #[serde(default)]
    pub pricing: Option<Pricing>,
    #[serde(default)]
    pub limits: TaskLimits,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderSpec {
    /// In-process, deterministic.
    Script { steps: Vec<Value> },
    /// In-process, deterministic: follows the `koppa-steps` of a selected skill.
    Skill {},
    /// A sandboxed program: context JSON on stdin, one proposal on stdout.
    Process { argv: Vec<String> },
}

/// Microdollars per million tokens.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    pub input: u32,
    pub output: u32,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskLimits {
    pub max_steps: usize,
    pub command_seconds: u64,
    pub output_bytes: usize,
    pub scratch_bytes: u64,
    pub memory_bytes: u64,
    pub processes: u64,
    pub file_bytes: u64,
}

impl Default for TaskLimits {
    fn default() -> Self {
        let l = Limits::default();
        TaskLimits {
            max_steps: 50,
            command_seconds: l.wall.as_secs(),
            output_bytes: l.output_bytes,
            scratch_bytes: l.scratch_bytes,
            memory_bytes: l.memory_bytes,
            processes: l.processes,
            file_bytes: l.file_bytes,
        }
    }
}

impl TaskLimits {
    pub fn commands(&self) -> Limits {
        Limits {
            wall: Duration::from_secs(self.command_seconds),
            output_bytes: self.output_bytes,
            scratch_bytes: self.scratch_bytes,
            memory_bytes: self.memory_bytes,
            processes: self.processes,
            file_bytes: self.file_bytes,
        }
    }
}

impl Submission {
    pub fn parse(v: &Value) -> Result<Submission, String> {
        let s = Submission::deserialize(v).map_err(|e| e.to_string())?;
        let l = s.limits;
        let within = |n: u64, max: u64| (1..=max).contains(&n);
        if s.version != 1 {
            return Err("unsupported version".into());
        }
        if s.objective.trim().is_empty() {
            return Err("objective is empty".into());
        }
        if s.acceptance.is_empty() {
            return Err("at least one acceptance criterion is required".into());
        }
        for c in &s.acceptance {
            Criterion::parse(c)?;
        }
        if matches!(&s.provider, ProviderSpec::Process { argv } if argv.is_empty()) {
            return Err("provider argv is empty".into());
        }
        if s.skills.len() > 20 || !s.skills.iter().all(|n| Skill::valid_name(n)) {
            return Err("skills must be at most 20 valid skill names".into());
        }
        if s.repo.as_ref().is_some_and(|r| !r.is_absolute()) {
            return Err("repo must be an absolute path".into());
        }
        if !within(l.max_steps as u64, 1000)
            || !within(l.command_seconds, 3600)
            || !within(l.output_bytes as u64, 16 << 20)
            || !within(l.scratch_bytes, 4 << 30)
            || !within(l.memory_bytes, 1 << 40)
            || !within(l.processes, 4096)
            || !within(l.file_bytes, 1 << 40)
        {
            return Err("a limit is out of range".into());
        }
        Ok(s)
    }
}

/// A criterion the runtime checks itself, against actual bytes.
#[derive(Debug, PartialEq, Eq)]
pub struct Criterion<'a> {
    path: &'a str,
    sha256: String,
}

impl Criterion<'_> {
    /// `file:<path>:sha256:<hex>` or `file:<path>:equals:<text>`.
    pub fn parse(s: &str) -> Result<Criterion<'_>, String> {
        let bad = || format!("criterion is not verifiable: {s:?}");
        let rest = s.strip_prefix("file:").ok_or_else(bad)?;
        let (path, sha256) = if let Some((path, hex)) = rest.split_once(":sha256:") {
            let ok = hex.len() == 64
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            (path, ok.then(|| hex.to_string()).ok_or_else(bad)?)
        } else {
            let (path, text) = rest.split_once(":equals:").ok_or_else(bad)?;
            (path, sha256_hex(text.as_bytes()))
        };
        fsops::components(path).map_err(|e| format!("{}: {e}", bad()))?;
        Ok(Criterion { path, sha256 })
    }

    pub fn holds(&self, workspace: &Path) -> bool {
        fsops::fingerprint(workspace, self.path, MAX_FILE_BYTES).is_ok_and(|h| h == self.sha256)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn criteria_compare_actual_bytes() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("a"), "x:equals:y").unwrap();
        let hex = sha256_hex(b"x:equals:y");
        for (c, want) in [
            ("file:a:equals:x:equals:y".to_string(), true),
            (format!("file:a:sha256:{hex}"), true),
            ("file:a:equals:x".into(), false),
            ("file:b:equals:".into(), false),
        ] {
            assert_eq!(Criterion::parse(&c).unwrap().holds(ws.path()), want, "{c}");
        }
        for bad in [
            "it works",
            "file:a",
            "file:a:sha256:12",
            "file:../a:equals:x",
            "file::equals:x",
        ] {
            assert!(Criterion::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn submissions_are_strict() {
        let good = json!({"version": 1, "objective": "o", "acceptance": ["file:a:equals:x"],
                          "provider": {"kind": "script", "steps": []}});
        assert!(Submission::parse(&good).is_ok());
        for (k, v) in [
            ("version", json!(2)),
            ("objective", json!(" ")),
            ("acceptance", json!([])),
            ("acceptance", json!(["looks good"])),
            ("provider", json!({"kind": "remote"})),
            ("provider", json!({"kind": "process", "argv": []})),
            ("limits", json!({"max_steps": 0})),
            ("limits", json!({"sandbox": false})),
            ("trusted", json!(true)),
            ("repo", json!("relative/path")),
            ("skills", json!(["../escape"])),
            ("pricing", json!({"input": 1})),
        ] {
            let mut s = good.clone();
            s[k] = v;
            assert!(Submission::parse(&s).is_err(), "accepted {s}");
        }
    }
}
