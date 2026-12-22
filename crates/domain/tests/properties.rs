#![forbid(unsafe_code)]
use koppa_domain::*;
use proptest::prelude::*;

fn class() -> impl Strategy<Value = Class> {
    prop::sample::select(Class::ALL.to_vec())
}

/// Commands relative to live state: `stale` subtracts one from the attempt.
#[derive(Clone, Debug)]
enum Op {
    Owner(Command),
    Propose(Class, bool),
    Observe(bool, bool),
    Reconcile(Finding, bool),
    Resolve(bool),
    Verify(bool),
    Accept(u64, bool),
    Fail(bool),
    Block(bool),
}

fn op() -> impl Strategy<Value = Op> {
    let stale = || prop::bool::weighted(0.15);
    prop_oneof![
        4 => prop::sample::select(vec![
            Command::Start, Command::Pause, Command::Resume, Command::Recover, Command::Cancel
        ]).prop_map(Op::Owner),
        4 => (class(), stale()).prop_map(|(c, s)| Op::Propose(c, s)),
        4 => (any::<bool>(), stale()).prop_map(|(k, s)| Op::Observe(k, s)),
        2 => (prop::sample::select(vec![Finding::Applied, Finding::NotApplied, Finding::Unknown]), stale())
            .prop_map(|(f, s)| Op::Reconcile(f, s)),
        1 => any::<bool>().prop_map(Op::Resolve),
        2 => stale().prop_map(Op::Verify),
        2 => (0u64..4, stale()).prop_map(|(p, s)| Op::Accept(p, s)),
        1 => stale().prop_map(Op::Fail),
        1 => stale().prop_map(Op::Block),
    ]
}

fn bind(t: &Task, op: &Op) -> (Command, bool) {
    let at = |stale: bool| {
        if stale {
            t.attempt.wrapping_sub(1)
        } else {
            t.attempt
        }
    };
    let effect = t.effects;
    match *op {
        Op::Owner(c) => (c, false),
        Op::Propose(class, s) => (
            Command::Propose {
                attempt: at(s),
                class,
            },
            s,
        ),
        Op::Observe(known, s) => (
            Command::Observe {
                attempt: at(s),
                effect,
                known,
            },
            s,
        ),
        Op::Reconcile(finding, s) => (
            Command::Reconcile {
                attempt: at(s),
                effect,
                finding,
            },
            s,
        ),
        Op::Resolve(applied) => (Command::Resolve { effect, applied }, false),
        Op::Verify(s) => (Command::Verify { attempt: at(s) }, s),
        Op::Accept(passed, s) => (
            Command::Accept {
                attempt: at(s),
                passed,
            },
            s,
        ),
        Op::Fail(s) => (Command::Fail { attempt: at(s) }, s),
        Op::Block(s) => (Command::Block { attempt: at(s) }, s),
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn traces_preserve_invariants(criteria in 1u64..4, ops in prop::collection::vec(op(), 1..60)) {
        let mut t = Task::new(criteria);
        // Times the shell was told to run the currently open effect.
        let mut executions = 0u32;
        for op in &ops {
            let (c, stale) = bind(&t, op);
            let before = t;
            match decide(t, c) {
                Err(r) => {
                    if before.phase.terminal() {
                        prop_assert_eq!(r, Rejection::Terminal);
                    } else if stale {
                        prop_assert_eq!(r, Rejection::StaleAttempt);
                    }
                }
                Ok(d) => {
                    prop_assert!(!before.phase.terminal(), "terminal state changed");
                    prop_assert!(!stale, "stale worker accepted");
                    let n = d.task();
                    prop_assert!(n.attempt >= before.attempt);
                    prop_assert!(n.effects == before.effects || n.effects == before.effects + 1);
                    prop_assert!(!(n.phase.terminal() && n.open.is_some()), "terminal with open effect");
                    prop_assert!(!(n.phase == Phase::Queued && n.open.is_some()));
                    if n.phase == Phase::Succeeded {
                        let evidence = matches!(c, Command::Accept { passed, .. } if passed == criteria);
                        prop_assert!(evidence, "success without full evidence");
                        prop_assert!(!n.cancelling, "cancelled task succeeded");
                    }
                    if n.effects > before.effects {
                        prop_assert!(before.open.is_none(), "two effects open");
                        executions = 0;
                    }
                    if let Some(Intent::Execute { effect }) = d.intent() {
                        prop_assert_eq!(effect, n.effects);
                        prop_assert!(n.open.is_some());
                        executions += 1;
                        let evidence_absent = matches!(
                            c,
                            Command::Resolve { applied: false, .. }
                                | Command::Reconcile { finding: Finding::NotApplied, .. }
                        );
                        let harmless = matches!(n.open, Some(Class::Pure | Class::Read | Class::Idempotent));
                        prop_assert!(executions == 1 || evidence_absent || harmless, "blind replay");
                    }
                    t = n;
                }
            }
        }
    }
}

/// The generator above must actually reach the interesting phases.
#[test]
fn every_phase_is_reachable() {
    let mut frontier = vec![Task::new(1)];
    let mut seen = std::collections::HashSet::from([Task::new(1)]);
    while let Some(t) = frontier.pop() {
        if t.attempt > 3 || t.effects > 2 {
            continue;
        }
        let mut ops = vec![
            Command::Start,
            Command::Pause,
            Command::Resume,
            Command::Recover,
            Command::Cancel,
            Command::Verify { attempt: t.attempt },
            Command::Accept {
                attempt: t.attempt,
                passed: 1,
            },
            Command::Fail { attempt: t.attempt },
        ];
        ops.extend(Class::ALL.map(|class| Command::Propose {
            attempt: t.attempt,
            class,
        }));
        ops.push(Command::Observe {
            attempt: t.attempt,
            effect: t.effects,
            known: false,
        });
        for c in ops {
            if let Ok(d) = decide(t, c) {
                if seen.insert(d.task()) {
                    frontier.push(d.task());
                }
            }
        }
    }
    for phase in Phase::ALL {
        assert!(
            seen.iter().any(|t| t.phase == phase),
            "{phase:?} unreachable"
        );
    }
}

#[test]
fn uncertain_effect_blocks_and_needs_the_owner() {
    let run = |t, c| decide(t, c).unwrap();
    let t = run(Task::new(1), Command::Start).task();
    let t = run(
        t,
        Command::Propose {
            attempt: 1,
            class: Class::Uncertain,
        },
    )
    .task();
    let d = run(t, Command::Recover);
    assert_eq!(d.task().phase, Phase::Blocked);
    assert_eq!(d.intent(), None);
    assert_eq!(
        decide(d.task(), Command::Resume),
        Err(Rejection::EffectOpen)
    );
    let d = run(
        d.task(),
        Command::Resolve {
            effect: 1,
            applied: true,
        },
    );
    assert_eq!((d.task().phase, d.intent()), (Phase::Running, None));
}
