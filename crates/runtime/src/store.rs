//! Authoritative SQLite state. Every change is one transaction that loads the
//! task, asks the kernel, and writes state, event and effect intent together.
use crate::git::{Checkout, Origin};
use crate::sha256_hex;
use koppa_domain::{decide, Class, Command, Decision, Finding, Phase, Rejection, Task};
use koppa_harness::{Repository, Skill, Usage};
use rusqlite::{
    params, Connection, ErrorCode, OpenFlags, OptionalExtension, Row, TransactionBehavior,
};
use serde_json::{json, Value};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: i64 = 2;
const V1: &str = "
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
";

/// Skills as they were at submission, task worktrees and local telemetry.
const V2: &str = "
CREATE TABLE skills(
  task_id TEXT NOT NULL REFERENCES tasks(id), idx INTEGER NOT NULL, name TEXT NOT NULL,
  sha256 TEXT NOT NULL, text TEXT NOT NULL, PRIMARY KEY(task_id, idx)) STRICT;
CREATE TABLE worktrees(
  task_id TEXT PRIMARY KEY REFERENCES tasks(id), repo TEXT NOT NULL, base TEXT NOT NULL,
  git_dir TEXT, common_dir TEXT, files TEXT, records TEXT, state TEXT NOT NULL) STRICT;
CREATE TABLE steps(
  task_id TEXT NOT NULL REFERENCES tasks(id), step INTEGER NOT NULL, attempt INTEGER NOT NULL,
  kind TEXT NOT NULL, effect INTEGER, elapsed_ms INTEGER NOT NULL, failure TEXT,
  input_tokens INTEGER, output_tokens INTEGER, token_source TEXT NOT NULL,
  cost_microusd INTEGER, cost_source TEXT NOT NULL, PRIMARY KEY(task_id, step)) STRICT;
";

#[derive(Debug)]
pub enum StoreError {
    Rejected(Rejection),
    NotFound,
    KeyConflict,
    ResourceBusy,
    Corrupt(String),
    Sql(rusqlite::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Rejected(r) => write!(f, "rejected: {}", r.name()),
            StoreError::NotFound => write!(f, "no such task"),
            StoreError::KeyConflict => {
                write!(f, "idempotency key already used with a different payload")
            }
            StoreError::ResourceBusy => write!(f, "workspace is held by another task"),
            StoreError::Corrupt(what) => write!(f, "corrupt state: {what}"),
            StoreError::Sql(e) => write!(f, "database: {e}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sql(e)
    }
}
type Result<T> = std::result::Result<T, StoreError>;

/// Data recorded with a decision. Reasons are static categories, so events can
/// never carry prompts, paths, output or secrets.
pub enum Note<'a> {
    None,
    Intent {
        call: &'a Value,
        preimage: Option<&'a str>,
    },
    Denied {
        call: &'a Value,
        observation: &'a Value,
    },
    Observation(&'a Value),
    Unknown {
        observation: &'a Value,
        reason: &'static str,
    },
    Reason(&'static str),
}

/// What a task gets besides its submission, fixed when it is created.
#[derive(Clone, Debug, Default)]
pub struct Attached {
    pub skills: Vec<Skill>,
    pub origin: Option<Origin>,
}

/// A task's Git worktree. Its path is the task's workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Worktree {
    pub origin: Origin,
    pub state: WorktreeState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeState {
    /// Recorded, but nothing has worked in it: it may be created again.
    Planned,
    /// Holds the task's work: never created again.
    Ready(Checkout),
    Removed,
}

impl WorktreeState {
    pub fn name(&self) -> &'static str {
        match self {
            WorktreeState::Planned => "planned",
            WorktreeState::Ready(_) => "ready",
            WorktreeState::Removed => "removed",
        }
    }
}

/// Where a number comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    Reported,
    Estimated,
    #[default]
    Unavailable,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Reported => "reported",
            Source::Estimated => "estimated",
            Source::Unavailable => "unavailable",
        }
    }
}

