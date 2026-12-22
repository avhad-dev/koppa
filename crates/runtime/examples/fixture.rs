//! M1 representative fixture: one real artifact written through the kernel and
//! store, interruptible at each checkpoint. M2 replaces it with the CLI.
//! usage: fixture run|recover|dump DIR [N]
#![forbid(unsafe_code)]
use koppa_domain::{Command, Finding, Intent, Phase};
use koppa_runtime::store::{Note, Store};
use koppa_runtime::{checkpoint, fsops, sha256_hex};
use serde_json::{json, Value};
use std::error::Error;
use std::path::Path;

const MAX: u64 = 1 << 20;

fn drive(
    store: &mut Store,
    ws: &Path,
    id: &str,
    mut intent: Option<Intent>,
) -> Result<(), Box<dyn Error>> {
    let call = json!({"tool": "write_file", "path": "artifact.txt", "content": "hello koppa\n"});
    let content = call["content"].as_str().unwrap_or_default().as_bytes();
    loop {
        let t = store.task(id)?.state;
        let attempt = t.attempt;
        intent = match intent {
            Some(Intent::Execute { effect }) => {
                checkpoint("before_effect");
                fsops::write(ws, "artifact.txt", content)?;
                checkpoint("after_effect");
                let c = Command::Observe {
                    attempt,
                    effect,
                    known: true,
                };
                store
                    .apply(id, c, Note::Observation(&json!({"ok": true})))?
                    .intent()
            }
            Some(Intent::Reconcile { effect }) => {
                let actual = fsops::fingerprint(ws, "artifact.txt", MAX)?;
                let before = store.actions(id)?.last().and_then(|a| a.preimage.clone());
                let finding = if actual == sha256_hex(content) {
                    Finding::Applied
                } else if Some(actual) == before {
                    Finding::NotApplied
                } else {
                    Finding::Unknown
                };
                let c = Command::Reconcile {
                    attempt,
                    effect,
                    finding,
                };
                store.apply(id, c, Note::None)?.intent()
            }
            Some(Intent::CheckAcceptance) => {
                checkpoint("verifying");
                let want = store.task(id)?.submission["sha256"].clone();
                let got = Value::from(fsops::fingerprint(ws, "artifact.txt", MAX)?);
                let c = if got == want {
                    Command::Accept { attempt, passed: 1 }
                } else {
                    Command::Fail { attempt }
                };
                store.apply(id, c, Note::None)?.intent()
            }
            None if t.phase == Phase::Queued => {
                store.apply(id, Command::Start, Note::None)?.intent()
            }
            None if t.phase == Phase::Running && t.effects == 0 => {
                let pre = fsops::fingerprint(ws, "artifact.txt", MAX)?;
                let c = Command::Propose {
                    attempt,
                    class: koppa_domain::Class::Reconcilable,
                };
                store
                    .apply(
                        id,
                        c,
                        Note::Intent {
                            call: &call,
                            preimage: Some(&pre),
                        },
                    )?
                    .intent()
            }
            None if t.phase == Phase::Running => store
                .apply(id, Command::Verify { attempt }, Note::None)?
                .intent(),
            None => return Ok(()),
        };
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [mode, dir, rest @ ..] = args.as_slice() else {
        return Err("usage: fixture run|recover|dump DIR [N]".into());
    };
    let dir = Path::new(dir);
    std::fs::create_dir_all(dir)?;
    let mut store = Store::open(&dir.join("state.sqlite"))?;
    let n: u32 = rest.first().map_or(Ok(1), |s| s.parse())?;
    if mode == "dump" {
        for t in store.tasks()? {
            for e in store.events(&t.id, 0)? {
                println!("{}", e.wire());
            }
        }
        return Ok(());
    }
    for i in 0..n {
        let payload =
            json!({"objective": "create artifact", "sha256": sha256_hex(b"hello koppa\n")});
        let (id, _) = store.submit(&format!("fixture-{i}"), &payload, None, 1)?;
        let ws = dir.join(&id);
        std::fs::create_dir_all(&ws)?;
        let intent = match mode.as_str() {
            "recover" if !store.task(&id)?.state.phase.terminal() => {
                store.apply(&id, Command::Recover, Note::None)?.intent()
            }
            _ => None,
        };
        drive(&mut store, &ws, &id, intent)?;
        if n == 1 {
            println!("{} {}", id, store.task(&id)?.state.phase.name());
        }
    }
    Ok(())
}
