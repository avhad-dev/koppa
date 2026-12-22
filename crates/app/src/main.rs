//! `koppa`: command line and local server over one runtime.
#![forbid(unsafe_code)]

mod server;

use clap::{Parser, Subcommand};
use koppa_runtime::engine::{Engine, EngineError, Entry};
use koppa_runtime::store::TaskRow;
use koppa_vault::{Note, Vault};
use serde_json::{json, Value};
use std::error::Error;
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// Durable local agent runtime.
///
/// Exit codes: 0 the task succeeded or the command worked, 1 error,
/// 2 usage, 3 the task ended or stopped without success.
#[derive(Parser)]
#[command(name = "koppa", version)]
struct Cli {
    /// State directory [default: $XDG_STATE_HOME/koppa or ~/.local/state/koppa]
    #[arg(long, env = "KOPPA_STATE", global = true)]
    state: Option<PathBuf>,
    /// Print JSON instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a task from a JSON file (`-` for stdin) and run it
    Submit {
        file: PathBuf,
        /// Idempotency key: repeating a submission returns the same task
        #[arg(long)]
        key: Option<String>,
        /// Only create the task; run it later with `resume`
        #[arg(long)]
        queue: bool,
    },
    /// List tasks
    List,
    /// Show one task with its effects
    Inspect { id: String },
    /// Print events as JSON lines
    Events {
        id: String,
        /// Only events after this sequence number
        #[arg(long, default_value_t = 0)]
        after: i64,
    },
    /// Continue a queued, interrupted, paused or blocked task
    Resume { id: String },
    /// Pause a task between two steps
    Pause { id: String },
    /// Cancel a task, settling an interrupted effect first
    Cancel { id: String },
    /// Say what really happened to the effect a task is blocked on
    Resolve {
        id: String,
        /// `applied` or `not-applied`; the latter runs it again
        #[arg(value_parser = ["applied", "not-applied"])]
        outcome: String,
    },
    /// Serve the authenticated HTTP API on a loopback address
    Serve {
        #[arg(long, default_value = "127.0.0.1:7433")]
        listen: SocketAddr,
    },
    /// Linked Markdown notes
    #[command(subcommand)]
    Vault(VaultCmd),
}

#[derive(Subcommand)]
enum VaultCmd {
    /// Add a note; the body is read from stdin
    Create {
        id: String,
        #[arg(long)]
        title: String,
        /// `global`, `project:<name>` or `task:<id>`
        #[arg(long, default_value = "global")]
        scope: String,
        /// Where this knowledge comes from
        #[arg(long, default_value = "owner")]
        source: String,
        #[arg(long)]
        link: Vec<String>,
    },
    Read {
        id: String,
    },
    Link {
        from: String,
        to: String,
    },
    /// Find notes containing every word
    Search {
        query: String,
        #[arg(long)]
        scope: Option<String>,
    },
    /// Recreate the search index from the notes
    Rebuild,
}

fn state_dir(given: Option<PathBuf>) -> Result<PathBuf> {
    let var = |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    given
        .or_else(|| var("XDG_STATE_HOME").map(|d| d.join("koppa")))
        .or_else(|| var("HOME").map(|d| d.join(".local/state/koppa")))
        .ok_or_else(|| "no state directory: set KOPPA_STATE or HOME".into())
}

