//! Emits canonical kernel decisions for comparison with the Lean model.
//! `exhaustive`: every bounded (state, command) pair.
//! `traces N`: N seeded traces, as `cmd <tag> <a> <b> <c>` inputs with expected outputs.
#![forbid(unsafe_code)]
use koppa_domain::*;
use std::io::{BufWriter, Write};

const FINDINGS: [Finding; 3] = [Finding::Applied, Finding::NotApplied, Finding::Unknown];

/// Bound: attempts 0..=2, effect ids 0..=2, passed 0..=2.
fn commands() -> Vec<Command> {
    use Command::*;
    let mut v = vec![Start, Pause, Resume, Recover, Cancel];
    for attempt in 0..3 {
        for class in Class::ALL {
            v.push(Propose { attempt, class });
        }
        v.push(Deny { attempt });
        for effect in 0..3 {
            for known in [false, true] {
                v.push(Observe {
                    attempt,
                    effect,
                    known,
                });
            }
            for finding in FINDINGS {
                v.push(Reconcile {
                    attempt,
                    effect,
                    finding,
                });
            }
        }
        v.push(Verify { attempt });
        for passed in 0..3 {
            v.push(Accept { attempt, passed });
        }
        v.push(Fail { attempt });
        v.push(Block { attempt });
    }
    for effect in 0..3 {
        for applied in [false, true] {
            v.push(Resolve { effect, applied });
        }
    }
    v
}

fn encode(c: Command) -> String {
    use Command::*;
    let class = |c: Class| Class::ALL.iter().position(|x| *x == c).unwrap_or(0);
    let finding = |f: Finding| FINDINGS.iter().position(|x| *x == f).unwrap_or(0);
    match c {
        Start => "0 0 0 0".into(),
        Pause => "1 0 0 0".into(),
        Resume => "2 0 0 0".into(),
        Recover => "3 0 0 0".into(),
        Cancel => "4 0 0 0".into(),
        Propose { attempt, class: c } => format!("5 {attempt} {} 0", class(c)),
        Deny { attempt } => format!("6 {attempt} 0 0"),
        Observe {
            attempt,
            effect,
            known,
        } => format!("7 {attempt} {effect} {}", known as u8),
        Reconcile {
            attempt,
            effect,
            finding: f,
        } => format!("8 {attempt} {effect} {}", finding(f)),
        Resolve { effect, applied } => format!("9 {effect} {} 0", applied as u8),
        Verify { attempt } => format!("10 {attempt} 0 0"),
        Accept { attempt, passed } => format!("11 {attempt} {passed} 0"),
        Fail { attempt } => format!("12 {attempt} 0 0"),
        Block { attempt } => format!("13 {attempt} 0 0"),
    }
}

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = BufWriter::new(std::io::stdout().lock());
    match args.first().map(String::as_str) {
        Some("exhaustive") => {
            let commands = commands();
            let opens = std::iter::once(None).chain(Class::ALL.map(Some));
            let opens: Vec<_> = opens.collect();
            for phase in Phase::ALL {
                for attempt in 0..3 {
                    for effects in 0..3 {
                        for &open in &opens {
                            for cancelling in [false, true] {
                                for criteria in 0..2 {
                                    let t = Task {
                                        phase,
                                        attempt,
                                        effects,
                                        open,
                                        cancelling,
                                        criteria,
                                    };
                                    for &c in &commands {
                                        writeln!(out, "{}", canonical(&decide(t, c)))?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Some("traces") => {
            let n: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(100);
            let mut seed: u64 = 0x6b6f_7070;
            let mut roll = |m: u64| {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (seed >> 33) % m
            };
            for _ in 0..n {
                let criteria = 1 + roll(3);
                writeln!(out, "reset {criteria}")?;
                let mut t = Task::new(criteria);
                for _ in 0..40 {
                    // Mostly current attempts and effects, sometimes stale ones.
                    let attempt = t.attempt.saturating_sub((roll(8) == 0) as u64);
                    let effect = t.effects.saturating_sub((roll(8) == 0) as u64);
                    let c = match roll(24) {
                        0 | 1 => Command::Start,
                        2 => Command::Pause,
                        3 | 4 => Command::Resume,
                        5 | 6 => Command::Recover,
                        7 if roll(4) == 0 => Command::Cancel,
                        8..=11 => Command::Propose {
                            attempt,
                            class: Class::ALL[roll(5) as usize],
                        },
                        12 => Command::Deny { attempt },
                        13..=16 => Command::Observe {
                            attempt,
                            effect,
                            known: roll(6) != 0,
                        },
                        17 | 18 => Command::Reconcile {
                            attempt,
                            effect,
                            finding: FINDINGS[roll(3) as usize],
                        },
                        19 => Command::Resolve {
                            effect,
                            applied: roll(2) == 0,
                        },
                        20 => Command::Verify { attempt },
                        21 => Command::Accept {
                            attempt,
                            passed: if roll(3) == 0 { 0 } else { criteria },
                        },
                        22 if roll(4) == 0 => Command::Fail { attempt },
                        _ => Command::Block { attempt },
                    };
                    let r = decide(t, c);
                    writeln!(out, "cmd {} => {}", encode(c), canonical(&r))?;
                    if let Ok(d) = r {
                        t = d.task();
                    }
                }
            }
        }
        _ => {
            eprintln!("usage: conformance exhaustive | traces N");
            std::process::exit(2);
        }
    }
    out.flush()
}
