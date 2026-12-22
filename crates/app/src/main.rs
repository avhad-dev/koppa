//! `koppa`: command line and local server over one runtime.
#![forbid(unsafe_code)]

/// Like `println!`, but nobody reading the output any more is no reason to panic.
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = crate::print(format!("{}\n", format_args!($($arg)*)).as_bytes());
    }};
}

mod remote;
mod server;

use clap::{Parser, Subcommand};
use koppa_runtime::engine::{Engine, EngineError, Entry};
use koppa_runtime::store::TaskRow;
use koppa_runtime::{backup, confine};
use koppa_vault::{Note, Vault};
use serde_json::{json, Value};
use std::error::Error;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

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
    /// Use a running server instead of local state, e.g. https://localhost:8443.
    /// Works with submit, list, inspect, events, resume and cancel.
    #[arg(long, global = true)]
    server: Option<String>,
    /// PEM file with the only certificate authority to trust for --server
    #[arg(long, global = true, requires = "server")]
    ca: Option<PathBuf>,
    /// File with the owner token for --server [default: <state>/token]
    #[arg(long, global = true, requires = "server")]
    token_file: Option<PathBuf>,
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
    /// Run a submission once per period, however often this is called.
    /// Meant for cron or a systemd timer.
    Schedule {
        /// Names the schedule; together with the period it identifies one task
        name: String,
        file: PathBuf,
        /// Period length in seconds
        #[arg(long)]
        every: u64,
        /// Unix time to use instead of the clock
        #[arg(long)]
        now: Option<u64>,
    },
    /// Print what a task changed in its Git worktree, as a patch
    Diff {
        id: String,
        /// Include files that Git ignores
        #[arg(long)]
        ignored: bool,
    },
    /// Delete an ended task's workspace; its records are kept.
    /// Refuses if that would lose anything, or if it cannot tell.
    Cleanup {
        id: String,
        /// Delete all of that too
        #[arg(long)]
        discard: bool,
    },
    /// Copy tasks, events, notes and skills to a new directory
    Backup { dest: PathBuf },
    /// Create the state directory from a backup; it must not exist yet
    Restore { source: PathBuf },
    /// Serve the authenticated HTTP API on a loopback address
    Serve {
        #[arg(long, default_value = "127.0.0.1:7433")]
        listen: SocketAddr,
    },
    /// Markdown skills that submissions can select
    #[command(subcommand)]
    Skill(SkillCmd),
    /// Linked Markdown notes
    #[command(subcommand)]
    Vault(VaultCmd),
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Install <name>.md
    Add {
        file: PathBuf,
        /// Replace an installed skill of the same name
        #[arg(long)]
        replace: bool,
    },
    List,
    Show {
        name: String,
    },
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

/// Returns whether anybody still reads the output.
fn print(bytes: &[u8]) -> bool {
    let mut out = std::io::stdout().lock();
    match out.write_all(bytes).and_then(|()| out.flush()) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => false,
        Err(e) => {
            // A full disk, say. Success would be a lie.
            koppa_runtime::warning!("cannot write the output: {e}");
            std::process::exit(1)
        }
    }
}

