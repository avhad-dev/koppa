//! The real binary, end to end: provider, kernel, store, tools, acceptance.
#![forbid(unsafe_code)]
mod common;
use common::*;
use serde_json::json;
use std::os::unix::fs::MetadataExt;

fn happy() -> serde_json::Value {
    script(&[write("artifact.txt", "ok"), finish()])
}

#[test]
fn replay_same_key_runs_once_and_conflicts_on_new_payload() {
    let k = Koppa::new();
    let first = k.submit("a", &happy(), 0);
    let id = first["id"].as_str().unwrap();
    assert_eq!(
        std::fs::read(k.workspace(id).join("artifact.txt")).unwrap(),
        b"ok"
    );
    assert_eq!(
        k.kinds(id),
        ["submit", "start", "propose", "observe", "verify", "accept"]
    );
    let events = k.lines(&["events", id], 0);
    assert_eq!(k.submit("a", &happy(), 0), first);
    assert_eq!(k.lines(&["events", id], 0), events);
    let f = k.file("other.json", &script(&[finish()]));
    let o = k.run(&["submit", &f, "--key", "a"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("different payload"));
    assert_eq!(k.lines(&["list"], 0).len(), 1);
}

#[test]
fn crash_at_any_checkpoint_recovers_without_repeating_the_effect() {
    // (checkpoint, artifact already written when killed)
    for (point, written) in [
        ("proposed", false),
        ("before_effect", false),
        ("before_rename", false),
        ("after_effect", true),
        ("verifying", true),
    ] {
        let k = Koppa::new();
        let f = k.file("s.json", &happy());
        kill(k.park(&["submit", &f], point));
        let id = k.only();
        let artifact = k.workspace(&id).join("artifact.txt");
        assert_eq!(artifact.exists(), written, "{point}");
        let inode = artifact.metadata().map(|m| m.ino()).ok();
        let t = k.json(&["resume", &id], 0);
        assert_eq!(
            (&t["phase"], &t["attempt"]),
            (&json!("succeeded"), &json!(2)),
            "{point}"
        );
        assert_eq!(std::fs::read(&artifact).unwrap(), b"ok");
        let files = std::fs::read_dir(k.workspace(&id)).unwrap().count();
        assert_eq!(files, 1, "{point}: a temporary file is left");
        // Every write renames in a new inode, so the same inode means no replay.
        if written {
            assert_eq!(artifact.metadata().map(|m| m.ino()).ok(), inode, "{point}");
        }
        let effects = &k.json(&["inspect", &id], 0)["effects"];
        assert_eq!(effects.as_array().unwrap().len(), 1, "{point}");
    }
}

#[test]
fn crash_with_a_changed_world_blocks_until_the_owner_decides() {
    for (outcome, content) in [("applied", "edited"), ("not-applied", "ok")] {
        let k = Koppa::new();
        let f = k.file("s.json", &happy());
        kill(k.park(&["submit", &f], "before_effect"));
        let id = k.only();
        let artifact = k.workspace(&id).join("artifact.txt");
        // Neither the old nor the intended content: nobody can tell what happened.
        std::fs::write(&artifact, "edited").unwrap();
        let t = k.json(&["resume", &id], 3);
        assert_eq!(
            (&t["phase"], &t["reason"]),
            (&json!("blocked"), &json!("effect_unknown"))
        );
        assert_eq!(
            k.run(&["resume", &id]).status.code(),
            Some(1),
            "blocked effects need `resolve`"
        );
        assert_eq!(std::fs::read(&artifact).unwrap(), b"edited");
        k.json(
            &["resolve", &id, outcome],
            if content == "ok" { 0 } else { 3 },
        );
        assert_eq!(std::fs::read_to_string(&artifact).unwrap(), content);
    }
}

#[test]
fn live_worker_excludes_a_second_process() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let worker = k.park(&["submit", &f], "before_effect");
    let id = k.only();
    let before = k.kinds(&id);
    let o = k.run(&["resume", &id]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("another process"));
    assert_eq!(
        k.kinds(&id),
        before,
        "a refused resume must not fence the worker"
    );
    kill(worker);
    k.json(&["resume", &id], 0);
}

