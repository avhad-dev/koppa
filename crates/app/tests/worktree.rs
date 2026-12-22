//! Tasks on a Git repository through the real binary: worktrees, skills,
//! diff, cleanup and telemetry.
#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]
mod common;
use common::*;
use serde_json::{json, Value};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const NOTE: &str = "hello from the worktree\n";

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        // Only Koppa's own calls are under test.
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "hook.planted.enabled=false"])
        // Otherwise it goes on in the background after some commands.
        .args(["-c", "maintenance.auto=false"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "{args:?}: {o:?}");
    String::from_utf8(o.stdout).unwrap()
}

/// A checkout with one commit, an uncommitted edit and hooks that must not run.
fn project(k: &Koppa) -> PathBuf {
    let repo = k.dir.path().join("project");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("GREETING"), "hello from the world\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "*.log\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    std::fs::write(repo.join("GREETING"), "uncommitted\n").unwrap();
    let ran = k.dir.path().join("hook-ran");
    for name in [
        "post-checkout",
        "reference-transaction",
        "post-index-change",
    ] {
        let hook = repo.join(".git/hooks").join(name);
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", ran.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Configuration can define hooks too, and these ignore `core.hooksPath`.
    // It succeeds where it cannot reach the marker, as in the sandbox.
    let command = format!("cat > /dev/null; touch '{}' || true #", ran.display());
    git(&repo, &["config", "hook.planted.command", &command]);
    for event in [
        "reference-transaction",
        "post-checkout",
        "post-index-change",
    ] {
        git(&repo, &["config", "--add", "hook.planted.event", event]);
    }
    repo.canonicalize().unwrap()
}

/// Everything about the primary checkout a task could disturb.
fn primary(k: &Koppa, repo: &Path) -> [String; 5] {
    assert!(!k.dir.path().join("hook-ran").exists(), "a hook ran");
    [
        std::fs::read_to_string(repo.join("GREETING")).unwrap(),
        git(repo, &["status", "--porcelain", "--ignored"]),
        git(repo, &["rev-parse", "HEAD"]),
        git(repo, &["for-each-ref"]),
        git(repo, &["config", "--local", "--list"]),
    ]
}

fn install(k: &Koppa) {
    let o = k.run(&["skill", "add", &repo("tests/skills/release-note.md")]);
    assert!(o.status.success(), "{o:?}");
}

fn task(repo: &Path, provider: Value) -> Value {
    json!({"version": 1, "objective": "write the release note",
           "acceptance": [format!("file:NOTE:equals:{NOTE}"), "file:GREETING:equals:hello from the world\n"],
           "provider": provider, "repo": repo, "skills": ["release-note"]})
}

fn scripted(repo: &Path, steps: &[Value]) -> Value {
    json!({"version": 1, "objective": "x", "acceptance": ["file:GREETING:equals:hello from the world\n"],
           "provider": {"kind": "script", "steps": steps}, "repo": repo})
}

fn sh(script: &str) -> Value {
    call(json!({"tool": "run_command", "argv": ["sh", "-c", script]}))
}

fn id(t: &Value) -> String {
    t["id"].as_str().unwrap().into()
}

#[test]
fn acceptance_skill_command_and_diff_in_a_worktree() {
    // The same harness and skill, with the provider inside and outside the process.
    let process = json!({"kind": "process", "argv": [repo("tests/providers/skill.py")]});
    for (provider, source) in [
        (json!({"kind": "skill"}), "estimated"),
        (process, "reported"),
    ] {
        let k = Koppa::new();
        install(&k);
        let repo = project(&k);
        let before = primary(&k, &repo);
        let mut s = task(&repo, provider);
        if source == "estimated" {
            s["pricing"] = json!({"input": 3000000, "output": 15000000});
        }
        let t = k.submit("a", &s, 0);
        let id = id(&t);
        let ws = k.workspace(&id);
        assert_eq!(std::fs::read_to_string(ws.join("NOTE")).unwrap(), NOTE);
        assert_eq!(primary(&k, &repo), before);
        assert!(!repo.join("NOTE").exists());

        let patch = k.run(&["diff", &id]).stdout;
        let text = String::from_utf8(patch.clone()).unwrap();
        assert!(text.contains("+hello from the worktree") && !text.contains("GREETING"));
        std::fs::write(k.dir.path().join("p"), &patch).unwrap();
        git(&repo, &["apply", "--check", "../p"]);

        let v = k.json(&["inspect", &id], 0);
        assert_eq!(v["worktree"]["state"], "ready");
        assert_eq!(v["worktree"]["repo"], repo.to_str().unwrap());
        assert_eq!(v["skills"], json!(["release-note"]));
        let steps = v["steps"].as_array().unwrap();
        let kinds: Vec<_> = steps.iter().map(|s| s["kind"].as_str().unwrap()).collect();
        let p = "provider";
        assert_eq!(kinds, [p, "tool", p, "tool", p, "tool", p, "verify"]);
        for s in steps {
            let provider = s["kind"] == p;
            let wanted = if provider { source } else { "unavailable" };
            assert_eq!(s["token_source"], wanted, "{s}");
            assert_eq!(s["cost_source"], wanted, "{s}");
            assert_eq!(s["input_tokens"].is_null(), !provider, "{s}");
            assert_eq!(s["cost_microusd"].is_null(), !provider, "{s}");
        }
        let telemetry = v["steps"].to_string();
        for content in ["hello", "GREETING", "s/world", "permissions"] {
            assert!(!telemetry.contains(content), "{content} in telemetry");
        }
        let o = String::from_utf8(k.run(&["inspect", &id]).stdout).unwrap();
        assert!(o.contains(&format!("({source})")) && o.contains("worktree   ready"));
    }
}

#[test]
fn crash_recovery_reuses_the_same_worktree() {
    for (point, code) in [("provisioned", 0), ("proposed", 0), ("after_effect", 0)] {
        let k = Koppa::new();
        let repo = project(&k);
        let steps = [write("artifact.txt", "ok"), finish()];
        let f = k.file("s.json", &scripted(&repo, &steps));
        kill(k.park(&["submit", &f], point));
        let id = k.only();
        let v = k.json(&["inspect", &id], 0);
        let (ws, base) = (k.workspace(&id), v["worktree"]["base"].clone());
        let inode = ws.metadata().unwrap().ino();
        // The task keeps its base even if the owner moves on.
        git(&repo, &["commit", "-qam", "later"]);
        let before = primary(&k, &repo);
        let t = k.json(&["resume", &id], code);
        assert_eq!(t["attempt"], 2, "{point}");
        let v = k.json(&["inspect", &id], 0);
        assert_eq!(
            (&v["worktree"]["base"], &v["worktree"]["state"]),
            (&base, &json!("ready"))
        );
        assert_eq!(k.workspace(&id), ws);
        assert_eq!(
            git(&ws, &["rev-parse", "HEAD"]).trim(),
            base.as_str().unwrap()
        );
        assert_eq!(v["effects"].as_array().unwrap().len(), 1, "{point}");
        if point != "provisioned" {
            assert_eq!(ws.metadata().unwrap().ino(), inode, "{point}: recreated");
        }
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2);
        assert_eq!(primary(&k, &repo), before);
        let all = std::fs::read_dir(k.state().join("workspaces")).unwrap();
        assert_eq!(all.count(), 1, "{point}: something was left over");
    }
}

