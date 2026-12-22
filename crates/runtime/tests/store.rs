#![forbid(unsafe_code)]
use koppa_domain::{Class, Command, Phase, Rejection};
use koppa_runtime::store::{Attached, Note, Source, Step, Store, StoreError};
use serde_json::json;
use std::os::unix::fs::MetadataExt;

fn rejected<T: std::fmt::Debug>(r: Result<T, StoreError>) -> Rejection {
    match r {
        Err(StoreError::Rejected(r)) => r,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn replay_duplicate_key_returns_the_same_task_and_conflicts_on_new_payload() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let (a, new) = s
        .submit("k", &json!({"x": 1, "y": 2}), None, 1, &Attached::default())
        .unwrap();
    assert!(new);
    let again: serde_json::Value = serde_json::from_str(r#"{"y":2,"x":1}"#).unwrap();
    assert_eq!(
        s.submit("k", &again, None, 1, &Attached::default())
            .unwrap(),
        (a.clone(), false)
    );
    assert!(matches!(
        s.submit("k", &json!({"x": 2}), None, 1, &Attached::default()),
        Err(StoreError::KeyConflict)
    ));
    // Where and how strictly it runs is part of what was submitted.
    for (resource, criteria) in [(Some("other"), 1), (None, 2)] {
        let r = s.submit("k", &again, resource, criteria, &Attached::default());
        assert!(matches!(r, Err(StoreError::KeyConflict)));
    }
    assert_eq!(s.tasks().unwrap().len(), 1);
    assert_eq!(s.events(&a, 0).unwrap().len(), 1);
}

#[test]
fn replay_uncertain_effect_blocks_and_stale_attempts_are_fenced() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let (id, _) = s
        .submit("k", &json!({}), None, 1, &Attached::default())
        .unwrap();
    s.apply(&id, Command::Start, Note::None).unwrap();
    let call = json!({"tool": "run_command"});
    let propose = Command::Propose {
        attempt: 1,
        class: Class::Uncertain,
    };
    s.apply(
        &id,
        propose,
        Note::Intent {
            call: &call,
            preimage: None,
        },
    )
    .unwrap();
    let d = s.apply(&id, Command::Recover, Note::None).unwrap();
    assert_eq!((d.task().phase, d.intent()), (Phase::Blocked, None));
    assert_eq!(
        rejected(s.apply(&id, Command::Resume, Note::None)),
        Rejection::EffectOpen
    );
    let late = Command::Observe {
        attempt: 1,
        effect: 1,
        known: true,
    };
    assert_eq!(
        rejected(s.apply(&id, late, Note::None)),
        Rejection::StaleAttempt
    );
    assert_eq!(s.actions(&id).unwrap()[0].status, "unknown");
}

#[test]
fn audit_rejected_commands_leave_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let (id, _) = s
        .submit("k", &json!({}), None, 1, &Attached::default())
        .unwrap();
    s.apply(&id, Command::Start, Note::None).unwrap();
    let (events, state) = (s.events(&id, 0).unwrap(), s.task(&id).unwrap().state);
    rejected(s.apply(
        &id,
        Command::Accept {
            attempt: 1,
            passed: 1,
        },
        Note::None,
    ));
    rejected(s.apply(&id, Command::Verify { attempt: 9 }, Note::None));
    // An effect without its intent must roll back the whole transaction.
    let propose = Command::Propose {
        attempt: 1,
        class: Class::Read,
    };
    assert!(matches!(
        s.apply(&id, propose, Note::None),
        Err(StoreError::Corrupt(_))
    ));
    assert_eq!(s.events(&id, 0).unwrap(), events);
    assert_eq!(s.task(&id).unwrap().state, state);
    assert!(s.actions(&id).unwrap().is_empty());
}

#[test]
fn audit_events_are_ordered_resumable_and_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let canary = "canary-secret-value";
    let (id, _) = s
        .submit(
            "k",
            &json!({"objective": canary}),
            None,
            1,
            &Attached::default(),
        )
        .unwrap();
    let call = json!({"tool": "write_file", "content": canary});
    s.apply(&id, Command::Start, Note::None).unwrap();
    let propose = Command::Propose {
        attempt: 1,
        class: Class::Reconcilable,
    };
    s.apply(
        &id,
        propose,
        Note::Intent {
            call: &call,
            preimage: Some("absent"),
        },
    )
    .unwrap();
    let seen = Command::Observe {
        attempt: 1,
        effect: 1,
        known: true,
    };
    s.apply(&id, seen, Note::Observation(&json!({"output": canary})))
        .unwrap();
    let events = s.events(&id, 0).unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(kinds, ["submit", "start", "propose", "observe"]);
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(s.events(&id, events[1].seq).unwrap(), events[2..]);
    assert!(events
        .iter()
        .all(|e| !e.wire().to_string().contains(canary)));
}

#[test]
fn exclusive_resource_is_held_by_one_task_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let (a, _) = s
        .submit("a", &json!({}), Some("shared"), 1, &Attached::default())
        .unwrap();
    let (b, _) = s
        .submit("b", &json!({}), Some("shared"), 1, &Attached::default())
        .unwrap();
    s.apply(&a, Command::Start, Note::None).unwrap();
    assert!(matches!(
        s.apply(&b, Command::Start, Note::None),
        Err(StoreError::ResourceBusy)
    ));
    assert_eq!(s.task(&b).unwrap().state.phase, Phase::Queued);
    s.apply(&a, Command::Cancel, Note::None).unwrap();
    s.apply(&b, Command::Start, Note::None).unwrap();
}