fn read_input(file: &PathBuf) -> Result<String> {
    let mut text = String::new();
    if file.as_os_str() == "-" {
        std::io::stdin().read_to_string(&mut text)?;
    } else {
        text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    Ok(text)
}

/// `contracts/task.schema.json`.
fn wire(t: &TaskRow) -> Value {
    json!({"version": 1, "id": t.id, "objective": t.submission["objective"],
           "acceptance": t.submission["acceptance"], "phase": t.state.phase.name(),
           "attempt": t.state.attempt, "reason": t.reason, "created_ms": t.created_ms})
}

fn line(t: &TaskRow) -> String {
    let reason = t
        .reason
        .as_ref()
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    format!("{} {}{reason}", t.id, t.state.phase.name())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("koppa: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let state = state_dir(cli.state)?;
    if let Cmd::Vault(cmd) = cli.command {
        return vault(cmd, &Vault::open(&state.join("vault"))?, cli.json);
    }
    let engine = Engine::open(&state)?;
    // Commands that act on one task print it and report success or not.
    let outcome = |t: TaskRow, ok: bool| {
        println!(
            "{}",
            if cli.json {
                wire(&t).to_string()
            } else {
                line(&t)
            }
        );
        Ok(ExitCode::from(if ok { 0 } else { 3 }))
    };
    let succeeded = |t: &TaskRow| t.state.phase.name() == "succeeded";
    match cli.command {
        Cmd::Submit { file, key, queue } => {
            let submission = serde_json::from_str(&read_input(&file)?)?;
            let (id, new) = engine.submit(key.as_deref(), &submission)?;
            if queue {
                return outcome(engine.store()?.task(&id)?, true);
            }
            let t = match engine.drive(&id, Entry::Continue) {
                // Repeated while the first call still runs: report, do not wait.
                Err(e @ EngineError::Busy) if !new => {
                    eprintln!("koppa: {e}");
                    engine.store()?.task(&id)?
                }
                other => other?,
            };
            let ok = succeeded(&t);
            outcome(t, ok)
        }
        Cmd::List => {
            for t in engine.store()?.tasks()? {
                println!(
                    "{}",
                    if cli.json {
                        wire(&t).to_string()
                    } else {
                        line(&t)
                    }
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Inspect { id } => {
            let store = engine.store()?;
            let t = store.task(&id)?;
            let actions = store.actions(&id)?;
            let effects: Vec<Value> = actions.iter().filter_map(|a| a.wire()).collect();
            let denied = actions.len() - effects.len();
            let workspace = engine.workspace(&id);
            if cli.json {
                let v = json!({"task": wire(&t), "effects": effects, "denied": denied, "workspace": workspace});
                println!("{v}");
                return Ok(ExitCode::SUCCESS);
            }
            println!("{}", line(&t));
            println!(
                "objective  {}",
                t.submission["objective"].as_str().unwrap_or_default()
            );
            println!("attempt    {}", t.state.attempt);
            println!("workspace  {}", workspace.display());
            for e in &effects {
                let text = |k: &str| e[k].as_str().unwrap_or("-").to_string();
                println!(
                    "effect     {} {} {} {}",
                    text("id"),
                    text("tool"),
                    text("replay"),
                    text("status")
                );
            }
            println!("denied     {denied}");
            if t.state.phase.name() == "blocked" && t.state.open.is_some() {
                println!(
                    "next       check what happened, then: koppa resolve {id} applied|not-applied"
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Events { id, after } => {
            let store = engine.store()?;
            store.task(&id)?;
            let mut cursor = after;
            loop {
                let events = store.events(&id, cursor)?;
                let Some(last) = events.last() else {
                    return Ok(ExitCode::SUCCESS);
                };
                cursor = last.seq;
                events.iter().for_each(|e| println!("{}", e.wire()));
            }
        }
        Cmd::Resume { id } => {
            let t = engine.drive_if_idle(&id, Entry::Resume)?;
            let ok = succeeded(&t);
            outcome(t, ok)
        }
        Cmd::Pause { id } => outcome(engine.pause(&id)?, true),
        Cmd::Cancel { id } => {
            let (t, stopped) = engine.cancel(&id)?;
            if !stopped {
                eprintln!("koppa: its worker has not stopped yet");
            }
            let ok = stopped && t.state.phase.name() == "cancelled";
            outcome(t, ok)
        }
        Cmd::Resolve { id, outcome: said } => {
            let applied = said == "applied";
            let t = engine.drive_if_idle(&id, Entry::Resolve { applied })?;
            let ok = succeeded(&t);
            outcome(t, ok)
        }
        Cmd::Serve { listen } => server::serve(engine, listen).map(|()| ExitCode::SUCCESS),
        Cmd::Vault(_) => unreachable!("handled above"),
    }
}

fn vault(cmd: VaultCmd, vault: &Vault, as_json: bool) -> Result<ExitCode> {
    let reports = matches!(cmd, VaultCmd::Search { .. } | VaultCmd::Rebuild);
    match cmd {
        VaultCmd::Create {
            id,
            title,
            scope,
            source,
            link,
        } => {
            let body = read_input(&PathBuf::from("-"))?;
            vault.create(&Note {
                id,
                scope,
                source,
                links: link,
                title,
                body,
            })?;
        }
        VaultCmd::Read { id } => {
            let n = vault.read(&id)?;
            let back = vault.backlinks(&id)?;
            if as_json {
                println!(
                    "{}",
                    json!({"id": n.id, "scope": n.scope, "source": n.source, "title": n.title,
                           "body": n.body, "links": n.links, "backlinks": back})
                );
            } else {
                println!("# {}\n\n{}\n", n.title, n.body);
                println!(
                    "scope {} | source {} | links {:?} | linked from {:?}",
                    n.scope, n.source, n.links, back
                );
            }
        }
        VaultCmd::Link { from, to } => vault.link(&from, &to)?,
        VaultCmd::Search { query, scope } => {
            for (id, title) in vault.search(&query, scope.as_deref())? {
                println!(
                    "{}",
                    if as_json {
                        json!({"id": id, "title": title}).to_string()
                    } else {
                        format!("{id}  {title}")
                    }
                );
            }
        }
        VaultCmd::Rebuild => println!("indexed {} notes", vault.rebuild()?),
    }
    if reports {
        for problem in vault.problems()? {
            eprintln!("koppa: skipped {problem}");
        }
    }
    Ok(ExitCode::SUCCESS)
}