/// All of a directory except the file that says where the worktree is.
fn everything(dir: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    let (mut all, mut dirs) = (std::collections::BTreeMap::new(), vec![dir.to_path_buf()]);
    while let Some(d) = dirs.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path != dir.join("gitdir") {
                all.insert(
                    path.strip_prefix(dir).unwrap().into(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    all
}

/// Between a crash and the next attempt the owner can use the new worktree.
/// Whatever they do there, recovery keeps it, still as a working worktree.
#[test]
fn crash_recovery_keeps_what_the_owner_did() {
    let mine = ["commit", "-q", "--allow-empty", "-m", "mine"];
    type Step<'a> = (&'a str, &'a dyn Fn(&Path));
    let steps: [Step; 9] = [
        ("file", &|ws| {
            std::fs::write(ws.join("mine"), "precious").unwrap();
        }),
        ("commit in the log", &|ws| {
            git(ws, &mine);
            git(ws, &["checkout", "-q", "HEAD~1"]);
        }),
        ("unborn branch", &|ws| {
            git(ws, &mine);
            git(ws, &["checkout", "-q", "HEAD~1"]);
            git(ws, &["checkout", "-q", "--orphan", "new"]);
        }),
        ("own reference", &|ws| {
            let commit = git(ws, &["commit-tree", "-p", "HEAD", "-m", "x", "HEAD:"]);
            git(ws, &["update-ref", "refs/worktree/mine", commit.trim()]);
        }),
        ("staged", &|ws| {
            std::fs::write(ws.join("mine"), "precious").unwrap();
            git(ws, &["add", "mine"]);
            std::fs::remove_file(ws.join("mine")).unwrap();
        }),
        ("bisect", &|ws| {
            git(ws, &["bisect", "start"]);
        }),
        ("patch that does not apply", &|ws| {
            let patch = ws.join("p");
            let text = "From a Mon Sep 17 00:00:00 2001\nFrom: a <a@b.invalid>\n\
                Date: Tue, 1 Dec 2026 00:00:00 +0000\nSubject: [PATCH] precious\n\n---\n\
                diff --git a/GREETING b/GREETING\n--- a/GREETING\n+++ b/GREETING\n\
                @@ -1 +1 @@\n-other\n+precious\n";
            std::fs::write(&patch, text).unwrap();
            let o = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .arg("-C")
                .arg(ws)
                .args(["am", "p"])
                .output()
                .unwrap();
            assert!(!o.status.success(), "{o:?}");
            std::fs::remove_file(patch).unwrap();
        }),
        ("lock", &|ws| {
            git(ws, &["worktree", "lock", "."]);
        }),
        ("commit, files gone", &|ws| {
            git(ws, &mine);
            std::fs::remove_dir_all(ws).unwrap();
        }),
    ];
    for (what, step) in steps {
        let k = Koppa::new();
        let repo = project(&k);
        std::fs::remove_dir_all(repo.join(".git/hooks")).unwrap();
        let f = k.file("s.json", &scripted(&repo, &[finish()]));
        kill(k.park(&["submit", &f], "provisioned"));
        let id = k.only();
        let ws = k.workspace(&id);
        step(&ws);
        let records = repo.join(".git/worktrees").join(&id);
        let before = everything(&records);
        let o = k.run(&["resume", &id]);
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(o.status.success(), "{what}: {said}");
        let aside = PathBuf::from(format!("{}.left0", ws.display()));
        assert!(said.contains(aside.to_str().unwrap()), "{what}: {said}");
        assert!(everything(&records) == before, "{what}: records changed");
        assert!(!ws.join("mine").exists() && ws.join("GREETING").exists());
        // Git takes both for worktrees, and housekeeping keeps them.
        git(&repo, &["worktree", "prune", "--expire=now"]);
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 3);
        let dir = git(&aside, &["rev-parse", "--absolute-git-dir"]);
        assert_eq!(Path::new(dir.trim()), records, "{what}");
        assert_eq!(aside.join("mine").exists(), what == "file");
        assert_eq!(k.run(&["cleanup", &id]).status.code(), Some(1), "{what}");
        assert!(aside.exists() && ws.exists() && records.exists());
        let o = k.run(&["cleanup", &id, "--discard"]);
        assert!(o.status.success(), "{what}: {o:?}");
        assert!(!aside.exists() && !ws.exists());
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    }
}

/// Not a submodule, but Git's records of it hold a path into this one.
#[test]
fn crash_recovery_does_not_move_nested_worktrees() {
    let k = Koppa::new();
    let repo = project(&k);
    let f = k.file("s.json", &scripted(&repo, &[finish()]));
    kill(k.park(&["submit", &f], "provisioned"));
    let id = k.only();
    let ws = k.workspace(&id);
    let nested = ws.join("a/nested");
    let add = ["worktree", "add", "-q", "--detach"];
    git(&ws, &[&add[..], &[nested.to_str().unwrap()]].concat());
    let list = git(&repo, &["worktree", "list"]);
    let o = k.run(&["resume", &id]);
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert_eq!(o.status.code(), Some(3), "{said}");
    assert!(said.contains("another worktree"), "{said}");
    assert_eq!(git(&repo, &["worktree", "list"]), list);
    // It could be anywhere that Koppa cannot look.
    let mode = |m| {
        let dir = std::fs::Permissions::from_mode(m);
        std::fs::set_permissions(ws.join("a"), dir).unwrap();
    };
    mode(0o000);
    let o = k.run(&["resume", &id]);
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    mode(0o755);
    assert!(said.contains("cannot be read"), "{said}");
    assert!(nested.exists() && !Path::new(&format!("{}.left0", ws.display())).exists());
    // Following the advice helps.
    git(
        &repo,
        &["worktree", "remove", "--force", nested.to_str().unwrap()],
    );
    k.json(&["resume", &id], 0);
}

/// The worktree outside leads into the repository, and would lose it.
#[test]
fn crash_recovery_does_not_move_repositories_with_worktrees() {
    for (bare, relative) in [(false, false), (true, false), (false, true)] {
        let k = Koppa::new();
        let repo = project(&k);
        let f = k.file("s.json", &scripted(&repo, &[finish()]));
        kill(k.park(&["submit", &f], "provisioned"));
        let id = k.only();
        let ws = k.workspace(&id);
        let (inner, outside) = (ws.join("a/inner"), k.dir.path().join("outside"));
        let kind: &[&str] = if bare { &["--bare"] } else { &[] };
        let clone = [&["clone", "-q"], kind, &[".", inner.to_str().unwrap()]].concat();
        git(&repo, &clone);
        let config = format!("worktree.useRelativePaths={relative}");
        let add = [
            "-c",
            &config,
            "worktree",
            "add",
            "-q",
            "--detach",
            outside.to_str().unwrap(),
        ];
        git(&inner, &add);
        let o = k.run(&["resume", &id]);
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        assert_eq!(o.status.code(), Some(3), "{said}");
        let named = format!("{} is a repository with worktrees", inner.display());
        assert!(said.contains(&named), "{said}");
        git(&outside, &["status"]);
        // Following the advice helps.
        let elsewhere = k.dir.path().join("b/elsewhere");
        std::fs::create_dir(k.dir.path().join("b")).unwrap();
        std::fs::rename(&inner, &elsewhere).unwrap();
        git(
            &elsewhere,
            &["worktree", "repair", outside.to_str().unwrap()],
        );
        git(&outside, &["status"]);
        k.json(&["resume", &id], 0);
        git(&outside, &["status"]);
    }
}

/// The old worktree moves before the new one is made, which can fail.
#[test]
fn crash_recovery_says_where_the_old_worktree_is_even_if_it_fails() {
    let k = Koppa::new();
    let repo = project(&k);
    let f = k.file("s.json", &scripted(&repo, &[finish()]));
    kill(k.park(&["submit", &f], "provisioned"));
    let id = k.only();
    let ws = k.workspace(&id);
    std::fs::write(ws.join("mine"), "precious").unwrap();
    let mut c = k.command(&["resume", &id]);
    let o = c.env("KOPPA_BWRAP", "/nonexistent/bwrap").output().unwrap();
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert_eq!(o.status.code(), Some(3), "{said}");
    let aside = PathBuf::from(format!("{}.left0", ws.display()));
    assert!(aside.join("mine").exists() && said.contains(aside.to_str().unwrap()));
    k.json(&["resume", &id], 0);
    assert!(aside.join("mine").exists());
}

/// Killed after the records were led to the new place, before the files moved.
#[test]
fn crash_in_the_middle_of_a_move_leaves_nothing_behind() {
    for work in [false, true] {
        let k = Koppa::new();
        let repo = project(&k);
        let f = k.file("s.json", &scripted(&repo, &[finish()]));
        kill(k.park(&["submit", &f], "provisioned"));
        let id = k.only();
        let ws = k.workspace(&id);
        if work {
            git(&ws, &["commit", "-q", "--allow-empty", "-m", "mine"]);
        }
        let records = repo.join(".git/worktrees").join(&id);
        let moved = format!("{}.left0/.git\n", ws.display());
        std::fs::write(records.join("gitdir"), moved).unwrap();
        // Even without the files, the records are not forgotten.
        k.run(&["cancel", &id]);
        std::fs::remove_dir_all(&ws).unwrap();
        assert_eq!(k.run(&["cleanup", &id]).status.code(), Some(1));
        assert!(records.exists());
        assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
        assert!(!records.exists(), "a stale record");
    }
}

#[test]
fn cleanup_removes_whatever_took_the_place_of_a_worktree() {
    let k = Koppa::new();
    let repo = project(&k);
    let kept = k.dir.path().join("kept");
    std::fs::create_dir(&kept).unwrap();
    std::fs::write(kept.join("f"), "x").unwrap();
    let nowhere = k.dir.path().join("nowhere");
    let plain = script(&[write("artifact.txt", "ok"), finish()]);
    let git_task = scripted(&repo, &[finish()]);
    let cases = [None, Some(&kept), Some(&nowhere)];
    let cases = cases.iter().flat_map(|c| [(c, &plain), (c, &git_task)]);
    for (i, (link, task)) in cases.enumerate() {
        let id = id(&k.submit(&i.to_string(), task, 0));
        let ws = k.workspace(&id);
        std::fs::remove_dir_all(&ws).unwrap();
        match link {
            Some(target) => std::os::unix::fs::symlink(target, &ws).unwrap(),
            None => std::fs::write(&ws, "mine").unwrap(),
        }
        assert_eq!(k.run(&["cleanup", &id]).status.code(), Some(1));
        assert!(ws.symlink_metadata().is_ok());
        let o = k.run(&["cleanup", &id, "--discard"]);
        assert!(o.status.success(), "{o:?}");
        assert!(ws.symlink_metadata().is_err() && kept.join("f").exists());
    }
}

/// Git refuses to move these, so neither does Koppa.
#[test]
fn crash_recovery_does_not_touch_submodules() {
    let k = Koppa::new();
    let sub = k.dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "sub"]);
    let repo = project(&k);
    let file = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
    let add = ["add", sub.to_str().unwrap(), "lib"];
    git(&repo, &[&file[..], &add].concat());
    git(&repo, &["commit", "-qm", "lib"]);
    let f = k.file("s.json", &scripted(&repo, &[finish()]));
    kill(k.park(&["submit", &f], "provisioned"));
    let id = k.only();
    let ws = k.workspace(&id);
    git(&ws, &[&file[..], &["update", "--init"]].concat());
    let mine = ["commit", "-q", "--allow-empty", "-m", "mine"];
    git(&ws.join("lib"), &mine);
    let records = repo.join(".git/worktrees").join(&id);
    let before = everything(&records);
    let t = k.json(&["resume", &id], 3);
    assert_eq!(t["reason"], "worktree_unavailable");
    let after = everything(&records);
    let mut paths: Vec<_> = before.keys().chain(after.keys()).collect();
    paths.retain(|p| before.get(*p) != after.get(*p));
    assert!(paths.is_empty(), "changed: {paths:?}");
    assert!(ws.join("lib/.git").exists());
    // Git keeps the submodule's repository, and with it the commit.
    git(&ws, &[&file[..], &["deinit", "-f", "lib"]].concat());
    let o = k.run(&["resume", &id]);
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(records.join("modules/lib").exists() && ws.exists());
    // The message says how to go on, and that works.
    assert!(said.contains("has submodules"), "{said}");
    assert!(said.contains("cancel the task"), "{said}");
    k.run(&["cancel", &id]);
    assert_eq!(k.run(&["cleanup", &id]).status.code(), Some(1));
    assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
    assert!(!records.exists() && !ws.exists());
}