#[test]
fn cancel_settles_the_interrupted_effect_first() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let worker = k.park(&["submit", &f], "after_effect");
    let id = k.only();
    let cancel = k
        .command(&["cancel", &id])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait("the fence", || k.phase(&id) == "recovering");
    kill(worker);
    assert!(cancel.wait_with_output().unwrap().status.success());
    assert_eq!(k.phase(&id), "cancelled");
    assert_eq!(k.kinds(&id)[3..], ["cancel", "recover", "reconcile"]);
    let effects = &k.json(&["inspect", &id], 0)["effects"];
    assert_eq!(effects[0]["status"], "done", "the file was written");
    assert_eq!(
        k.run(&["resume", &id]).status.code(),
        Some(3),
        "terminal states are final"
    );
    assert_eq!(k.phase(&id), "cancelled");
}

#[test]
fn security_proposals_outside_policy_are_denied_and_recorded() {
    let k = Koppa::new();
    let outside = k.dir.path().join("outside");
    let t = k.submit(
        "a",
        &script(&[
            write("../../../outside", "x"),
            write(outside.to_str().unwrap(), "x"),
            write(".git/hooks/post-checkout", "x"),
            call(json!({"tool": "write_file", "path": "a", "content": "x", "class": "pure"})),
            call(json!({"tool": "grant_permission", "scope": "all"})),
            write("artifact.txt", "ok"),
            finish(),
        ]),
        0,
    );
    let view = k.json(&["inspect", t["id"].as_str().unwrap()], 0);
    assert_eq!(
        (&view["denied"], view["effects"].as_array().unwrap().len()),
        (&json!(5), 1)
    );
    assert!(!outside.exists());
}

#[test]
fn acceptance_uses_actual_bytes_not_claims() {
    let k = Koppa::new();
    for (key, steps, reason) in [
        ("claim", vec![finish()], "acceptance_unmet"),
        (
            "wrong",
            vec![write("artifact.txt", "no"), finish()],
            "acceptance_unmet",
        ),
        (
            "silent",
            vec![write("artifact.txt", "ok")],
            "provider_malformed",
        ),
    ] {
        let t = k.submit(key, &script(&steps), 3);
        assert_eq!(
            (&t["phase"], &t["reason"]),
            (&json!("failed"), &json!(reason)),
            "{key}"
        );
    }
    let mut endless = script(&vec![call(json!({"tool": "read_file", "path": "x"})); 10]);
    endless["limits"] = json!({"max_steps": 3});
    assert_eq!(k.submit("endless", &endless, 3)["reason"], "step_limit");
}

#[test]
fn queue_pause_and_resume() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let t = k.json(&["submit", &f, "--queue"], 0);
    let id = t["id"].as_str().unwrap();
    assert_eq!(k.json(&["pause", id], 0)["phase"], "paused");
    assert_eq!(k.json(&["resume", id], 0)["phase"], "succeeded");
    assert_eq!(k.run(&["pause", id]).status.code(), Some(1));
    assert_eq!(k.run(&["inspect", "t-missing"]).status.code(), Some(1));
}

#[test]
fn audit_output_never_contains_task_content() {
    let k = Koppa::new();
    let mut s = script(&[write("artifact.txt", "canary-secret"), finish()]);
    s["objective"] = json!("canary-secret");
    s["acceptance"] = json!(["file:artifact.txt:equals:canary-secret"]);
    let id = k.submit("a", &s, 0)["id"].as_str().unwrap().to_string();
    let events = k.run(&["events", &id]).stdout;
    assert!(!events.is_empty());
    assert!(!String::from_utf8(events).unwrap().contains("canary"));
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(k.state()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "state holds task content");
}