/// Telemetry of one provider call, tool run or verification. Categories and
/// numbers only; it stays in this database.
#[derive(Clone, Debug, Default)]
pub struct Step {
    pub attempt: u64,
    pub kind: &'static str,
    pub effect: Option<u64>,
    pub elapsed: Duration,
    pub failure: Option<&'static str>,
    pub usage: Usage,
    pub token_source: Source,
    pub cost_source: Source,
}

#[derive(Clone, Debug)]
pub struct TaskRow {
    pub id: String,
    pub state: Task,
    pub submission: Value,
    pub resource: String,
    pub reason: Option<String>,
    pub created_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub seq: i64,
    pub task_id: String,
    pub kind: String,
    pub phase: String,
    pub attempt: u64,
    pub effect: Option<u64>,
    pub reason: Option<String>,
}

impl Event {
    /// `contracts/event.schema.json`.
    pub fn wire(&self) -> Value {
        json!({"version": 1, "task_id": self.task_id, "seq": self.seq, "kind": self.kind,
               "phase": self.phase, "attempt": self.attempt, "effect": self.effect,
               "reason": self.reason})
    }
}

/// One entry of the provider-visible history: an effect or a denied proposal.
#[derive(Clone, Debug)]
pub struct Action {
    pub task_id: String,
    pub effect: Option<u64>,
    pub attempt: u64,
    pub class: Option<Class>,
    pub status: String,
    pub call: Value,
    pub preimage: Option<String>,
    pub observation: Option<Value>,
}

impl Action {
    /// `contracts/effect.schema.json`; `None` for denied proposals.
    pub fn wire(&self) -> Option<Value> {
        Some(
            json!({"version": 1, "id": format!("{}/{}", self.task_id, self.effect?),
                    "attempt": self.attempt, "replay": self.class?.name(), "status": self.status,
                    "tool": self.call["tool"]}),
        )
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Prompts and tool calls live in these files. SQLite copies the mode to its WAL.
fn create_private(path: &Path, new: bool) -> Result<()> {
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .create_new(new)
        .mode(0o600)
        .open(path)
        .map(drop)
        .map_err(|e| StoreError::Corrupt(format!("cannot create {}: {e}", path.display())))
}

pub struct Store {
    conn: Connection,
}

const TASK_COLUMNS: &str =
    "id, submission, resource, reason, created_ms, phase, attempt, effects, \
                            open, cancelling, criteria";

fn task_row(r: &Row<'_>) -> rusqlite::Result<Result<TaskRow>> {
    let phase: String = r.get(5)?;
    let open: Option<String> = r.get(8)?;
    let submission: String = r.get(1)?;
    let id: String = r.get(0)?;
    let corrupt = |what: &str| Ok(Err(StoreError::Corrupt(format!("{what} of task {id}"))));
    let Some(phase) = Phase::parse(&phase) else {
        return corrupt("phase");
    };
    let open = match open.as_deref().map(Class::parse) {
        Some(None) => return corrupt("open effect"),
        Some(some) => some,
        None => None,
    };
    let Ok(submission) = serde_json::from_str(&submission) else {
        return corrupt("submission");
    };
    Ok(Ok(TaskRow {
        state: Task {
            phase,
            attempt: r.get(6)?,
            effects: r.get(7)?,
            open,
            cancelling: r.get(9)?,
            criteria: r.get(10)?,
        },
        submission,
        resource: r.get(2)?,
        reason: r.get(3)?,
        created_ms: r.get(4)?,
        id,
    }))
}

/// serde_json maps are sorted, so equal payloads hash equally.
fn payload_hash(submission: &Value, resource: Option<&str>, criteria: u64) -> String {
    sha256_hex(
        json!([submission, resource, criteria])
            .to_string()
            .as_bytes(),
    )
}

fn existing(conn: &Connection, key: &str, hash: &str) -> Result<Option<String>> {
    let found: Option<(String, String)> = conn
        .query_row(
            "SELECT id, payload_hash FROM tasks WHERE key = ?1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match found {
        Some((_, old)) if old != hash => Err(StoreError::KeyConflict),
        found => Ok(found.map(|(id, _)| id)),
    }
}

fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| StoreError::Corrupt("path is not UTF-8".into()))
}