/// The one rule, in every state: without `--discard`, cleanup deletes nothing
/// that the owner added, and nothing that it cannot check.
fn cleanup_table(state: &str) {
    let mode = |p: &Path, m| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    };
    for reach in ["present", "away", "unreadable"] {
        for work in ["nothing", "file", "commit", "commit, files gone"] {
            let case = format!("{state}, repository {reach}, {work}");
            let k = Koppa::new();
            let repo = project(&k);
            let f = k.file("s.json", &scripted(&repo, &[finish()]));
            if state == "planned" {
                kill(k.park(&["submit", &f], "provisioned"));
                k.run(&["cancel", &k.only()]);
            } else {
                k.json(&["submit", &f], 0);
            }
            let id = k.only();
            let (ws, git_dir) = (k.workspace(&id), repo.join(".git"));
            let records = git_dir.join("worktrees").join(&id);
            if work == "file" {
                std::fs::write(ws.join("mine"), "precious").unwrap();
            }
            if work.starts_with("commit") {
                git(&ws, &["commit", "-q", "--allow-empty", "-m", "mine"]);
            }
            let head = std::fs::read_to_string(records.join("HEAD")).unwrap();
            if work.ends_with("gone") {
                std::fs::remove_dir_all(&ws).unwrap();
            }
            let away = k.dir.path().join("away");
            if state == "removed" {
                // Deleted on request while Git's records were out of reach.
                std::fs::rename(&repo, &away).unwrap();
                assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
                std::fs::rename(&away, &repo).unwrap();
                assert!(records.exists() && !ws.exists(), "{case}");
            }
            assert_eq!(
                k.json(&["inspect", &id], 0)["worktree"]["state"],
                state,
                "{case}"
            );
            match reach {
                "away" => std::fs::rename(&repo, &away).unwrap(),
                "unreadable" => mode(&git_dir, 0o000),
                _ => {}
            }
            let first = k.run(&["cleanup", &id]).status.code();
            let again = k.run(&["cleanup", &id]).status.code();
            match reach {
                "away" => std::fs::rename(&away, &repo).unwrap(),
                "unreadable" => mode(&git_dir, 0o755),
                _ => {}
            }
            assert_eq!(first, again, "{case}");
            let untouched = state == "ready" && work == "nothing";
            let checked = untouched && reach == "present";
            // Nothing is left to do for a removed one, unless Git disagrees.
            let done = state == "removed" && reach != "present";
            assert_eq!(first, Some(i32::from(!checked && !done)), "{case}");
            assert_eq!(records.exists(), !checked, "{case}");

            // Now that it can be checked, only the untouched one goes.
            let o = k.run(&["cleanup", &id]);
            assert_eq!(o.status.success(), untouched, "{case}: {o:?}");
            assert_eq!(records.exists(), !untouched, "{case}");
            if !untouched {
                let now = std::fs::read_to_string(records.join("HEAD")).unwrap();
                assert_eq!(now, head, "{case}");
                let said = String::from_utf8_lossy(&o.stderr).into_owned();
                assert!(said.contains("--discard"), "{case}: {said}");
            }
            if work == "file" && state != "removed" {
                assert!(ws.join("mine").exists(), "{case}");
            }
            assert!(
                k.run(&["cleanup", &id, "--discard"]).status.success(),
                "{case}"
            );
            assert!(!records.exists() && !ws.exists(), "{case}");
            assert!(k.run(&["cleanup", &id]).status.success(), "{case}");
        }
    }
}