/// End the program when nobody reads the output any more. `print` only notices
/// at the next line, which can be hours away.
fn end_with_reader() {
    use rustix::event::{poll, PollFd, PollFlags};
    std::thread::spawn(|| {
        let out = std::io::stdout();
        // Asks for nothing, because errors are always reported.
        let mut fds = [PollFd::new(&out, PollFlags::empty())];
        while matches!(poll(&mut fds, None), Ok(_) | Err(rustix::io::Errno::INTR)) {
            let seen = fds[0].revents();
            if seen.intersects(PollFlags::ERR | PollFlags::HUP) {
                std::process::exit(0);
            }
            if !seen.is_empty() {
                return; // Cannot be watched.
            }
        }
    });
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
    // Inside the sandbox this binary only limits itself and becomes the command.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == confine::SUBCOMMAND) {
        return ExitCode::from(confine::main(&args[1..]) as u8);
    }
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            koppa_runtime::warning!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let state = state_dir(cli.state)?;
    if let Some(server) = &cli.server {
        let token = cli.token_file.unwrap_or_else(|| state.join("token"));
        let remote = remote::Remote::new(server, cli.ca.as_deref(), &token)?;
        return over_http(cli.command, &remote, cli.json);
    }
    if let Cmd::Vault(cmd) = cli.command {
        return vault(cmd, &Vault::open(&state.join("vault"))?, cli.json);
    }
    if let Cmd::Restore { source } = &cli.command {
        backup::restore(source, &state)?;
        return Ok(ExitCode::SUCCESS);
    }
    let engine = Engine::open(&state, std::env::current_exe()?)?;
    // Commands that act on one task print it and report success or not.
    let outcome = |t: TaskRow, ok: bool| {
        say!(
            "{}",
            if cli.json {
                wire(&t).to_string()
            } else {
                line(&t)
            }
        );
        Ok(ExitCode::from(if ok { 0 } else { 3 }))
    };
    // A request that has to wait must not act on a later state of the task.
    let as_seen = |id: &str, entry| {
        let seen = engine.store()?.task(id)?.state;
        engine.drive_if_idle(id, entry, seen)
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
                    koppa_runtime::warning!("{e}");
                    engine.store()?.task(&id)?
                }
                other => other?,
            };
            let ok = succeeded(&t);
            outcome(t, ok)
        }
        Cmd::List => {
            for t in engine.store()?.tasks()? {
                say!(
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
            let steps = store.steps(&id)?;
            let skills: Vec<String> = store.skills(&id)?.into_iter().map(|s| s.name).collect();
            let worktree = store.worktree(&id)?.map(
                |w| json!({"repo": w.origin.repo, "base": w.origin.base, "state": w.state.name()}),
            );
            if cli.json {
                let v = json!({"task": wire(&t), "effects": effects, "denied": denied,
                               "workspace": workspace, "worktree": worktree, "skills": skills,
                               "steps": steps});
                say!("{v}");
                return Ok(ExitCode::SUCCESS);
            }
            say!("{}", line(&t));
            say!(
                "objective  {}",
                t.submission["objective"].as_str().unwrap_or_default()
            );
            say!("attempt    {}", t.state.attempt);
            say!("workspace  {}", workspace.display());
            if let Some(w) = &worktree {
                let text = |k: &str| w[k].as_str().unwrap_or("-");
                say!(
                    "worktree   {} of {} at {}",
                    text("state"),
                    text("repo"),
                    text("base")
                );
            }
            if !skills.is_empty() {
                say!("skills     {}", skills.join(", "));
            }
            for e in &effects {
                let text = |k: &str| e[k].as_str().unwrap_or("-").to_string();
                say!(
                    "effect     {} {} {} {}",
                    text("id"),
                    text("tool"),
                    text("replay"),
                    text("status")
                );
            }
            say!("denied     {denied}");
            steps.iter().for_each(|s| say!("{}", step_line(s)));
            if t.state.phase.name() == "blocked" && t.state.open.is_some() {
                say!(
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
                for e in &events {
                    if !print(format!("{}\n", e.wire()).as_bytes()) {
                        return Ok(ExitCode::SUCCESS);
                    }
                }
            }
        }
        Cmd::Resume { id } => {
            let t = as_seen(&id, Entry::Resume)?;
            let ok = succeeded(&t);
            outcome(t, ok)
        }
        Cmd::Pause { id } => outcome(engine.pause(&id)?, true),
        Cmd::Cancel { id } => {
            let (t, stopped) = engine.cancel(&id)?;
            if !stopped {
                koppa_runtime::warning!("its worker has not stopped yet");
            }
            let ok = stopped && t.state.phase.name() == "cancelled";
            outcome(t, ok)
        }
        Cmd::Resolve { id, outcome: said } => {
            let applied = said == "applied";
            let t = as_seen(&id, Entry::Resolve { applied })?;
            let ok = succeeded(&t);
            outcome(t, ok)
        }
        Cmd::Schedule {
            name,
            file,
            every,
            now,
        } => {
            let clock = || {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
            };
            let now = now.map_or_else(clock, Ok)?;
            let submission = serde_json::from_str(&read_input(&file)?)?;
            let (id, _) = engine.submit_occurrence(&name, every, now, &submission)?;
            // Also continues an earlier call for this period that was interrupted.
            match as_seen(&id, Entry::Continue) {
                Err(EngineError::Busy) => outcome(engine.store()?.task(&id)?, true),
                other => {
                    let t = other?;
                    let ok = succeeded(&t);
                    outcome(t, ok)
                }
            }
        }
        Cmd::Diff { id, ignored } => {
            let patch = engine.diff(&id, ignored)?;
            patch
                .notes
                .iter()
                .for_each(|n| koppa_runtime::warning!("{n}"));
            if patch.bytes.is_empty() && engine.changed(&id)? {
                koppa_runtime::warning!(
                    "Git shows no difference, but files changed in {}",
                    engine.workspace(&id).display()
                );
            }
            print(&patch.bytes);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Cleanup { id, discard } => {
            engine.cleanup(&id, discard)?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Skill(cmd) => skill(cmd, &engine),
        Cmd::Backup { dest } => {
            backup::backup(&engine, &dest)?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Serve { listen } => server::serve(engine, listen).map(|()| ExitCode::SUCCESS),
        Cmd::Vault(_) | Cmd::Restore { .. } => unreachable!("handled above"),
    }
}

/// Says where each number comes from; an unknown one is never shown as zero.
fn step_line(s: &Value) -> String {
    let number = |k: &str| s[k].as_u64().map_or("?".into(), |n| n.to_string());
    let text = |k: &str| s[k].as_str().unwrap_or("-");
    let tokens = match text("token_source") {
        "unavailable" => "tokens unavailable".into(),
        source => format!(
            "tokens {} in {} out ({source})",
            number("input_tokens"),
            number("output_tokens")
        ),
    };
    let cost = match text("cost_source") {
        "unavailable" => "cost unavailable".into(),
        source => format!("cost {} microusd ({source})", number("cost_microusd")),
    };
    let mut line = format!(
        "step       {} attempt {} {} {} ms",
        number("step"),
        number("attempt"),
        text("kind"),
        number("elapsed_ms")
    );
    if text("kind") == "provider" {
        line += &format!(", {tokens}, {cost}");
    }
    if let Some(failure) = s["failure"].as_str() {
        line += &format!(", failed: {failure}");
    }
    line
}

fn skill(cmd: SkillCmd, engine: &Engine) -> Result<ExitCode> {
    match cmd {
        SkillCmd::Add { file, replace } => {
            let name = file
                .file_name()
                .and_then(|f| f.to_str())
                .and_then(|f| f.strip_suffix(".md"))
                .ok_or("a skill file is named <name>.md")?;
            engine.add_skill(name, &read_input(&file)?, replace)?;
        }
        SkillCmd::List => engine.skills()?.iter().for_each(|n| say!("{n}")),
        SkillCmd::Show { name } => drop(print(engine.skill(&name)?.text.as_bytes())),
    }
    Ok(ExitCode::SUCCESS)
}

fn over_http(command: Cmd, remote: &remote::Remote, as_json: bool) -> Result<ExitCode> {
    let show = |t: &Value| {
        let text = |k: &str| t[k].as_str().unwrap_or("-").to_string();
        let reason = t["reason"]
            .as_str()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        say!(
            "{}",
            if as_json {
                t.to_string()
            } else {
                format!("{} {}{reason}", text("id"), text("phase"))
            }
        );
    };
    let outcome = |t: Value, wanted: &str| {
        show(&t);
        Ok(ExitCode::from(if t["phase"] == wanted { 0 } else { 3 }))
    };
    match command {
        Cmd::Submit {
            file,
            key: Some(key),
            queue: false,
        } => {
            let submission = serde_json::from_str(&read_input(&file)?)?;
            let task = remote.submit(&key, &submission)?;
            let id = task["id"].as_str().ok_or("server sent no task id")?;
            outcome(remote.settled(id, None)?, "succeeded")
        }
        Cmd::Submit { .. } => Err("over --server, submit needs --key and cannot --queue".into()),
        Cmd::List => {
            remote.list()?.iter().for_each(show);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Inspect { id } => {
            show(&remote.task(&id)?);
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Events { id, after } => {
            remote.events(&id, after, end_with_reader, |e| {
                if !print(format!("{e}\n").as_bytes()) {
                    std::process::exit(0);
                }
            })?;
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Resume { id } => {
            let (before, _) = remote.act(&id, "resume")?;
            outcome(
                remote.settled(&id, before["attempt"].as_u64())?,
                "succeeded",
            )
        }
        Cmd::Cancel { id } => {
            let (task, stopped) = remote.act(&id, "cancel")?;
            if !stopped {
                koppa_runtime::warning!("its worker has not stopped yet");
            }
            outcome(task, if stopped { "cancelled" } else { "" })
        }
        _ => Err("this command is not available over --server".into()),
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
                say!(
                    "{}",
                    json!({"id": n.id, "scope": n.scope, "source": n.source, "title": n.title,
                           "body": n.body, "links": n.links, "backlinks": back})
                );
            } else {
                say!("# {}\n\n{}\n", n.title, n.body);
                say!(
                    "scope {} | source {} | links {:?} | linked from {:?}",
                    n.scope,
                    n.source,
                    n.links,
                    back
                );
            }
        }
        VaultCmd::Link { from, to } => vault.link(&from, &to)?,
        VaultCmd::Search { query, scope } => {
            for (id, title) in vault.search(&query, scope.as_deref())? {
                say!(
                    "{}",
                    if as_json {
                        json!({"id": id, "title": title}).to_string()
                    } else {
                        format!("{id}  {title}")
                    }
                );
            }
        }
        VaultCmd::Rebuild => say!("indexed {} notes", vault.rebuild()?),
    }
    if reports {
        for problem in vault.problems()? {
            koppa_runtime::warning!("skipped {problem}");
        }
    }
    Ok(ExitCode::SUCCESS)
}