fn load(conn: &Connection, id: &str) -> Result<TaskRow> {
    let sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1");
    conn.prepare_cached(&sql)?
        .query_row([id], task_row)
        .optional()?
        .ok_or(StoreError::NotFound)?
}

impl Store {
    pub fn open(path: &Path) -> Result<Store> {
        create_private(path, false)?;
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(10))?;
        // SQLite does not apply the busy timeout to this switch, so two first
        // uses at the same moment would fail each other.
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Err(e) = conn.pragma_update(None, "journal_mode", "WAL") {
            let busy = e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy);
            if !busy || Instant::now() > deadline {
                return Err(e.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let version = |c: &Connection| c.pragma_query_value(None, "user_version", |r| r.get(0));
        // Every reader opens the database, so that must not need the write lock.
        if version(&conn)? == SCHEMA_VERSION {
            return Ok(Store { conn });
        }
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match version(&tx)? {
            0 => tx.execute_batch(&[V1, V2].concat())?,
            1 => tx.execute_batch(V2)?,
            SCHEMA_VERSION => {}
            v => {
                return Err(StoreError::Corrupt(format!(
                    "unsupported schema version {v}"
                )))
            }
        }
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(Store { conn })
    }

    /// Create a task, or return the existing one for a repeated key.
    pub fn submit(
        &mut self,
        key: &str,
        submission: &Value,
        resource: Option<&str>,
        criteria: u64,
        attached: &Attached,
    ) -> Result<(String, bool)> {
        let hash = payload_hash(submission, resource, criteria);
        let id = format!("t-{}", &sha256_hex(key.as_bytes())[..16]);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(id) = existing(&tx, key, &hash)? {
            return Ok((id, false));
        }
        let t = Task::new(criteria);
        tx.execute(
            "INSERT INTO tasks VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,NULL,0,?10,NULL)",
            params![
                id,
                key,
                hash,
                submission.to_string(),
                resource.unwrap_or(&id),
                now_ms(),
                t.phase.name(),
                t.attempt,
                t.effects,
                criteria
            ],
        )?;
        tx.execute(
            "INSERT INTO events(task_id, kind, phase, attempt, at_ms) VALUES(?1,'submit',?2,0,?3)",
            params![id, t.phase.name(), now_ms()],
        )?;
        for (i, skill) in attached.skills.iter().enumerate() {
            tx.execute(
                "INSERT INTO skills VALUES(?1,?2,?3,?4,?5)",
                params![
                    id,
                    i as i64,
                    skill.name,
                    sha256_hex(skill.text.as_bytes()),
                    skill.text
                ],
            )?;
        }
        if let Some(origin) = &attached.origin {
            tx.execute(
                "INSERT INTO worktrees VALUES(?1,?2,?3,NULL,NULL,NULL,NULL,'planned')",
                params![id, text(&origin.repo)?, origin.base],
            )?;
        }
        tx.commit()?;
        Ok((id, true))
    }

    /// The task this key already created, if any.
    pub fn find(
        &self,
        key: &str,
        submission: &Value,
        resource: Option<&str>,
        criteria: u64,
    ) -> Result<Option<String>> {
        existing(
            &self.conn,
            key,
            &payload_hash(submission, resource, criteria),
        )
    }

    /// The task's skills, checked against the digest taken at submission.
    pub fn skills(&self, id: &str) -> Result<Vec<Skill>> {
        let mut q = self
            .conn
            .prepare("SELECT name, sha256, text FROM skills WHERE task_id = ?1 ORDER BY idx")?;
        let rows = q.query_map([id], |r| {
            let skill = Skill {
                name: r.get(0)?,
                text: r.get(2)?,
            };
            Ok((skill, r.get::<_, String>(1)?))
        })?;
        rows.map(|r| {
            let (skill, digest) = r?;
            if sha256_hex(skill.text.as_bytes()) != digest {
                return Err(StoreError::Corrupt(format!("skill {}", skill.name)));
            }
            Ok(skill)
        })
        .collect()
    }

    pub fn worktree(&self, id: &str) -> Result<Option<Worktree>> {
        let row = self
            .conn
            .query_row(
                "SELECT repo, base, git_dir, common_dir, state, files, records FROM worktrees WHERE task_id = ?1",
                [id],
                |r| {
                    let path = |i| r.get::<_, Option<String>>(i).map(|p| p.map(PathBuf::from));
                    let origin = Origin {
                        repo: r.get::<_, String>(0)?.into(),
                        base: r.get(1)?,
                    };
                    let seen: (Option<String>, Option<String>) = (r.get(5)?, r.get(6)?);
                    Ok((
                        origin,
                        path(2)?,
                        path(3)?,
                        r.get::<_, String>(4)?,
                        seen.0.zip(seen.1),
                    ))
                },
            )
            .optional()?;
        let Some((origin, git_dir, common_dir, state, seen)) = row else {
            return Ok(None);
        };
        let state = match (state.as_str(), git_dir, common_dir, seen) {
            ("planned", ..) => WorktreeState::Planned,
            ("removed", ..) => WorktreeState::Removed,
            ("ready", Some(git_dir), Some(common_dir), Some((files, records))) => {
                let base = origin.base.clone();
                let repository = Repository {
                    git_dir,
                    common_dir,
                    base,
                };
                WorktreeState::Ready(Checkout {
                    repository,
                    files,
                    records,
                })
            }
            _ => return Err(StoreError::Corrupt(format!("worktree of task {id}"))),
        };
        Ok(Some(Worktree { origin, state }))
    }

    pub fn set_worktree(&self, id: &str, state: &WorktreeState) -> Result<()> {
        let (git, common, files, records) = match state {
            WorktreeState::Ready(c) => (
                Some(text(&c.repository.git_dir)?),
                Some(text(&c.repository.common_dir)?),
                Some(&c.files),
                Some(&c.records),
            ),
            _ => (None, None, None, None),
        };
        self.conn.execute(
            "UPDATE worktrees SET state=?2, git_dir=?3, common_dir=?4, files=?5, records=?6 WHERE task_id=?1",
            params![id, state.name(), git, common, files, records],
        )?;
        Ok(())
    }

    /// Best effort by design: a crash can lose the last step, never a task.
    pub fn record_step(&self, id: &str, s: &Step) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO steps VALUES(?1, (SELECT count(*) + 1 FROM steps WHERE task_id = ?1), \
                 ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )?
            .execute(params![
                id,
                s.attempt,
                s.kind,
                s.effect,
                s.elapsed.as_millis() as i64,
                s.failure,
                s.usage.input_tokens,
                s.usage.output_tokens,
                s.token_source.name(),
                s.usage.cost_microusd,
                s.cost_source.name()
            ])?;
        Ok(())
    }