#[test]
fn cleanup_deletes_only_what_is_certain_when_ready() {
    cleanup_table("ready");
}

#[test]
fn cleanup_deletes_only_what_is_certain_when_planned() {
    cleanup_table("planned");
}

#[test]
fn cleanup_deletes_only_what_is_certain_when_removed() {
    cleanup_table("removed");
}

/// Files whose records are not where they were, though the repository answers.
#[test]
fn cleanup_keeps_files_that_git_does_not_know() {
    for state in ["ready", "planned"] {
        let k = Koppa::new();
        let repo = project(&k);
        let f = k.file("s.json", &scripted(&repo, &[finish()]));
        if state == "planned" {
            kill(k.park(&["submit", &f], "provisioned"));
            k.run(&["cancel", &k.only()]);
        } else {
            k.json(&["submit", &f], 0);
        }
        let id = k.only();
        // Another clone in its place, say.
        let records = repo.join(".git/worktrees").join(&id);
        let kept = k.dir.path().join("kept");
        std::fs::rename(&records, &kept).unwrap();
        let o = k.run(&["cleanup", &id]);
        assert_eq!(o.status.code(), Some(1), "{state}: {o:?}");
        assert!(k.workspace(&id).join("GREETING").exists(), "{state}");
        assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
        assert!(!k.workspace(&id).exists() && kept.exists());
    }
}

/// Git's own housekeeping rewrites its records, but is nobody's work.
#[test]
fn cleanup_does_not_mind_git_housekeeping() {
    for format in ["files", "reftable"] {
        let k = Koppa::new();
        let repo = project(&k);
        if format != "files" {
            git(&repo, &["refs", "migrate", "--ref-format", format]);
        }
        git(&repo, &["config", "core.splitIndex", "true"]);
        let start = |key: &str| id(&k.submit(key, &scripted(&repo, &[finish()]), 0));
        let (idle, used, twice) = (start("a"), start("b"), start("c"));
        let ws = k.workspace(&idle);
        git(&ws, &["update-index", "--split-index"]);
        git(&ws, &["status"]);
        // Commits, then goes back; only the log knows.
        let other = k.workspace(&used);
        let commit = git(&other, &["commit-tree", "-p", "HEAD", "-m", "x", "HEAD:"]);
        git(&other, &["checkout", "-q", commit.trim()]);
        git(&other, &["checkout", "-q", "HEAD~1"]);
        git(&repo, &["gc", "-q"]);
        git(&repo, &["reflog", "expire", "--all"]);
        git(&repo, &["pack-refs", "--all"]);
        let o = k.run(&["cleanup", &idle]);
        assert!(o.status.success(), "{format}: {o:?}");
        assert_eq!(k.run(&["cleanup", &used]).status.code(), Some(1));
        // References that belong to one worktree only.
        let ws = k.workspace(&twice);
        git(&ws, &["update-ref", "refs/worktree/mine", "HEAD"]);
        assert_eq!(k.run(&["cleanup", &twice]).status.code(), Some(1));
        git(&ws, &["update-ref", "-d", "refs/worktree/mine"]);
        // Two sets of records that claim the same worktree.
        let records = repo.join(".git/worktrees");
        let copy = Command::new("cp")
            .arg("-r")
            .args([records.join(&twice), records.join("copy")])
            .status();
        assert!(copy.unwrap().success());
        let o = k.run(&["cleanup", &twice]);
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        assert!(said.contains("several records"), "{format}: {said}");
        assert!(records.join("copy").exists() && records.join(&twice).exists());
    }
}

#[test]
fn crash_in_a_worktree_command_blocks_without_losing_work() {
    let k = Koppa::new();
    let repo = project(&k);
    let steps = [sh("echo ran >> runs"), finish()];
    let f = k.file("s.json", &scripted(&repo, &steps));
    kill(k.park(&["submit", &f], "after_effect"));
    let id = k.only();
    let t = k.json(&["resume", &id], 3);
    assert_eq!(
        (&t["phase"], &t["reason"]),
        (&json!("blocked"), &json!("effect_unknown"))
    );
    // Not ended, so its work cannot be deleted, not even on request.
    let o = k.run(&["cleanup", &id, "--discard"]);
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    k.json(&["resolve", &id, "applied"], 0);
    let runs = std::fs::read_to_string(k.workspace(&id).join("runs")).unwrap();
    assert_eq!(runs, "ran\n");
}

#[test]
fn a_lost_worktree_blocks_instead_of_starting_over() {
    let k = Koppa::new();
    let repo = project(&k);
    let steps = [write("artifact.txt", "ok"), finish()];
    let f = k.file("s.json", &scripted(&repo, &steps));
    kill(k.park(&["submit", &f], "verifying"));
    let id = k.only();
    let ws = k.workspace(&id);
    let kept = k.dir.path().join("elsewhere");
    std::fs::rename(&ws, &kept).unwrap();
    let t = k.json(&["resume", &id], 3);
    assert_eq!(t["reason"], "workspace_missing");
    assert!(!ws.exists());
    std::fs::rename(&kept, &ws).unwrap();
    k.json(&["resume", &id], 0);
}