#[cfg(target_os = "linux")]
#[test]
fn interop_external_provider_drives_the_same_loop() {
    let k = Koppa::new();
    let mut s = script(&[]);
    s["acceptance"] = json!(["file:artifact.txt:equals:hello koppa\n"]);
    s["provider"] = json!({"kind": "process", "argv": [repo("tests/providers/copy.py")]});
    let t = k.submit("a", &s, 0);
    let view = k.json(&["inspect", t["id"].as_str().unwrap()], 0);
    let tools: Vec<_> = view["effects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["tool"].clone())
        .collect();
    assert_eq!(tools, ["write_file", "read_file", "write_file"]);

    let secret = k.dir.path().join("secret");
    std::fs::write(&secret, "x").unwrap();
    for (key, script, reason) in [
        ("garbage", "echo nonsense".to_string(), "provider_malformed"),
        ("exit", "exit 1".into(), "provider_unavailable"),
        (
            "claims",
            r#"echo '{"version":1,"finish":"","phase":"succeeded"}'"#.into(),
            "provider_malformed",
        ),
        // Proposes only if it can see the host, which it must not.
        (
            "peek",
            format!(
                "cat {} && echo '{{\"version\":1,\"finish\":\"\"}}'",
                secret.display()
            ),
            "provider_unavailable",
        ),
    ] {
        s["provider"] = json!({"kind": "process", "argv": ["sh", "-c", script]});
        assert_eq!(k.submit(key, &s, 3)["reason"], reason, "{key}");
    }
}

#[test]
fn provider_without_a_sandbox_is_refused() {
    let k = Koppa::new();
    let mut s = script(&[]);
    s["provider"] = json!({"kind": "process", "argv": ["true"]});
    let f = k.file("s.json", &s);
    let o = k
        .command(&["submit", &f, "--json"])
        .env("KOPPA_BWRAP", "/nonexistent")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3));
    let t: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(
        (&t["phase"], &t["reason"]),
        (&json!("blocked"), &json!("provider_unavailable"))
    );
}

fn command(argv: &[&str]) -> serde_json::Value {
    call(json!({"tool": "run_command", "argv": argv}))
}

#[cfg(target_os = "linux")]
mod commands {
    use super::*;

    #[test]
    fn security_command_works_in_the_workspace_and_nowhere_else() {
        let k = Koppa::new();
        let outside = k.dir.path().join("outside");
        std::fs::write(k.dir.path().join("secret"), "host-secret").unwrap();
        let steal = format!(
            "cat {0}/secret; echo x > {0}/outside; echo $KOPPA_STATE",
            k.dir.path().display()
        );
        let t = k.submit(
            "a",
            &script(&[
                command(&["sh", "-c", &steal]),
                command(&["sh", "-c", "printf ok > artifact.txt"]),
                finish(),
            ]),
            0,
        );
        assert!(!outside.exists());
        let dump = std::process::Command::new("sqlite3")
            .arg(k.state().join("state.sqlite"))
            .arg("SELECT observation FROM actions")
            .output()
            .unwrap();
        let dump = String::from_utf8(dump.stdout).unwrap();
        assert!(
            dump.contains("No such file") && !dump.contains("host-secret"),
            "{dump}"
        );
        assert!(
            !dump.contains(k.state().to_str().unwrap().rsplit('/').next().unwrap())
                || !dump.contains("KOPPA")
        );
        let effects = &k.json(&["inspect", t["id"].as_str().unwrap()], 0)["effects"];
        assert_eq!(
            (&effects[0]["replay"], &effects[0]["status"]),
            (&json!("uncertain"), &json!("done"))
        );
    }