    /// `contracts/step.schema.json`, oldest first.
    pub fn steps(&self, id: &str) -> Result<Vec<Value>> {
        let mut q = self.conn.prepare(
            "SELECT step, attempt, kind, effect, elapsed_ms, failure, input_tokens, \
             output_tokens, token_source, cost_microusd, cost_source FROM steps \
             WHERE task_id = ?1 ORDER BY step",
        )?;
        let rows = q.query_map([id], |r| {
            let number = |i| r.get::<_, Option<u64>>(i);
            let string = |i| r.get::<_, Option<String>>(i);
            Ok(
                json!({"version": 1, "task_id": id, "step": number(0)?, "attempt": number(1)?,
                      "kind": string(2)?, "effect": number(3)?, "elapsed_ms": number(4)?,
                      "failure": string(5)?, "input_tokens": number(6)?,
                      "output_tokens": number(7)?, "token_source": string(8)?,
                      "cost_microusd": number(9)?, "cost_source": string(10)?}),
            )
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The only way task state changes.
    pub fn apply(&mut self, id: &str, command: Command, note: Note<'_>) -> Result<Decision> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row = load(&tx, id)?;
        let before = row.state;
        let decision = decide(before, command).map_err(StoreError::Rejected)?;
        let after = decision.task();

        if after.phase.terminal() {
            tx.execute("DELETE FROM leases WHERE task_id = ?1", [id])?;
        } else if after.phase == Phase::Running {
            tx.execute(
                "INSERT INTO leases VALUES(?1, ?2) ON CONFLICT DO NOTHING",
                [&row.resource, id],
            )?;
            let holder: String = tx.query_row(
                "SELECT task_id FROM leases WHERE resource = ?1",
                [&row.resource],
                |r| r.get(0),
            )?;
            if holder != id {
                return Err(StoreError::ResourceBusy);
            }
        }

        let reason = match note {
            Note::Reason(r) | Note::Unknown { reason: r, .. } => Some(r),
            _ if after.phase == Phase::Blocked && after.open.is_some() => Some("effect_unknown"),
            _ => None,
        };
        tx.prepare_cached(
            "UPDATE tasks SET phase=?2, attempt=?3, effects=?4, open=?5, cancelling=?6, reason=?7 \
             WHERE id=?1",
        )?
        .execute(params![
            id,
            after.phase.name(),
            after.attempt,
            after.effects,
            after.open.map(Class::name),
            after.cancelling,
            reason
        ])?;

        let touched = after.effects > before.effects || before.open.is_some();
        tx.prepare_cached(
            "INSERT INTO events(task_id, kind, phase, attempt, effect, reason, at_ms) \
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
        )?
        .execute(params![
            id,
            command.name(),
            after.phase.name(),
            after.attempt,
            touched.then_some(after.effects),
            reason,
            now_ms()
        ])?;

        const ADD: &str = "INSERT INTO actions VALUES(?1, \
            (SELECT count(*) FROM actions WHERE task_id = ?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
        if after.effects > before.effects {
            let Note::Intent { call, preimage } = note else {
                return Err(StoreError::Corrupt(
                    "effect proposed without an intent".into(),
                ));
            };
            tx.prepare_cached(ADD)?.execute(params![
                id,
                after.effects,
                after.attempt,
                after.open.map(Class::name),
                "open",
                call.to_string(),
                preimage,
                None::<String>
            ])?;
        } else if let Note::Denied { call, observation } = note {
            tx.prepare_cached(ADD)?.execute(params![
                id,
                None::<u64>,
                after.attempt,
                None::<String>,
                "denied",
                call.to_string(),
                None::<String>,
                observation.to_string()
            ])?;
        } else if before.open.is_some() {
            let applied = matches!(
                command,
                Command::Observe { known: true, .. }
                    | Command::Resolve { applied: true, .. }
                    | Command::Reconcile {
                        finding: Finding::Applied,
                        ..
                    }
            );
            let status = match (after.open, after.phase) {
                (Some(_), Phase::Blocked) => "unknown",
                (Some(_), _) => "open",
                (None, Phase::Cancelled) if !applied => "abandoned",
                (None, _) => "done",
            };
            let observation = match note {
                Note::Observation(v) | Note::Unknown { observation: v, .. } => Some(v.to_string()),
                _ => None,
            };
            tx.prepare_cached(
                "UPDATE actions SET status=?3, attempt=?4, observation=coalesce(?5, observation) \
                 WHERE task_id=?1 AND effect=?2",
            )?
            .execute(params![
                id,
                after.effects,
                status,
                after.attempt,
                observation
            ])?;
        }
        tx.commit()?;
        Ok(decision)
    }

    pub fn task(&self, id: &str) -> Result<TaskRow> {
        load(&self.conn, id)
    }

    pub fn tasks(&self) -> Result<Vec<TaskRow>> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM tasks ORDER BY rowid");
        let mut q = self.conn.prepare(&sql)?;
        let rows = q.query_map([], task_row)?;
        rows.map(|r| r?).collect()
    }

    /// Tasks from `offset` on, oldest first. A page ends early once it is large,
    /// so ask again until one is empty.
    pub fn page(&self, offset: usize) -> Result<Vec<TaskRow>> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM tasks ORDER BY rowid LIMIT 100 OFFSET ?1");
        let mut q = self.conn.prepare(&sql)?;
        let (mut page, mut bytes) = (Vec::new(), 0);
        for row in q.query_map([offset], task_row)? {
            let row = row??;
            bytes += row.submission.to_string().len();
            page.push(row);
            if bytes > 4 << 20 {
                break;
            }
        }
        Ok(page)
    }

    /// Committed events after `cursor`, oldest first.
    pub fn events(&self, id: &str, cursor: i64) -> Result<Vec<Event>> {
        let mut q = self.conn.prepare_cached(
            "SELECT seq, task_id, kind, phase, attempt, effect, reason FROM events \
             WHERE task_id = ?1 AND seq > ?2 ORDER BY seq LIMIT 1000",
        )?;
        let rows = q.query_map(params![id, cursor], |r| {
            Ok(Event {
                seq: r.get(0)?,
                task_id: r.get(1)?,
                kind: r.get(2)?,
                phase: r.get(3)?,
                attempt: r.get(4)?,
                effect: r.get(5)?,
                reason: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The open effect's record, as committed with its intent.
    pub fn open_action(&self, id: &str) -> Result<Action> {
        let open = |a: &Action| matches!(a.status.as_str(), "open" | "unknown");
        let last = self.actions(id)?.into_iter().rev().find(open);
        last.ok_or_else(|| StoreError::Corrupt("open effect has no intent".into()))
    }

    pub fn actions(&self, id: &str) -> Result<Vec<Action>> {
        let mut q = self.conn.prepare_cached(
            "SELECT effect, attempt, class, status, call, preimage, observation FROM actions \
             WHERE task_id = ?1 ORDER BY idx",
        )?;
        let rows = q.query_map([id], |r| {
            let parse = |s: String| serde_json::from_str(&s).unwrap_or(Value::Null);
            Ok(Action {
                task_id: id.to_string(),
                effect: r.get(0)?,
                attempt: r.get(1)?,
                class: r
                    .get::<_, Option<String>>(2)?
                    .and_then(|c| Class::parse(&c)),
                status: r.get(3)?,
                call: parse(r.get(4)?),
                preimage: r.get(5)?,
                observation: r.get::<_, Option<String>>(6)?.map(parse),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Consistent copy taken by SQLite itself; `dest` must not exist.
    pub fn backup(&self, dest: &Path) -> Result<()> {
        let Some(dest) = dest.to_str() else {
            return Err(StoreError::Corrupt("backup path is not UTF-8".into()));
        };
        // SQLite accepts an empty file, which lets us choose the mode.
        create_private(Path::new(dest), true)?;
        if let Err(e) = self.conn.execute("VACUUM INTO ?1", [dest]) {
            // Ours, and useless: do not make a retry fail on it.
            let _ = std::fs::remove_file(dest);
            return Err(e.into());
        }
        Ok(())
    }

    /// Verify a database file read-only, before trusting it.
    pub fn verify(path: &Path) -> Result<()> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let check: String = conn.pragma_query_value(None, "integrity_check", |r| r.get(0))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let orphans: bool = conn.prepare("PRAGMA foreign_key_check")?.exists([])?;
        // Older backups are migrated when they are opened.
        let problem = if check != "ok" {
            check
        } else if !(1..=SCHEMA_VERSION).contains(&version) {
            format!("schema version {version} instead of 1 to {SCHEMA_VERSION}")
        } else if orphans {
            "rows without their task".into()
        } else {
            return Ok(());
        };
        Err(StoreError::Corrupt(problem))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_and_reading_do_not_wait_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sqlite");
        let mut writer = Store::open(&path).unwrap();
        let tx = writer
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate);
        let start = Instant::now();
        let reader = Store::open(&path).unwrap();
        assert!(matches!(reader.task("t-1"), Err(StoreError::NotFound)));
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(tx);
    }

    #[test]
    fn integrity_durability_settings_are_in_force() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(&dir.path().join("s.sqlite")).unwrap();
        for (pragma, wanted) in [("synchronous", 2), ("foreign_keys", 1)] {
            let value = s
                .conn
                .pragma_query_value(None, pragma, |r| r.get::<_, i64>(0));
            assert_eq!(value.unwrap(), wanted, "{pragma}");
        }
        let mode = s
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0));
        assert_eq!(mode.unwrap(), "wal");
    }
}