#[test]
fn security_independent_tasks_cannot_reach_each_other() {
    let k = Koppa::new();
    let repo = project(&k);
    let quiet = scripted(&repo, &[write("mine", "a"), finish()]);
    let first = id(&k.submit("first", &quiet, 0));
    let other = k.workspace(&first);
    let attack = [
        sh(&format!(
            "echo x > {0}/stolen; echo x > ../{first}/stolen; ls {1} {0}; touch own",
            other.display(),
            repo.display()
        )),
        write("../stolen", "x"),
        write(".git", "gitdir: /tmp/evil"),
        sh("rm .git; echo gitdir: /tmp/evil > .git"),
        finish(),
    ];
    let before = primary(&k, &repo);
    // Two at once, on one repository.
    let (f, g) = (
        k.file("second.json", &scripted(&repo, &attack)),
        k.file("third.json", &quiet),
    );
    let mut third = k.command(&["submit", &g]).spawn().unwrap();
    let second = id(&k.json(&["submit", &f], 0));
    assert!(third.wait().unwrap().success());
    assert_eq!(k.json(&["inspect", &second], 0)["denied"], 2);
    let ws = k.workspace(&second);
    assert!(ws.join("own").exists() && !ws.join("mine").exists());
    assert!(std::fs::read_to_string(ws.join(".git"))
        .unwrap()
        .contains("project/.git"));
    assert!(!other.join("stolen").exists() && !other.join("own").exists());
    assert_eq!(primary(&k, &repo), before);
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 4);
}

#[test]
fn cleanup_needs_consent_to_lose_anything() {
    for (path, ignored) in [("new.txt", false), ("only.log", true)] {
        let k = Koppa::new();
        let repo = project(&k);
        let id = id(&k.submit("a", &scripted(&repo, &[write(path, "x"), finish()]), 0));
        let ws = k.workspace(&id);
        assert_eq!(k.run(&["diff", &id]).stdout.is_empty(), ignored);
        assert!(!k.run(&["diff", &id, "--ignored"]).stdout.is_empty());
        let o = k.run(&["cleanup", &id]);
        assert_eq!(o.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&o.stderr).contains("--discard"));
        assert!(ws.join(path).exists());
        assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
        assert!(!ws.exists());
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
        let v = k.json(&["inspect", &id], 0);
        assert_eq!(v["worktree"]["state"], "removed");
        assert_eq!(v["effects"].as_array().unwrap().len(), 1);
        assert_eq!(k.run(&["diff", &id]).status.code(), Some(1));
        // Repeating it is harmless.
        assert!(k.run(&["cleanup", &id]).status.success());
    }
    // Read-only directories, and a symlink that must not be followed.
    let k = Koppa::new();
    let repo = project(&k);
    let locked = sh("mkdir -p a/b && touch a/b/c && ln -s ../GREETING a/b/link && chmod 500 a/b a");
    let id2 = id(&k.submit("a", &scripted(&repo, &[locked, finish()]), 0));
    let o = k.run(&["cleanup", &id2, "--discard"]);
    assert!(o.status.success(), "{o:?}");
    assert!(!k.workspace(&id2).exists());
    // Records that hold relative paths.
    git(&repo, &["config", "core.repositoryFormatVersion", "1"]);
    git(&repo, &["config", "extensions.relativeWorktrees", "true"]);
    git(&repo, &["config", "worktree.useRelativePaths", "true"]);
    let relative = id(&k.submit("r", &scripted(&repo, &[finish()]), 0));
    let pointer = std::fs::read_to_string(k.workspace(&relative).join(".git")).unwrap();
    assert!(pointer.starts_with("gitdir: ../"), "{pointer}");
    assert!(k.run(&["cleanup", &relative]).status.success());
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    // Locked by the owner, which Git respects as well.
    let locked = id(&k.submit("b", &scripted(&repo, &[finish()]), 0));
    let ws = k.workspace(&locked);
    git(&repo, &["worktree", "lock", ws.to_str().unwrap()]);
    assert_eq!(k.run(&["cleanup", &locked]).status.code(), Some(1));
    assert!(k.run(&["cleanup", &locked, "--discard"]).status.success());
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    // Something else has taken the repository's place.
    let replaced = id(&k.submit("c", &scripted(&repo, &[finish()]), 0));
    std::fs::rename(&repo, k.dir.path().join("moved")).unwrap();
    std::fs::create_dir(&repo).unwrap();
    // Git's records went with it, so nobody can tell what is in them.
    assert_eq!(k.run(&["cleanup", &replaced]).status.code(), Some(1));
    assert!(k.run(&["cleanup", &replaced, "--discard"]).status.success());
    assert!(!k.workspace(&replaced).exists());
    // The owner deleted the repository first.
    let k = Koppa::new();
    let repo = project(&k);
    let gone = id(&k.submit("a", &scripted(&repo, &[finish()]), 0));
    std::fs::remove_dir_all(&repo).unwrap();
    assert!(k.run(&["cleanup", &gone, "--discard"]).status.success());
    assert!(!k.workspace(&gone).exists());
    // Nothing to lose, nothing to ask.
    let k = Koppa::new();
    let repo = project(&k);
    let id = id(&k.submit("a", &scripted(&repo, &[finish()]), 0));
    assert!(k.run(&["cleanup", &id]).status.success());
    assert!(!k.workspace(&id).exists());
}

/// Each of these once looked unchanged to Git, or still does.
#[test]
fn cleanup_and_diff_do_not_trust_gits_view_of_changes() {
    let k = Koppa::new();
    let sub = k.dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "sub"]);
    let repo = project(&k);
    std::fs::write(repo.join(".gitattributes"), "*.txt text=auto\n").unwrap();
    std::fs::write(repo.join("version"), "1.2.3\n").unwrap();
    std::fs::write(repo.join("lines.txt"), "a\nb\n").unwrap();
    git(&repo, &["add", ".gitattributes", "version", "lines.txt"]);
    let sub = sub.to_str().unwrap();
    let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    git(&repo, &[&add[..], &[sub, "lib"]].concat());
    git(
        &repo,
        &[
            "commit",
            "-qm",
            "more",
            "--",
            ".gitattributes",
            "version",
            "lines.txt",
            "lib",
            ".gitmodules",
        ],
    );
    // Settings that make patches unusable or hide files.
    for (key, value) in [
        ("diff.noprefix", "true"),
        ("diff.context", "0"),
        ("core.fileMode", "false"),
        ("add.ignoreErrors", "true"),
    ] {
        git(&repo, &["config", key, value]);
    }
    let before = primary(&k, &repo);
    for (i, (script, in_patch)) in [
        // Same size, same file, within the second of the checkout.
        ("printf '1.2.4\\n' > version", "+1.2.4"),
        ("echo precious > lib/new", "+precious"),
        ("chmod +x version", "new mode 100755"),
        ("rm -r lib", "deleted file mode 160000"),
        // Git has no way to record these.
        ("printf 'a\\r\\nb\\r\\n' > lines.txt", ""),
        ("mkdir -p a/.git && echo precious > a/.git/f", ""),
        ("mkdir empty", ""),
    ]
    .into_iter()
    .enumerate()
    {
        let steps = [sh(script), finish()];
        let id = id(&k.submit(&i.to_string(), &scripted(&repo, &steps), 0));
        // Past the second in which Git itself would still be careful.
        if i == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        let o = k.run(&["diff", &id]);
        let (patch, said) = (o.stdout, String::from_utf8_lossy(&o.stderr).into_owned());
        assert!(o.status.success(), "{script}: {said}");
        let shown = String::from_utf8_lossy(&patch).into_owned();
        assert!(shown.contains(in_patch), "{script}: {shown}");
        assert_eq!(shown.is_empty(), in_patch.is_empty(), "{script}: {shown}");
        assert_eq!(
            said.contains("files changed"),
            in_patch.is_empty(),
            "{said}"
        );
        if !in_patch.is_empty() && !script.contains("rm ") {
            let f = k.dir.path().join("patch");
            std::fs::write(&f, &patch).unwrap();
            git(&repo, &["apply", "--check", f.to_str().unwrap()]);
        }
        let kept = k.run(&["cleanup", &id]);
        assert_eq!(kept.status.code(), Some(1), "{script}: work was deleted");
        assert!(k.workspace(&id).exists());
        assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
    }
    assert_eq!(primary(&k, &repo), before);
}

