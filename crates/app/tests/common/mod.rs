#![allow(dead_code)] // Each test binary uses a subset.
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

pub struct Koppa {
    pub dir: tempfile::TempDir,
}

pub fn repo(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize();
    root.unwrap().join(path).to_str().unwrap().to_string()
}

pub fn write(path: &str, content: &str) -> Value {
    json!({"version": 1, "call": {"tool": "write_file", "path": path, "content": content}})
}
pub fn call(call: Value) -> Value {
    json!({"version": 1, "call": call})
}
pub fn finish() -> Value {
    json!({"version": 1, "finish": "done"})
}
/// A submission whose script runs `steps` and must leave artifact.txt = "ok".
pub fn script(steps: &[Value]) -> Value {
    json!({"version": 1, "objective": "make the artifact", "acceptance": ["file:artifact.txt:equals:ok"],
           "provider": {"kind": "script", "steps": steps}})
}

impl Koppa {
    pub fn new() -> Koppa {
        Koppa {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    pub fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }
    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_koppa"));
        c.env("KOPPA_STATE", self.state()).args(args);
        c
    }
    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }
    /// Run with `--json`, check the exit code and parse every output line.
    pub fn lines(&self, args: &[&str], code: i32) -> Vec<Value> {
        let o = self.command(args).arg("--json").output().unwrap();
        let text = String::from_utf8(o.stdout).unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(code), "{args:?}: {text}{err}");
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    pub fn json(&self, args: &[&str], code: i32) -> Value {
        let mut v = self.lines(args, code);
        assert_eq!(v.len(), 1);
        v.remove(0)
    }
    pub fn file(&self, name: &str, v: &Value) -> String {
        let p = self.dir.path().join(name);
        std::fs::write(&p, v.to_string()).unwrap();
        p.to_str().unwrap().into()
    }
    pub fn submit(&self, key: &str, v: &Value, code: i32) -> Value {
        let f = self.file(&format!("{key}.json"), v);
        self.json(&["submit", &f, "--key", key], code)
    }
    pub fn workspace(&self, id: &str) -> PathBuf {
        self.json(&["inspect", id], 0)["workspace"]
            .as_str()
            .unwrap()
            .into()
    }
    pub fn phase(&self, id: &str) -> String {
        self.json(&["inspect", id], 0)["task"]["phase"]
            .as_str()
            .unwrap()
            .into()
    }
    pub fn kinds(&self, id: &str) -> Vec<String> {
        let events = self.lines(&["events", id], 0);
        events
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect()
    }
    /// Start koppa and return once it is parked at `checkpoint`.
    pub fn park(&self, args: &[&str], checkpoint: &str) -> Parked {
        let marker = self.dir.path().join("marker");
        let _ = std::fs::remove_file(&marker);
        let child = Parked(
            self.command(args)
                .env("KOPPA_PARK_AT", checkpoint)
                .env("KOPPA_PARK_FILE", &marker)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        wait("the checkpoint", || marker.exists());
        child
    }
    /// The id of the only task.
    pub fn only(&self) -> String {
        self.json(&["list"], 0)["id"].as_str().unwrap().into()
    }
}

pub fn wait(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Killed at the latest when the test ends, also when it fails.
pub struct Parked(Child);
impl Drop for Parked {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
pub fn kill(parked: Parked) {
    drop(parked);
}