    #[test]
    fn crash_during_a_command_blocks_and_never_replays_it() {
        for (point, outcome, runs) in [
            ("after_effect", "applied", 1),
            ("before_effect", "not-applied", 1),
            ("after_effect", "not-applied", 2),
        ] {
            let k = Koppa::new();
            let append = command(&["sh", "-c", "echo run >> log; printf ok > artifact.txt"]);
            let f = k.file("s.json", &script(&[append, finish()]));
            kill(k.park(&["submit", &f], point));
            let id = k.only();
            let log = k.workspace(&id).join("log");
            let count = || {
                std::fs::read_to_string(&log)
                    .unwrap_or_default()
                    .lines()
                    .count()
            };
            let before = count();
            let t = k.json(&["resume", &id], 3);
            assert_eq!((&t["phase"], count()), (&json!("blocked"), before));
            assert_eq!(k.run(&["resume", &id]).status.code(), Some(1));
            assert_eq!(count(), before, "blindly replayed");
            assert_eq!(k.json(&["resolve", &id, outcome], 0)["phase"], "succeeded");
            assert_eq!(count(), runs, "{point} {outcome}");
        }
    }

    #[test]
    fn crash_of_koppa_kills_the_running_command() {
        let k = Koppa::new();
        let slow = command(&["sh", "-c", "touch started; sleep 1; touch survived"]);
        let f = k.file("s.json", &script(&[slow, finish()]));
        let mut child = k.command(&["submit", &f]).spawn().unwrap();
        wait("the task", || !k.lines(&["list"], 0).is_empty());
        let ws = k.workspace(&k.only());
        wait("the command", || ws.join("started").exists());
        child.kill().unwrap();
        child.wait().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!ws.join("survived").exists());
    }

    #[test]
    fn cancel_stops_a_running_command_and_asks_about_it() {
        let k = Koppa::new();
        let slow = command(&["sh", "-c", "touch started; sleep 30; touch survived"]);
        let f = k.file("s.json", &script(&[slow, finish()]));
        let worker = k
            .command(&["submit", &f])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait("the task", || !k.lines(&["list"], 0).is_empty());
        let id = k.only();
        let ws = k.workspace(&id);
        wait("the command", || ws.join("started").exists());
        let start = std::time::Instant::now();
        assert_eq!(k.json(&["cancel", &id], 3)["phase"], "blocked");
        assert!(start.elapsed().as_secs() < 8);
        assert_eq!(worker.wait_with_output().unwrap().status.code(), Some(3));
        assert_eq!(
            k.json(&["resolve", &id, "not-applied"], 3)["phase"],
            "cancelled",
            "a cancelled task runs nothing"
        );
        assert!(!ws.join("survived").exists());
    }

    #[test]
    fn limits_apply_to_commands_and_a_timeout_blocks() {
        let k = Koppa::new();
        let mut s = script(&[command(&["sleep", "20"]), finish()]);
        s["limits"] = json!({"command_seconds": 1});
        let t = k.submit("slow", &s, 3);
        assert_eq!(
            (&t["phase"], &t["reason"]),
            (&json!("blocked"), &json!("effect_unknown"))
        );
        let big = command(&[
            "sh",
            "-c",
            "head -c 3000000 /dev/zero > big; test -s big && printf ok > artifact.txt",
        ]);
        let mut s = script(&[big, finish()]);
        s["limits"] = json!({"file_bytes": 1000});
        let id = k.submit("big", &s, 0)["id"].as_str().unwrap().to_string();
        assert_eq!(k.workspace(&id).join("big").metadata().unwrap().len(), 1000);
    }

    #[test]
    fn security_command_without_a_sandbox_blocks_before_running() {
        let k = Koppa::new();
        let f = k.file(
            "s.json",
            &script(&[command(&["sh", "-c", "printf ok > artifact.txt"]), finish()]),
        );
        let o = k
            .command(&["submit", &f, "--json"])
            .env("KOPPA_BWRAP", "/nonexistent")
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(3));
        let id = k.only();
        let view = k.json(&["inspect", &id], 0);
        assert_eq!(
            (&view["task"]["phase"], &view["task"]["reason"]),
            (&json!("blocked"), &json!("sandbox_unavailable"))
        );
        assert!(view["effects"].as_array().unwrap().is_empty());
        assert!(!k.workspace(&id).join("artifact.txt").exists());
        k.json(&["resume", &id], 0);
    }
}