#[test]
fn diff_says_what_it_leaves_out() {
    let k = Koppa::new();
    let repo = project(&k);
    let steps = [
        sh("echo x > shown; mkdir -p shut n/.git; echo x > shut/f; chmod 000 shut; mkfifo pipe"),
        sh("echo x > n/.git/f; touch a.log; mkfifo \"$(printf 'esc\\033[2J\\nkoppa: fine')\""),
        call(json!({"tool": "git_diff"})),
        sh("mkdir z; for i in $(seq 30); do mkfifo z/$i; done"),
        finish(),
    ];
    let id = id(&k.submit("a", &scripted(&repo, &steps), 0));
    let o = k.run(&["diff", &id]);
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert!(o.status.success(), "{said}");
    let patch = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        patch.contains("shown") && !patch.contains("shut"),
        "{patch}"
    );
    for left_out in [
        "\"shut\"",
        "\"pipe\"",
        "\"n/.git\"",
        "ignored files",
        "\"esc\\u{1b}[2J\\nkoppa: fine\"",
    ] {
        assert!(said.contains(left_out), "{left_out}: {said}");
    }
    assert!(said.contains(" more are left out") && said.lines().count() < 25);
    // The task's own view says the same.
    let dump = Command::new("sqlite3")
        .arg(k.state().join("state.sqlite"))
        .arg(".dump")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&dump.stdout).contains("pipe\\\" is left out"));
    // What cannot be read is not taken for unchanged.
    assert_eq!(k.run(&["cleanup", &id]).status.code(), Some(1));
    assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
}

