#![forbid(unsafe_code)]
use koppa_domain::{Class, Command, Phase, Rejection};
use koppa_runtime::store::{Note, Store, StoreError};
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
    let (a, new) = s.submit("k", &json!({"x": 1, "y": 2}), None, 1).unwrap();
    assert!(new);
    let again: serde_json::Value = serde_json::from_str(r#"{"y":2,"x":1}"#).unwrap();
    assert_eq!(s.submit("k", &again, None, 1).unwrap(), (a.clone(), false));
    assert!(matches!(
        s.submit("k", &json!({"x": 2}), None, 1),
        Err(StoreError::KeyConflict)
    ));
    // Where and how strictly it runs is part of what was submitted.
    for (resource, criteria) in [(Some("other"), 1), (None, 2)] {
        let r = s.submit("k", &again, resource, criteria);
        assert!(matches!(r, Err(StoreError::KeyConflict)));
    }
    assert_eq!(s.tasks().unwrap().len(), 1);
    assert_eq!(s.events(&a, 0).unwrap().len(), 1);
}

#[test]
fn replay_uncertain_effect_blocks_and_stale_attempts_are_fenced() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Store::open(&dir.path().join("s.sqlite")).unwrap();
    let (id, _) = s.submit("k", &json!({}), None, 1).unwrap();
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
    let (id, _) = s.submit("k", &json!({}), None, 1).unwrap();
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
        .submit("k", &json!({"objective": canary}), None, 1)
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
    let (a, _) = s.submit("a", &json!({}), Some("shared"), 1).unwrap();
    let (b, _) = s.submit("b", &json!({}), Some("shared"), 1).unwrap();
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
