//! Authoritative SQLite state. Every change is one transaction that loads the
//! task, asks the kernel, and writes state, event and effect intent together.
use crate::sha256_hex;
use koppa_domain::{decide, Class, Command, Decision, Finding, Phase, Rejection, Task};
use rusqlite::{
    params, Connection, ErrorCode, OpenFlags, OptionalExtension, Row, TransactionBehavior,
};
use serde_json::{json, Value};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: i64 = 1;
const SCHEMA: &str = "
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
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {}
            v => {
                return Err(StoreError::Corrupt(format!(
                    "unsupported schema version {v}"
                )))
            }
        }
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
    ) -> Result<(String, bool)> {
        // serde_json maps are sorted, so equal payloads hash equally.
        let text = submission.to_string();
        let identity = json!([submission, resource, criteria]).to_string();
        let hash = sha256_hex(identity.as_bytes());
        let id = format!("t-{}", &sha256_hex(key.as_bytes())[..16]);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT id, payload_hash FROM tasks WHERE key = ?1",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, old)) = existing {
            return if old == hash {
                Ok((id, false))
            } else {
                Err(StoreError::KeyConflict)
            };
        }
        let t = Task::new(criteria);
        tx.execute(
            "INSERT INTO tasks VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,NULL,0,?10,NULL)",
            params![
                id,
                key,
                hash,
                text,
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
        tx.commit()?;
        Ok((id, true))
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
        let problem = if check != "ok" {
            check
        } else if version != SCHEMA_VERSION {
            format!("schema version {version} instead of {SCHEMA_VERSION}")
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