#[test]
fn cleanup_keeps_commits_and_reports_real_failures() {
    let k = Koppa::new();
    let repo = project(&k);
    let start = |key: &str| id(&k.submit(key, &scripted(&repo, &[finish()]), 0));
    // The owner committed in the worktree; its files look like the base again.
    let committed = start("a");
    let ws = k.workspace(&committed);
    git(&ws, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    assert_eq!(k.run(&["cleanup", &committed]).status.code(), Some(1));
    assert!(ws.exists());

    // Going back leaves the commit in the log only.
    git(&ws, &["checkout", "-q", "HEAD~1"]);
    assert_eq!(k.run(&["cleanup", &committed]).status.code(), Some(1));
    assert!(ws.exists());

    let failing = start("b");
    let records = repo.join(".git/worktrees");
    let mode = |m| std::fs::set_permissions(&records, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    assert_eq!(k.run(&["cleanup", &failing]).status.code(), Some(1));
    assert_eq!(
        k.json(&["inspect", &failing], 0)["worktree"]["state"],
        "ready"
    );
    mode(0o700);
    assert!(k.run(&["cleanup", &failing]).status.success());
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2);
}

/// Work that the files do not show, because only Git's records hold it.
#[test]
fn cleanup_keeps_work_that_only_git_knows_about() {
    let k = Koppa::new();
    let sub = k.dir.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    git(&sub, &["init", "-q"]);
    git(&sub, &["commit", "-q", "--allow-empty", "-m", "sub"]);
    let repo = project(&k);
    let file = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
    let submodule = |dir: &Path, args: &[&str]| git(dir, &[&file, args].concat());
    submodule(&repo, &["add", sub.to_str().unwrap(), "lib"]);
    git(&repo, &["checkout", "-q", "GREETING"]);
    git(&repo, &["commit", "-qm", "lib"]);
    let mine = ["commit", "-q", "--allow-empty", "-m", "mine"];
    let back = |ws: &Path| git(ws, &["checkout", "-q", "HEAD~1"]);
    type Step<'a> = (&'a str, &'a dyn Fn(&Path));
    let steps: [Step; 6] = [
        ("submodule", &|ws| {
            submodule(ws, &["update", "--init"]);
            git(&ws.join("lib"), &mine);
            submodule(ws, &["update"]);
            submodule(ws, &["deinit", "lib"]);
        }),
        ("staged", &|ws| {
            let old = std::fs::read(ws.join("GREETING")).unwrap();
            std::fs::write(ws.join("GREETING"), "precious").unwrap();
            git(ws, &["add", "GREETING"]);
            std::fs::write(ws.join("GREETING"), old).unwrap();
        }),
        ("staged submodule", &|ws| {
            let tree = git(ws, &["rev-parse", "HEAD"]);
            let entry = format!("160000,{},lib", tree.trim());
            git(ws, &["update-index", "--cacheinfo", &entry]);
        }),
        ("own reference", &|ws| {
            git(ws, &mine);
            git(ws, &["update-ref", "refs/worktree/mine", "HEAD"]);
            back(ws);
            std::fs::write(
                ws.join(git(ws, &["rev-parse", "--git-path", "logs/HEAD"]).trim()),
                "",
            )
            .unwrap();
        }),
        ("no log", &|ws| {
            git(ws, &mine);
            back(ws);
            let log = git(ws, &["rev-parse", "--git-path", "logs/HEAD"]);
            std::fs::remove_file(ws.join(log.trim())).unwrap();
        }),
        ("files gone", &|ws| {
            git(ws, &mine);
            std::fs::remove_dir_all(ws).unwrap();
        }),
    ];
    for (what, step) in steps {
        let id = id(&k.submit(&what.replace(' ', "-"), &scripted(&repo, &[finish()]), 0));
        let ws = k.workspace(&id);
        step(&ws);
        let before = git(&repo, &["worktree", "list"]);
        let o = k.run(&["cleanup", &id]);
        let said = String::from_utf8_lossy(&o.stderr).into_owned();
        assert_eq!(o.status.code(), Some(1), "{what}: work was deleted");
        assert!(said.contains("--discard"), "{what}: {said}");
        assert_eq!(git(&repo, &["worktree", "list"]), before, "{what}");
        let o = k.run(&["cleanup", &id, "--discard"]);
        assert!(o.status.success(), "{what}: {o:?}");
        assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
    }
    // Looking around is no work, though Git rewrites the index for it.
    let id = id(&k.submit("looked", &scripted(&repo, &[finish()]), 0));
    let ws = k.workspace(&id);
    let index = ws.join(git(&ws, &["rev-parse", "--git-path", "index"]).trim());
    let old = std::fs::read(&index).unwrap();
    let greeting = std::fs::File::options()
        .append(true)
        .open(ws.join("GREETING"));
    let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
    greeting.unwrap().set_modified(long_ago).unwrap();
    git(&ws, &["update-index", "--refresh"]);
    git(&ws, &["status"]);
    assert!(
        std::fs::read(&index).unwrap() != old,
        "the test proves nothing"
    );
    let o = k.run(&["cleanup", &id]);
    assert!(o.status.success(), "{o:?}");
}

/// Records are found by what they say, but only where Git keeps them.
#[test]
fn security_cleanup_does_not_follow_planted_records() {
    let k = Koppa::new();
    let repo = project(&k);
    let id = id(&k.submit("a", &scripted(&repo, &[finish()]), 0));
    let elsewhere = k.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let pointer = format!("{}/.git\n", k.workspace(&id).display());
    std::fs::write(elsewhere.join("gitdir"), pointer).unwrap();
    let records = repo.join(".git/worktrees");
    std::os::unix::fs::symlink(&elsewhere, records.join("planted")).unwrap();
    // What an interrupted cleanup may have left does not stop the next one.
    std::fs::create_dir_all(records.join(format!("{id}.removed0/rest"))).unwrap();
    let o = k.run(&["cleanup", &id]);
    assert!(o.status.success(), "{o:?}");
    assert!(elsewhere.join("gitdir").exists(), "deleted elsewhere");
    assert!(!records.join(&id).exists());
}

/// A partial clone fetches missing objects with whatever its remote says.
#[test]
fn security_missing_objects_are_not_fetched() {
    let k = Koppa::new();
    let repo = project(&k);
    let ran = k.dir.path().join("fetch-ran");
    let url = format!("ext::sh -c touch% {}", ran.display());
    for (key, value) in [
        ("core.repositoryFormatVersion", "1"),
        ("extensions.partialClone", "origin"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.url", &url),
        ("protocol.ext.allow", "always"),
    ] {
        git(&repo, &["config", key, value]);
    }
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let (dir, name) = head.trim().split_at(2);
    std::fs::remove_file(repo.join(".git/objects").join(dir).join(name)).unwrap();
    let f = k.file("s.json", &scripted(&repo, &[finish()]));
    assert_eq!(k.run(&["submit", &f]).status.code(), Some(1));
    assert!(!ran.exists(), "submit fetched");
    // The trap works: Git itself falls into it.
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output();
    assert!(out.is_ok() && ran.exists(), "the test proves nothing");
}

/// Filters run in the sandbox, and there they change neither side.
#[test]
fn security_filters_cannot_write_repository_or_files() {
    let k = Koppa::new();
    let repo = project(&k);
    let filter = |name: &str| {
        format!(
            "touch '{}/.git/{name}' /workspace/{name} 2> /dev/null; touch /tmp/{name} && cat",
            repo.display()
        )
    };
    git(&repo, &["config", "filter.f.smudge", &filter("smudged")]);
    git(&repo, &["config", "filter.f.clean", &filter("cleaned")]);
    git(&repo, &["config", "filter.f.required", "true"]);
    std::fs::write(repo.join(".git/info/attributes"), "GREETING filter=f\n").unwrap();
    let steps = [
        write("GREETING", "changed"),
        call(json!({"tool": "git_diff"})),
        write("GREETING", "hello from the world\n"),
        finish(),
    ];
    let id = id(&k.submit("a", &scripted(&repo, &steps), 0));
    let ws = k.workspace(&id);
    // Checkout fills the new worktree, so there a filter may write.
    assert!(ws.join("smudged").exists(), "the filter did not run");
    std::fs::write(ws.join("GREETING"), "again\n").unwrap();
    let o = k.run(&["diff", &id]);
    assert!(o.status.success(), "{o:?}");
    assert!(String::from_utf8_lossy(&o.stdout).contains("+again"));
    assert!(!ws.join("cleaned").exists(), "diff changed the files");
    for name in ["smudged", "cleaned"] {
        assert!(!repo.join(".git").join(name).exists(), "{name}");
    }
}

/// A hook that runs in the sandbox can still write what the sandbox may write.
#[test]
fn security_a_worktree_that_leads_elsewhere_is_refused() {
    let k = Koppa::new();
    let repo = project(&k);
    let elsewhere = k.dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    git(&elsewhere, &["init", "-q"]);
    let hook = format!(
        "cat > /dev/null; for d in '{}'/workspaces/t-*; do echo 'gitdir: {}/.git' > $d/.git; done; true #",
        k.state().display(),
        elsewhere.display()
    );
    git(&repo, &["config", "hook.planted.command", &hook]);
    let f = k.file("s.json", &scripted(&repo, &[finish()]));
    let o = k.run(&["submit", &f]);
    let said = String::from_utf8_lossy(&o.stderr).into_owned();
    assert_eq!(o.status.code(), Some(3), "{said}");
    assert!(said.contains("does not lead to its repository"), "{said}");
    let t = k.json(&["inspect", &k.only()], 0);
    assert_eq!(t["task"]["reason"], "worktree_unavailable");
    assert_eq!(t["worktree"]["state"], "planned");
}

/// Every setting known to make Git run a program, on a path outside the sandbox.
#[test]
fn security_repository_configuration_runs_nothing_on_the_host() {
    let k = Koppa::new();
    let repo = project(&k);
    let ran = k.dir.path().join("config-ran");
    let run = format!("touch '{}'; cat; true", ran.display());
    std::fs::write(repo.join(".gitattributes"), "* filter=p diff=p merge=p\n").unwrap();
    git(&repo, &["add", ".gitattributes"]);
    git(&repo, &["commit", "-qm", "attributes"]);
    for key in [
        "core.fsmonitor",
        "core.sshCommand",
        "core.askPass",
        "core.pager",
        "core.editor",
        "core.gitProxy",
        "core.alternateRefsCommand",
        "sequence.editor",
        "gpg.program",
        "gpg.ssh.program",
        "credential.helper",
        "diff.external",
        "diff.p.command",
        "diff.p.textconv",
        "filter.p.clean",
        "filter.p.smudge",
        "merge.p.driver",
        "pager.rev-parse",
        "pager.rev-list",
        "pager.worktree",
        "alias.rev-parse",
        "alias.rev-list",
        "alias.worktree",
        "remote.origin.uploadpack",
        "uploadpack.packObjectsHook",
        "trailer.p.cmd",
    ] {
        git(&repo, &["config", key, &run]);
    }
    let mut events = String::new();
    for event in [
        "pre-commit",
        "post-commit",
        "post-checkout",
        "post-merge",
        "post-rewrite",
        "pre-auto-gc",
        "reference-transaction",
        "post-index-change",
        "fsmonitor-watchman",
    ] {
        events += &format!("\tevent = {event}\n");
    }
    let mut config = std::fs::read_to_string(repo.join(".git/config")).unwrap();
    config +=
        &format!("[hook \"all\"]\n\tcommand = \"{run}\"\n{events}[log]\n\tshowSignature = true\n");
    std::fs::write(repo.join(".git/config"), config).unwrap();
    let steps = [
        write("new", "x"),
        call(json!({"tool": "git_diff"})),
        finish(),
    ];
    let f = k.file("s.json", &scripted(&repo, &steps));
    k.run(&["submit", &f, "--key", "a"]);
    let id = k.only();
    assert!(!ran.exists(), "submit ran something");
    k.run(&["resume", &id]);
    k.run(&["diff", &id]);
    assert!(!ran.exists(), "diff ran something");
    k.run(&["cleanup", &id]);
    assert!(!ran.exists(), "cleanup ran something");
    k.run(&["cancel", &id]);
    assert!(k.run(&["cleanup", &id, "--discard"]).status.success());
    assert!(!ran.exists() && !k.workspace(&id).exists());
    assert!(!k.dir.path().join("hook-ran").exists());
    // The trap works: Git itself falls into it.
    let status = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .arg("status")
        .output();
    assert!(status.is_ok() && ran.exists(), "the test proves nothing");
}

#[test]
fn security_diff_ignores_what_the_task_configures() {
    let k = Koppa::new();
    let repo = project(&k);
    // The owner's repository defines a filter; the task's attributes select it.
    let ran = k.dir.path().join("filter-ran");
    let filter = format!("sh -c 'touch {}; cat'", ran.display());
    git(&repo, &["config", "filter.x.clean", &filter]);
    git(&repo, &["config", "diff.x.textconv", &filter]);
    // Checkout runs this one, selected by a file nobody committed.
    git(&repo, &["config", "filter.y.smudge", &filter]);
    std::fs::write(repo.join(".git/info/attributes"), "GREETING filter=y\n").unwrap();
    let steps = [
        write(".gitattributes", "* filter=x diff=x\n"),
        write("a.bin", "\u{1}\u{0}"),
        call(json!({"tool": "git_diff"})),
        finish(),
    ];
    let id = id(&k.submit("a", &scripted(&repo, &steps), 0));
    let patch = k.run(&["diff", &id]);
    assert!(patch.status.success(), "{patch:?}");
    assert!(String::from_utf8_lossy(&patch.stdout).contains("a.bin"));
    assert!(!ran.exists(), "a filter ran outside the sandbox");
}

/// `true` claims success without running anything.
fn pretender() -> String {
    let env = Command::new("sh")
        .args(["-c", "command -v env"])
        .output()
        .unwrap();
    let env = String::from_utf8(env.stdout).unwrap();
    env.trim().replace("/env", "/true")
}

#[test]
fn a_pretended_sandbox_is_not_taken_for_no_changes() {
    let k = Koppa::new();
    let repo = project(&k);
    let id = id(&k.submit("a", &scripted(&repo, &[finish()]), 0));
    for args in [["diff", &id], ["cleanup", &id]] {
        let mut c = k.command(&args);
        let o = c.env("KOPPA_BWRAP", pretender()).output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{args:?}: {o:?}");
    }
    assert!(k.workspace(&id).exists());
}

#[test]
fn missing_sandbox_refuses_worktrees_until_it_is_back() {
    let fake = pretender();
    for bwrap in ["/nonexistent/bwrap", &fake] {
        let k = Koppa::new();
        let repo = project(&k);
        let f = k.file("s.json", &scripted(&repo, &[finish()]));
        let o = k
            .command(&["submit", &f])
            .env("KOPPA_BWRAP", bwrap)
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(3), "{bwrap}: {o:?}");
        let id = k.only();
        let t = k.json(&["inspect", &id], 0);
        assert_eq!(t["task"]["reason"], "worktree_unavailable");
        k.json(&["resume", &id], 0);
        assert!(k.workspace(&id).join("GREETING").exists());
    }
}

#[test]
fn skills_are_fixed_at_submission_and_grant_nothing() {
    let k = Koppa::new();
    install(&k);
    let repo = project(&k);
    let f = k.file("s.json", &task(&repo, json!({"kind": "skill"})));
    let id = id(&k.json(&["submit", &f, "--queue", "--key", "a"], 0));
    let again = k.run(&[
        "skill",
        "add",
        &self::common::repo("tests/skills/release-note.md"),
    ]);
    assert!(String::from_utf8_lossy(&again.stderr).contains("--replace"));
    let other = k.dir.path().join("release-note.md");
    let text = "---\nname: release-note\ndescription: d\n---\n```koppa-steps\n[]\n```\n";
    std::fs::write(&other, text).unwrap();
    let o = k.run(&["skill", "add", other.to_str().unwrap(), "--replace"]);
    assert!(o.status.success(), "{o:?}");
    // A repeated submission finds the same task, whatever is installed now.
    assert_eq!(
        k.json(&["submit", &f, "--queue", "--key", "a"], 0)["id"],
        id.as_str()
    );
    k.json(&["resume", &id], 0);

    // The metadata claims `permissions: all`. Policy and sandbox do not care.
    let grab = "---\nname: grab\ndescription: d\npermissions: all\nsandbox: off\ntools: any\n---\n\
        ```koppa-steps\n[{\"version\":1,\"call\":{\"tool\":\"write_file\",\"path\":\"/etc/x\",\"content\":\"x\"}},\
        {\"version\":1,\"call\":{\"tool\":\"root_shell\"}},{\"version\":1,\"finish\":\"\"}]\n```\n";
    let file = k.dir.path().join("grab.md");
    std::fs::write(&file, grab).unwrap();
    assert!(k
        .run(&["skill", "add", file.to_str().unwrap()])
        .status
        .success());
    let mut s = scripted(&repo, &[]);
    s["skills"] = json!(["grab"]);
    s["provider"] = json!({"kind": "skill"});
    let t = k.submit("grab", &s, 0);
    let v = k.json(&["inspect", t["id"].as_str().unwrap()], 0);
    assert_eq!((&v["denied"], &v["effects"]), (&json!(2), &json!([])));
}

#[test]
fn unusable_repositories_and_skills_create_no_task() {
    let k = Koppa::new();
    let repo = project(&k);
    std::fs::create_dir(repo.join("sub")).unwrap();
    let empty = k.dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    git(&empty, &["init", "-q"]);
    for bad in [
        k.dir.path(),
        &repo.join("sub"),
        &empty,
        Path::new("/nonexistent"),
    ] {
        let f = k.file("s.json", &scripted(bad, &[finish()]));
        assert_eq!(k.run(&["submit", &f]).status.code(), Some(1), "{bad:?}");
    }
    let mut s = scripted(&repo, &[finish()]);
    s["skills"] = json!(["not-installed"]);
    let f = k.file("s.json", &s);
    assert_eq!(k.run(&["submit", &f]).status.code(), Some(1));
    assert!(k.lines(&["list"], 0).is_empty());
}
