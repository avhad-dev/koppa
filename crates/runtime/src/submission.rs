//! Validated task submissions (`contracts/submission.schema.json`).
use crate::{fsops, sha256_hex};
use koppa_harness::MAX_FILE_BYTES;
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    version: u32,
    pub objective: String,
    pub acceptance: Vec<String>,
    pub provider: ProviderSpec,
    #[serde(default)]
    pub limits: TaskLimits,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderSpec {
    /// In-process, deterministic.
    Script { steps: Vec<Value> },
    /// A sandboxed program: context JSON on stdin, one proposal on stdout.
    Process { argv: Vec<String> },
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TaskLimits {
    pub max_steps: usize,
    pub command_seconds: u64,
    pub output_bytes: usize,
    pub scratch_bytes: u64,
}

impl Default for TaskLimits {
    fn default() -> Self {
        TaskLimits {
            max_steps: 50,
            command_seconds: 60,
            output_bytes: 64 * 1024,
            scratch_bytes: 64 * 1024 * 1024,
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
        if !within(l.max_steps as u64, 1000)
            || !within(l.command_seconds, 3600)
            || !within(l.output_bytes as u64, 16 << 20)
            || !within(l.scratch_bytes, 4 << 30)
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
        ] {
            let mut s = good.clone();
            s[k] = v;
            assert!(Submission::parse(&s).is_err(), "accepted {s}");
        }
    }
}