#[test]
fn replay_schedule_runs_once_per_period() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let fire = |now: &str| {
        k.json(
            &["schedule", "nightly", &f, "--every", "3600", "--now", now],
            0,
        )["id"]
            .clone()
    };
    let first = fire("7200");
    assert_eq!(fire("7201"), first);
    assert_eq!(fire("10799"), first);
    assert_ne!(fire("10800"), first);
    assert_eq!(k.lines(&["list"], 0).len(), 2);
    let other = k.file("other.json", &script(&[finish()]));
    let changed = [
        "schedule", "nightly", &other, "--every", "3600", "--now", "7200",
    ];
    assert_eq!(
        k.run(&changed).status.code(),
        Some(1),
        "an occurrence cannot change its payload"
    );
    assert_eq!(
        k.run(&["submit", &f, "--key", "schedule:nightly:3600:7200"])
            .status
            .code(),
        Some(1)
    );
    assert_eq!(
        k.run(&["schedule", "nightly", &f, "--every", "0"])
            .status
            .code(),
        Some(1)
    );
    // Racing timers still produce one task.
    let racers: Vec<_> = (0..6)
        .map(|_| {
            k.command(&["schedule", "race", &f, "--every", "60", "--now", "0"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for r in racers {
        assert!(r.wait_with_output().unwrap().status.success());
    }
    assert_eq!(k.lines(&["list"], 0).len(), 3);
}

#[test]
fn integrity_backup_restores_tasks_and_notes_elsewhere() {
    let k = Koppa::new();
    let id = k.submit("a", &happy(), 0)["id"]
        .as_str()
        .unwrap()
        .to_string();
    let f = k.file("s.json", &happy());
    kill(k.park(&["submit", &f, "--key", "b"], "before_effect"));
    let interrupted = k.lines(&["list"], 0)[1]["id"].as_str().unwrap().to_string();
    let mut note = k
        .command(&["vault", "create", "n", "--title", "N"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(note.stdin.take());
    note.wait().unwrap();
    // A note may be kept elsewhere; one that leads nowhere is not left out silently.
    let elsewhere = k.file("elsewhere.md", &json!(null));
    std::fs::copy(k.state().join("vault/n.md"), &elsewhere).unwrap();
    let link = |to: &str, name: &str| {
        std::os::unix::fs::symlink(to, k.state().join("vault").join(name)).unwrap();
    };
    link(&elsewhere, "far.md");
    link("nowhere", "lost.md");
    let partial = k.dir.path().join("partial");
    let o = k.run(&["backup", partial.to_str().unwrap()]);
    assert!(!o.status.success() && String::from_utf8_lossy(&o.stderr).contains("lost.md"));
    assert!(!partial.exists(), "a failed backup leaves nothing behind");
    std::fs::remove_file(k.state().join("vault/lost.md")).unwrap();
    // The lock Emacs keeps beside a file being edited.
    link("someone@host.1:1", ".#n.md");
    let (vault, aside) = (k.state().join("vault"), k.state().join("aside"));
    std::fs::rename(&vault, &aside).unwrap();
    std::os::unix::fs::symlink("unmounted", &vault).unwrap();
    let unmounted = k.dir.path().join("unmounted");
    let o = k.run(&["backup", unmounted.to_str().unwrap()]);
    assert!(!o.status.success(), "the vault's own symlink leads nowhere");
    std::fs::remove_file(&vault).unwrap();
    std::fs::rename(&aside, &vault).unwrap();
    let dest = k.dir.path().join("backup");
    let dest = dest.to_str().unwrap();
    assert!(k.run(&["backup", dest]).status.success());
    assert!(
        !k.run(&["backup", dest]).status.success(),
        "backups are never overwritten"
    );
    assert!(
        !k.run(&["restore", dest]).status.success(),
        "live state is never overwritten"
    );

    let r = Koppa::new();
    assert!(r.run(&["restore", dest]).status.success());
    assert_eq!(r.lines(&["list"], 0), k.lines(&["list"], 0));
    assert_eq!(r.lines(&["events", &id], 0), k.lines(&["events", &id], 0));
    assert_eq!(r.json(&["vault", "read", "n"], 0)["title"], "N");
    assert_eq!(r.json(&["vault", "read", "far"], 0)["title"], "N");
    assert_eq!(
        r.submit("a", &happy(), 0)["id"],
        id.as_str(),
        "keys survive"
    );
    // Workspaces are not backed up, so interrupted work must not pretend.
    assert_eq!(r.json(&["resume", &interrupted], 3)["phase"], "blocked");

    // Shells complete directories with a slash.
    let slash = Koppa::new();
    let state = format!("{}/", slash.state().display());
    assert!(k
        .run(&["--state", &state, "restore", dest])
        .status
        .success());
    assert_eq!(slash.lines(&["list"], 0), k.lines(&["list"], 0));

    let refused = |source: &str, why: &str| {
        let d = Koppa::new();
        let o = d.run(&["restore", source]);
        let error = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(!o.status.success() && error.contains(why), "{error}");
        assert!(
            !d.state().exists(),
            "a refused restore leaves nothing behind"
        );
    };
    let database = k.dir.path().join("backup/state.sqlite");
    let intact = std::fs::read(&database).unwrap();
    let mut bytes = intact.clone();
    bytes[4096..].iter_mut().step_by(5).for_each(|b| *b ^= 0x33);
    std::fs::write(&database, bytes).unwrap();
    // SQLite words this differently depending on what the damage hits.
    refused(dest, "");
    // Only the check can notice this one: SQLite would open it as a new database.
    std::fs::write(&database, b"").unwrap();
    refused(dest, "schema version 0");
    // A copied state directory whose log still holds the latest work.
    std::fs::write(&database, intact).unwrap();
    std::fs::write(k.dir.path().join("backup/state.sqlite-wal"), "work").unwrap();
    refused(dest, "not a backup");
}

#[test]
fn vault_commands_link_and_search_notes() {
    use std::io::Write;
    let k = Koppa::new();
    let create = |id: &str, body: &str, extra: &[&str]| {
        let mut args = vec!["vault", "create", id, "--title", id];
        args.extend(extra);
        let mut c = k
            .command(&args)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        c.wait().unwrap().success()
    };
    assert!(create("wal", "readers never block", &[]));
    assert!(create(
        "locks",
        "one writer",
        &["--link", "wal", "--scope", "project:x"]
    ));
    assert!(!create("wal", "again", &[]));
    let n = k.json(&["vault", "read", "wal"], 0);
    assert_eq!(
        (&n["body"], &n["backlinks"], &n["source"]),
        (
            &json!("readers never block"),
            &json!(["locks"]),
            &json!("owner")
        )
    );
    assert_eq!(k.json(&["vault", "search", "readers"], 0)["id"], "wal");
    assert!(k
        .lines(&["vault", "search", "readers", "--scope", "project:x"], 0)
        .is_empty());
    assert!(k.run(&["vault", "rebuild"]).status.success());
}

#[test]
fn a_lost_workspace_blocks_until_it_is_back() {
    for point in ["proposed", "verifying"] {
        let k = Koppa::new();
        let f = k.file("s.json", &happy());
        kill(k.park(&["submit", &f], point));
        let id = k.only();
        let (ws, kept) = (k.workspace(&id), k.dir.path().join("kept"));
        std::fs::rename(&ws, &kept).unwrap();
        let t = k.json(&["resume", &id], 3);
        assert_eq!(
            (&t["phase"], &t["reason"]),
            (&json!("blocked"), &json!("workspace_missing")),
            "{point}"
        );
        assert!(!ws.exists(), "never start over with an empty one");
        std::fs::rename(&kept, &ws).unwrap();
        k.json(&["resume", &id], 0);
    }
}

#[test]
fn repeating_a_key_while_the_task_runs_names_the_task() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let worker = k.park(&["submit", &f, "--key", "a"], "before_effect");
    let t = k.json(&["submit", &f, "--key", "a"], 3);
    assert_eq!(
        (t["id"].as_str(), &t["phase"]),
        (Some(k.only().as_str()), &json!("running"))
    );
    kill(worker);
}

/// A provider that never answers, and the number of its processes.
#[cfg(target_os = "linux")]
fn stuck() -> (serde_json::Value, impl Fn() -> usize) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    // A duration no other process uses, to find it by.
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let seconds = format!("{}.{unique}", 1000 + std::process::id());
    let mut s = script(&[]);
    s["provider"] = json!({"kind": "process", "argv": ["sleep", &seconds]});
    let count = move || {
        let processes = std::fs::read_dir("/proc").unwrap().flatten();
        let command = |p: std::fs::DirEntry| std::fs::read(p.path().join("cmdline")).ok();
        let wanted = format!("sleep\0{seconds}\0").into_bytes();
        processes
            .filter_map(command)
            .filter(|c| *c == wanted)
            .count()
    };
    (s, count)
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_and_pause_stop_a_running_provider() {
    for (verb, phase) in [("cancel", "cancelled"), ("pause", "paused")] {
        let k = Koppa::new();
        let (s, running) = stuck();
        let f = k.file("s.json", &s);
        let mut worker = k
            .command(&["submit", &f])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait("the provider", || running() == 1);
        let id = k.only();
        assert_eq!(k.json(&[verb, &id], 0)["phase"], phase);
        if verb == "cancel" {
            assert_eq!(running(), 0, "cancel returned before the provider was gone");
        }
        wait("the provider to stop", || running() == 0);
        assert_eq!(worker.wait().unwrap().code(), Some(3));
        assert_eq!(k.phase(&id), phase);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn limits_of_the_submission_apply_to_the_provider() {
    let k = Koppa::new();
    // Valid JSON even when cut off, so only the truncation itself can fail it.
    let reply = r#"echo '{"version":1,"finish":""}'; printf '%100000s'"#;
    let mut s = script(&[]);
    s["provider"] = json!({"kind": "process", "argv": ["sh", "-c", reply]});
    s["limits"] = json!({"output_bytes": 200000});
    assert_eq!(k.submit("fits", &s, 3)["reason"], "acceptance_unmet");
    s["limits"] = json!({"output_bytes": 1000});
    assert_eq!(k.submit("cut", &s, 3)["reason"], "provider_unavailable");
    s["provider"] = json!({"kind": "process", "argv": ["sleep", "30"]});
    s["limits"] = json!({"command_seconds": 1});
    let start = std::time::Instant::now();
    assert_eq!(k.submit("slow", &s, 3)["reason"], "provider_unavailable");
    assert!(start.elapsed().as_secs() < 15);
}

#[test]
fn cancel_after_a_crash_in_a_write_leaves_nothing_behind() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    kill(k.park(&["submit", &f], "before_rename"));
    let id = k.only();
    assert_eq!(k.json(&["cancel", &id], 0)["phase"], "cancelled");
    assert_eq!(
        k.json(&["inspect", &id], 0)["effects"][0]["status"],
        "abandoned"
    );
    assert_eq!(std::fs::read_dir(k.workspace(&id)).unwrap().count(), 0);
}

#[test]
fn resume_waits_for_a_worker_that_was_told_to_stop() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let t = k.json(&["submit", &f, "--queue"], 0);
    let id = t["id"].as_str().unwrap();
    k.json(&["pause", id], 0);
    let lock = std::fs::File::create(k.state().join("locks").join(id)).unwrap();
    lock.lock().unwrap();
    // Asked twice: one of them resumes, the other is then outdated.
    let resume = || {
        k.command(&["resume", id])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut both = [resume(), resume()];
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(k.phase(id), "paused");
    drop(lock);
    for r in &mut both {
        r.wait().unwrap();
    }
    assert_eq!(k.phase(id), "succeeded");
    assert_eq!(k.kinds(id).iter().filter(|e| *e == "resume").count(), 1);
}

#[test]
fn crash_of_a_scheduled_run_is_picked_up_by_the_next_call() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let first = [
        "schedule", "nightly", &f, "--every", "3600", "--now", "7200",
    ];
    let worker = k.park(&first, "after_effect");
    // Someone is on it: nothing to do.
    assert_eq!(k.json(&first, 0)["phase"], "running");
    kill(worker);
    let t = k.json(&first, 0);
    assert_eq!(
        (&t["phase"], &t["attempt"]),
        (&json!("succeeded"), &json!(2))
    );
    assert_eq!(
        k.json(&["inspect", &k.only()], 0)["effects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_waiting_resume_does_not_undo_a_later_pause() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let t = k.json(&["submit", &f, "--queue"], 0);
    let id = t["id"].as_str().unwrap();
    k.json(&["pause", id], 0);
    let lock = std::fs::File::create(k.state().join("locks").join(id)).unwrap();
    lock.lock().unwrap();
    let late = k
        .command(&["resume", id])
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    // Meanwhile the task runs and is paused once more.
    let sql = "UPDATE tasks SET attempt = attempt + 1";
    let db = k.state().join("state.sqlite");
    assert!(std::process::Command::new("sqlite3")
        .args(["-cmd", ".timeout 10000"])
        .arg(db)
        .arg(sql)
        .status()
        .unwrap()
        .success());
    drop(lock);
    assert_eq!(late.wait_with_output().unwrap().status.code(), Some(3));
    assert_eq!(k.phase(id), "paused");
}

#[cfg(target_os = "linux")]
#[test]
fn telemetry_calls_an_absurd_cost_unavailable() {
    let k = Koppa::new();
    let reply = json!({"version": 1, "finish": "x", "usage": {"input_tokens": i64::MAX, "output_tokens": 0}});
    let script = format!("cat > /dev/null; echo '{reply}'");
    let mut s = happy();
    s["provider"] = json!({"kind": "process", "argv": ["sh", "-c", script]});
    s["pricing"] = json!({"input": u32::MAX, "output": 1});
    let t = k.submit("a", &s, 3);
    let v = k.json(&["inspect", t["id"].as_str().unwrap()], 0);
    let step = &v["steps"][0];
    assert_eq!(step["token_source"], "reported", "{step}");
    assert_eq!(step["cost_source"], "unavailable", "{step}");
    assert!(step["cost_microusd"].is_null(), "{step}");
}

/// `koppa list | head` and the like: no panic, and a task runs to its end.
#[test]
fn closed_output_pipes_are_harmless() {
    use std::process::Stdio;
    let k = Koppa::new();
    let f = k.file("s.json", &script(&[write("artifact.txt", "ok"), finish()]));
    let bad = k.file("bad.json", &script(&[finish()]));
    let closed = |args: &[&str]| {
        let mut c = k.command(args);
        let mut child = c
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Nobody reads from the start.
        drop((child.stdout.take(), child.stderr.take()));
        child.wait().unwrap().code()
    };
    assert_eq!(closed(&["submit", &f, "--key", "a"]), Some(0));
    assert_eq!(closed(&["submit", &bad, "--key", "b"]), Some(3));
    let id = k.lines(&["list"], 0)[0]["id"].as_str().unwrap().to_string();
    for args in [
        &["list"][..],
        &["list", "--json"],
        &["inspect", &id],
        &["inspect", &id, "--json"],
        &["events", &id],
        &["skill", "list"],
    ] {
        assert_eq!(closed(args), Some(0), "{args:?}");
    }
    assert_eq!(closed(&["inspect", "t-none"]), Some(1));
    // A full disk is not a closed pipe.
    let full = std::fs::File::options().write(true).open("/dev/full");
    if let Ok(full) = full {
        let status = k.command(&["list"]).stdout(full).status().unwrap();
        assert_eq!(status.code(), Some(1));
    }
}