#[test]
fn integrity_backup_restores_equal_state_and_detects_damage() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    for i in 0..50 {
        let (id, _) = s
            .submit(
                &format!("k{i}"),
                &json!({"i": i, "pad": "x".repeat(500)}),
                None,
                1,
                &Attached::default(),
            )
            .unwrap();
        s.apply(&id, Command::Start, Note::None).unwrap();
    }
    let copy = dir.path().join("copy.sqlite");
    s.backup(&copy).unwrap();
    assert!(s.backup(&copy).is_err(), "backup must not overwrite");
    for file in ["s.sqlite", "s.sqlite-wal", "copy.sqlite"] {
        let mode = std::fs::metadata(dir.path().join(file)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600, "{file} is readable by others");
    }
    Store::verify(&copy).unwrap();
    let r = Store::open(&copy).unwrap();
    let dump = |s: &Store| {
        s.tasks()
            .unwrap()
            .iter()
            .map(|t| {
                (
                    t.id.clone(),
                    t.state,
                    t.submission.clone(),
                    s.events(&t.id, 0).unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(dump(&s), dump(&r));
    drop(r);
    let mut bytes = std::fs::read(&copy).unwrap();
    let n = bytes.len();
    bytes[4096..n]
        .iter_mut()
        .step_by(7)
        .for_each(|b| *b ^= 0x5a);
    let damaged = dir.path().join("damaged.sqlite");
    std::fs::write(&damaged, bytes).unwrap();
    assert!(Store::verify(&damaged).is_err());
}

/// A database as M2 and M3 wrote it.
const V1: &str = r#"
CREATE TABLE tasks(
  id TEXT PRIMARY KEY, key TEXT NOT NULL UNIQUE, payload_hash TEXT NOT NULL,
  submission TEXT NOT NULL, resource TEXT NOT NULL, created_ms INTEGER NOT NULL,
  phase TEXT NOT NULL, attempt INTEGER NOT NULL, effects INTEGER NOT NULL,
  open TEXT, cancelling INTEGER NOT NULL, criteria INTEGER NOT NULL, reason TEXT) STRICT;
CREATE TABLE events(
  seq INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL REFERENCES tasks(id),
  kind TEXT NOT NULL, phase TEXT NOT NULL, attempt INTEGER NOT NULL,
  effect INTEGER, reason TEXT, at_ms INTEGER NOT NULL) STRICT;
CREATE INDEX events_by_task ON events(task_id, seq);
CREATE TABLE actions(
  task_id TEXT NOT NULL REFERENCES tasks(id), idx INTEGER NOT NULL, effect INTEGER,
  attempt INTEGER NOT NULL, class TEXT, status TEXT NOT NULL, call TEXT NOT NULL,
  preimage TEXT, observation TEXT, PRIMARY KEY(task_id, idx)) STRICT;
CREATE UNIQUE INDEX effects_once ON actions(task_id, effect) WHERE effect IS NOT NULL;
CREATE TABLE leases(resource TEXT PRIMARY KEY, task_id TEXT NOT NULL REFERENCES tasks(id)) STRICT;
INSERT INTO tasks VALUES('t-1','k','h','{"objective":"old"}','t-1',1,'running',1,0,NULL,0,1,NULL);
INSERT INTO events(task_id, kind, phase, attempt, at_ms) VALUES('t-1','submit','queued',0,1),('t-1','start','running',1,2);
INSERT INTO leases VALUES('t-1','t-1');
PRAGMA user_version = 1;
"#;

#[test]
fn integrity_version_1_databases_are_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.sqlite");
    let old = rusqlite::Connection::open(&path).unwrap();
    old.execute_batch(V1).unwrap();
    drop(old);
    Store::verify(&path).unwrap();
    let mut s = Store::open(&path).unwrap();
    assert_eq!(s.task("t-1").unwrap().state.phase, Phase::Running);
    assert_eq!(s.events("t-1", 0).unwrap().len(), 2);
    assert_eq!(s.worktree("t-1").unwrap(), None);
    assert!(s.skills("t-1").unwrap().is_empty() && s.steps("t-1").unwrap().is_empty());
    s.apply("t-1", Command::Verify { attempt: 1 }, Note::None)
        .unwrap();
    drop(s);
    Store::open(&path).unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.pragma_update(None, "user_version", 99).unwrap();
    assert!(Store::open(&path).is_err() && Store::verify(&path).is_err());
}

#[test]
fn telemetry_keeps_unknown_apart_from_zero() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let (id, _) = s
        .submit("k", &json!({}), None, 1, &Attached::default())
        .unwrap();
    let mut step = Step {
        attempt: 1,
        kind: "provider",
        token_source: Source::Reported,
        ..Step::default()
    };
    step.usage.output_tokens = Some(0);
    s.record_step(&id, &step).unwrap();
    let steps = s.steps(&id).unwrap();
    assert_eq!(steps[0]["output_tokens"], 0);
    assert_eq!(steps[0]["input_tokens"], json!(null));
    assert_eq!(steps[0]["cost_source"], "unavailable");
}

#[test]
fn integrity_first_use_by_many_processes_at_once() {
    let dir = tempfile::tempdir().unwrap();
    for round in 0..60 {
        let path = dir.path().join(format!("{round}.sqlite"));
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    start.wait();
                    Store::open(&path).unwrap().tasks().unwrap();
                });
            }
        });
    }
}
