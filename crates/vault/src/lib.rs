//! Optional knowledge vault. Markdown files are authoritative and can be edited
//! by hand or by other tools; the SQLite index is derived and disposable.
//! Notes are knowledge, never authority.
#![forbid(unsafe_code)]

use rusqlite::{params, Connection, TransactionBehavior};
use std::collections::BTreeMap;
use std::fs::{DirBuilder, File};
use std::io::{Error, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Bump to discard indexes built by older code.
const INDEX_VERSION: i64 = 2;
const INDEX: &str = "
DROP TABLE IF EXISTS files; DROP TABLE IF EXISTS notes; DROP TABLE IF EXISTS links;
CREATE TABLE files(id TEXT PRIMARY KEY, stamp TEXT NOT NULL, problem TEXT) STRICT;
CREATE VIRTUAL TABLE notes USING fts5(id UNINDEXED, scope UNINDEXED, title, body);
CREATE TABLE links(source TEXT NOT NULL, target TEXT NOT NULL, PRIMARY KEY(source, target)) STRICT;
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub id: String,
    /// `global`, `project:<name>` or `task:<id>`.
    pub scope: String,
    /// Where the claim came from, for example `owner` or `task:t-1`.
    pub source: String,
    pub links: Vec<String>,
    pub title: String,
    pub body: String,
}

/// Metadata as far as Koppa understands it, which is a small part of YAML.
/// Everything else in the block belongs to the owner and is never rewritten.
#[derive(Default)]
struct Meta {
    scope: Option<String>,
    source: Option<String>,
    links: Vec<String>,
    /// Lines from the `links` key up to the next key; empty if there is none.
    links_at: std::ops::Range<usize>,
    /// Line of the closing `---`.
    end: usize,
}

/// A one-line YAML scalar without its quotes and trailing comment.
fn scalar(s: &str) -> Option<String> {
    let s = s.trim();
    let quoted = |quote: char, escape: &str| {
        let rest = s.strip_prefix(quote)?;
        let (mut text, mut chars) = (String::new(), rest.char_indices());
        while let Some((i, c)) = chars.next() {
            if rest[i..].starts_with(escape) {
                // Only escaped quotes and backslashes; the rest is not ours.
                let next = chars.next()?.1;
                if next != quote && next != '\\' {
                    return None;
                }
                text.push(next);
            } else if c == quote {
                let after = &rest[i + 1..];
                let comment =
                    after.starts_with(char::is_whitespace) && after.trim_start().starts_with('#');
                return (after.trim().is_empty() || comment).then_some(text);
            } else {
                text.push(c);
            }
        }
        None
    };
    match s.chars().next()? {
        '\'' => quoted('\'', "\'\'"),
        '"' => quoted('"', "\\"),
        '#' => None,
        _ => {
            let comment = s.match_indices('#').map(|(i, _)| i);
            let mut comment = comment.filter(|i| s[..*i].ends_with(char::is_whitespace));
            Some(s[..comment.next().unwrap_or(s.len())].trim_end().into())
        }
    }
}

/// Write a scalar so that `scalar`, and YAML, read back the same text.
fn quote(s: &str) -> String {
    // Bare, YAML would not take these for text.
    let special = ["true", "false", "null", "yes", "no", "on", "off", "y", "n"];
    let special = special.contains(&s.to_lowercase().as_str());
    let plain = |c: char| c.is_alphanumeric() || "_-./@+() ".contains(c);
    let word = s.chars().next().is_some_and(char::is_alphabetic) && !s.ends_with(' ');
    // `project:x` is plain, `a: b` and a final colon are not.
    let parts: Vec<_> = s.split(':').collect();
    let colons = parts[1..]
        .iter()
        .all(|p| p.starts_with(char::is_alphanumeric));
    if !special && word && colons && parts.iter().all(|p| p.chars().all(plain)) {
        s.into()
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

fn split_key(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    let top = key.starts_with(|c: char| !c.is_whitespace() && c != '-' && c != '#');
    top.then_some((key.trim_end(), value))
}

impl Meta {
    fn parse(lines: &[&str]) -> std::result::Result<Meta, &'static str> {
        let mut open = lines.iter().map(|l| l.trim_end());
        if open.next() != Some("---") {
            return Err("missing metadata");
        }
        let end = open.position(|l| l == "---");
        let end = end.ok_or("unterminated metadata")? + 1;
        let mut meta = Meta {
            end,
            ..Meta::default()
        };
        for (i, line) in lines[..end].iter().enumerate().skip(1) {
            let Some((key, value)) = split_key(line) else {
                continue;
            };
            match key {
                "scope" => meta.scope = scalar(value),
                "source" => meta.source = scalar(value),
                "links" => {
                    let more = lines[i + 1..end].iter();
                    let more = more.take_while(|l| split_key(l).is_none());
                    meta.links_at = i..i + 1 + more.count();
                    // Cut the comment first: it may contain commas.
                    let comment = value.match_indices('#').map(|(i, _)| i);
                    let mut comment =
                        comment.filter(|i| value[..*i].ends_with(char::is_whitespace));
                    let value = &value[..comment.next().unwrap_or(value.len())];
                    let list = value.trim().trim_start_matches('[');
                    let list = list.split(']').next().unwrap_or_default();
                    let below = lines[i + 1..meta.links_at.end].iter();
                    let below = below.filter_map(|l| l.trim_start().strip_prefix("- "));
                    let items = list.split(',').chain(below).filter_map(scalar);
                    // Anything that cannot name a note is not a link.
                    meta.links = items.filter(|l| check_id(l).is_ok()).collect();
                }
                _ => {}
            }
        }
        Ok(meta)
    }
}

/// Without blank lines at the start and whitespace at the end. Indentation of
/// the first line matters in Markdown.
fn trim_blank(mut s: &str) -> &str {
    while let Some((first, rest)) = s.split_once('\n') {
        if !first.trim().is_empty() {
            break;
        }
        s = rest;
    }
    s.trim_end()
}

impl Note {
    fn render(&self) -> String {
        format!(
            "---\nscope: {}\nsource: {}\nlinks: {}\n---\n# {}\n\n{}\n",
            quote(&self.scope),
            quote(&self.source),
            self.links.join(", "),
            self.title,
            trim_blank(&self.body)
        )
    }

    /// Lenient about hand edits: unknown metadata is ignored, but provenance
    /// and scope must be present.
    fn parse(id: &str, text: &str) -> Result<Note> {
        let bad = |why: &str| format!("note {id}: {why}");
        let lines: Vec<&str> = text.split_inclusive('\n').collect();
        let meta = Meta::parse(&lines).map_err(bad)?;
        let body = lines[meta.end + 1..].concat();
        let body = trim_blank(&body);
        let (title, body) = match body.strip_prefix("# ") {
            Some(b) => b.split_once('\n').unwrap_or((b, "")),
            None => (id, body),
        };
        let given = |v: Option<String>| v.filter(|v| !v.is_empty());
        Ok(Note {
            id: id.into(),
            scope: given(meta.scope).ok_or(bad("missing scope"))?,
            source: given(meta.source).ok_or(bad("missing source"))?,
            links: meta.links,
            title: title.trim().into(),
            body: trim_blank(body).into(),
        })
    }
}

/// Add one link to a note's text and leave every other byte alone. Only the
/// exact forms below are edited; `None` means the owner has to do it.
fn with_link(text: &str, to: &str) -> Option<String> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let meta = Meta::parse(&lines).ok()?;
    let keys = lines[1..meta.end].iter().filter_map(|l| split_key(l));
    let ending = |line: &str| line[line.trim_end().len()..].to_string();
    let mut new: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    let links = |k: &str| k.trim_matches(['\'', '"']) == "links";
    match keys.filter(|(k, _)| links(k)).count() {
        0 => {
            // Such as `? links` or `&anchor links:`, and a block that ends early.
            let unsure = |l: &&&str| {
                let key = l.split(':').next().unwrap_or_default().trim_end();
                key.starts_with(['?', '!', '&', '*'])
                    || key.starts_with("<<")
                    || key == "..."
                    // An escape can spell any key.
                    || key.starts_with('"') && key.contains('\\')
                    || !key.starts_with(['#', ' ', '\t']) && key.contains("links")
            };
            if lines[1..meta.end].iter().any(|l| unsure(&l)) {
                return None;
            }
            let eol = if lines[meta.end - 1].ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            new.insert(meta.end, format!("links: {to}{eol}"));
            return Some(new.concat());
        }
        1 => {}
        _ => return None,
    }
    let id = |item: &str| {
        let item = item.trim();
        let bare = |q| item.strip_prefix(q).and_then(|i| i.strip_suffix(q));
        check_id(bare('\'').or(bare('"')).unwrap_or(item)).is_ok()
    };
    let ids = |list: &str| list.split(',').all(id);
    let first = meta.links_at.start;
    let line = lines[first].trim_end();
    let end = ending(lines[first]);
    let value = line.strip_prefix("links:")?;
    let (_, below) = lines[meta.links_at].split_first()?;
    match below.last() {
        // links:            with   - a
        //   - a
        Some(last) if value.is_empty() => {
            let item = |l: &&str| l.trim_start().strip_prefix("- ").is_some_and(id);
            let indent = |l: &str| l.len() - l.trim_start().len();
            let aligned = below.iter().all(|l| indent(l) == indent(last));
            if !aligned || !below.iter().all(item) {
                return None;
            }
            let spaces = &last[..indent(last)];
            let at = first + below.len() + 1;
            new.insert(
                at,
                format!(
                    "{spaces}- {to}{}",
                    ending(last).trim_start_matches([' ', '\t'])
                ),
            );
        }
        Some(_) => return None,
        None if value.is_empty() => new[first] = format!("links: {to}{end}"),
        // links: [a, b]     or     links: a, b
        None => {
            let value = value.strip_prefix(' ')?;
            new[first] = match value.strip_prefix('[').map(|v| v.strip_suffix(']')) {
                Some(Some("")) => format!("links: [{to}]{end}"),
                Some(Some(list)) if ids(list) => format!("links: [{list}, {to}]{end}"),
                // A quoted scalar cannot simply be continued.
                None if value != "null" && ids(value) && !value.contains(['\'', '"']) => {
                    format!("{line}, {to}{end}")
                }
                _ => return None,
            };
        }
    }
    Some(new.concat())
}

fn invalid(what: &str) -> Box<dyn std::error::Error + Send + Sync> {
    Error::new(ErrorKind::InvalidInput, what).into()
}

fn check_id(id: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if id.is_empty() || id.len() > 100 || id.starts_with('-') || !id.chars().all(ok) {
        return Err(invalid(
            "note ids use lowercase letters, digits and hyphens",
        ));
    }
    Ok(())
}

pub struct Vault {
    dir: PathBuf,
}

impl Vault {
    pub fn open(dir: &Path) -> Result<Vault> {
        // Notes are private, and so is a state directory created on the way.
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        Ok(Vault { dir: dir.into() })
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.md"))
    }

    /// One writer at a time, across processes. Released on drop.
    fn lock(&self) -> Result<File> {
        let f = File::options()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.dir.join(".lock"))?;
        f.lock()?;
        Ok(f)
    }

    fn store(&self, id: &str, text: &str) -> Result<()> {
        // Follow a symlinked note instead of replacing the link.
        let path = self.path(id);
        let path = path.canonicalize().unwrap_or(path);
        let dir = path.parent().unwrap_or(&self.dir);
        let tmp = dir.join(format!(".{id}.tmp"));
        let mut f = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        if let Ok(old) = std::fs::metadata(&path) {
            f.set_permissions(old.permissions())?;
        }
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// Add a note. Existing ids are never overwritten.
    pub fn create(&self, note: &Note) -> Result<()> {
        check_id(&note.id)?;
        let scoped = |p| {
            note.scope
                .strip_prefix(p)
                .is_some_and(|s: &str| !s.is_empty())
        };
        if note.scope != "global" && !scoped("project:") && !scoped("task:") {
            return Err(invalid("scope must be global, project:<name> or task:<id>"));
        }
        let line = |s: &str| !s.trim().is_empty() && !s.contains(['\n', '\r']);
        if ![&note.scope, &note.source, &note.title]
            .iter()
            .all(|s| line(s))
        {
            return Err(invalid(
                "scope, source and title must each be one non-empty line",
            ));
        }
        let _lock = self.lock()?;
        // Not `exists`, which is false for a dangling symlink.
        if self.path(&note.id).symlink_metadata().is_ok() {
            return Err(Error::new(ErrorKind::AlreadyExists, "note already exists").into());
        }
        for target in &note.links {
            self.read(target)?;
        }
        let text = note.render();
        let mut wanted = note.clone();
        wanted.title = note.title.trim().into();
        wanted.body = trim_blank(&note.body).into();
        if Note::parse(&note.id, &text)? != wanted {
            return Err(invalid("this note cannot be stored without changing it"));
        }
        self.store(&note.id, &text)
    }

    fn text(&self, id: &str) -> Result<String> {
        check_id(id)?;
        Ok(std::fs::read_to_string(self.path(id)).map_err(|e| format!("note {id}: {e}"))?)
    }

    pub fn read(&self, id: &str) -> Result<Note> {
        Note::parse(id, &self.text(id)?)
    }

    /// Link two existing notes. Repeating it changes nothing.
    pub fn link(&self, from: &str, to: &str) -> Result<()> {
        let _lock = self.lock()?;
        let text = self.text(from)?;
        self.read(to)?;
        if !Note::parse(from, &text)?.links.iter().any(|l| l == to) {
            let linked = with_link(&text, to).ok_or_else(|| {
                format!("note {from}: `links` is not in a form Koppa edits; add {to} by hand")
            })?;
            self.store(from, &linked)?;
        }
        Ok(())
    }

    /// Notes containing every word of `query`, best match first.
    pub fn search(&self, query: &str, scope: Option<&str>) -> Result<Vec<(String, String)>> {
        // Quoting makes the query plain words, not FTS5 syntax.
        let words: Vec<_> = query
            .split_whitespace()
            .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
            .collect();
        if words.is_empty() {
            return Err(invalid("empty query"));
        }
        let lock = self.lock()?;
        let db = self.index(&lock)?;
        let mut q = db.prepare(
            "SELECT id, title FROM notes WHERE notes MATCH ?1 AND (?2 IS NULL OR scope = ?2) \
             ORDER BY rank, id",
        )?;
        let rows = q.query_map(params![words.join(" "), scope], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Ids of notes that link to `id`.
    pub fn backlinks(&self, id: &str) -> Result<Vec<String>> {
        let lock = self.lock()?;
        let db = self.index(&lock)?;
        let mut q = db.prepare("SELECT source FROM links WHERE target = ?1 ORDER BY source")?;
        let rows = q.query_map([id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Files that are not valid notes, and why. Search leaves them out.
    pub fn problems(&self) -> Result<Vec<String>> {
        let lock = self.lock()?;
        let db = self.index(&lock)?;
        let mut q = db.prepare("SELECT problem FROM files WHERE problem NOT NULL ORDER BY id")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Throw the index away and derive it again from the files.
    pub fn rebuild(&self) -> Result<usize> {
        let lock = self.lock()?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            match std::fs::remove_file(self.dir.join(format!(".index.sqlite{suffix}"))) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        let db = self.index(&lock)?;
        let count = "SELECT count(*) FROM files WHERE problem IS NULL";
        Ok(db.query_row(count, [], |r| r.get(0))?)
    }

    /// Open the index, first bringing it up to date with the files. The lock
    /// must outlive the connection, or a rebuild could delete it in use.
    fn index(&self, _lock: &File) -> Result<Connection> {
        let mut found = BTreeMap::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".md")) {
                let file = std::fs::metadata(entry.path()).ok().filter(|m| m.is_file());
                if let (Ok(()), Some(m)) = (check_id(id), file) {
                    let stamp = format!(
                        "{}.{}.{}.{}.{}.{}",
                        m.ino(),
                        m.len(),
                        m.mtime(),
                        m.mtime_nsec(),
                        // A changed permission matters too.
                        m.ctime(),
                        m.ctime_nsec()
                    );
                    found.insert(id.to_string(), stamp);
                }
            }
        }
        let path = self.dir.join(".index.sqlite");
        let private = File::options()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&path);
        private?;
        let mut db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(10))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? != INDEX_VERSION {
            tx.execute_batch(INDEX)?;
            tx.pragma_update(None, "user_version", INDEX_VERSION)?;
        }
        let known: BTreeMap<String, String> = tx
            .prepare("SELECT id, stamp FROM files")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for id in known.keys().chain(found.keys()) {
            if known.get(id) == found.get(id) {
                continue;
            }
            tx.execute("DELETE FROM files WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM notes WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM links WHERE source = ?1", [id])?;
            let Some(stamp) = found.get(id) else { continue };
            let note = self.read(id);
            let problem = note.as_ref().err().map(|e| e.to_string());
            tx.execute(
                "INSERT INTO files VALUES(?1, ?2, ?3)",
                params![id, stamp, problem],
            )?;
            let Ok(note) = note else { continue };
            tx.execute(
                "INSERT INTO notes(id, scope, title, body) VALUES(?1, ?2, ?3, ?4)",
                [id, &note.scope, &note.title, &note.body],
            )?;
            for target in &note.links {
                tx.execute("INSERT OR IGNORE INTO links VALUES(?1, ?2)", [id, target])?;
            }
        }
        tx.commit()?;
        Ok(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn note(id: &str, scope: &str, title: &str, body: &str) -> Note {
        Note {
            id: id.into(),
            scope: scope.into(),
            source: "owner".into(),
            links: vec![],
            title: title.into(),
            body: body.into(),
        }
    }

    #[test]
    fn notes_round_trip_link_and_search_within_scope() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        let a = note(
            "sqlite-wal",
            "global",
            "WAL mode",
            "Readers do not block\n\nthe writer.",
        );
        v.create(&a).unwrap();
        v.create(&note(
            "locks",
            "project:koppa",
            "Locks",
            "One writer per task",
        ))
        .unwrap();
        assert_eq!(v.read("sqlite-wal").unwrap(), a);
        v.link("locks", "sqlite-wal").unwrap();
        v.link("locks", "sqlite-wal").unwrap();
        assert_eq!(v.read("locks").unwrap().links, ["sqlite-wal"]);
        assert_eq!(v.backlinks("sqlite-wal").unwrap(), ["locks"]);
        assert_eq!(v.search("writer", None).unwrap().len(), 2);
        assert_eq!(
            v.search("writer", Some("global")).unwrap(),
            [("sqlite-wal".into(), "WAL mode".into())]
        );
        assert!(v.search("nothing-like-this", None).unwrap().is_empty());
        // FTS5 operators are data here, not syntax.
        for odd in ["\"", "writer OR", "NEAR(", "title:x", "*"] {
            v.search(odd, None).unwrap();
        }
    }

    #[test]
    fn invalid_and_conflicting_notes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        v.create(&note("a", "global", "A", "first")).unwrap();
        assert!(v.create(&note("a", "global", "A", "second")).is_err());
        assert_eq!(v.read("a").unwrap().body, "first");
        for id in ["", "../a", "A", "a/b", ".lock", "-x"] {
            assert!(v.create(&note(id, "global", "T", "")).is_err(), "{id:?}");
            assert!(v.read(id).is_err());
        }
        assert!(v.create(&note("b", "everything", "T", "")).is_err());
        assert!(v
            .create(&note("b", "global", "T\nsource: forged", ""))
            .is_err());
        assert!(v.link("a", "missing").is_err());
        assert!(v.link("missing", "a").is_err());
    }

    #[test]
    fn integrity_index_follows_the_files_and_can_be_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        for i in 0..20 {
            v.create(&note(&format!("n{i}"), "global", "Note", "alpha"))
                .unwrap();
        }
        v.link("n1", "n2").unwrap();
        let before = (v.search("alpha", None).unwrap(), v.backlinks("n2").unwrap());
        // Edits and deletions made outside Koppa are picked up.
        let text = std::fs::read_to_string(dir.path().join("n3.md")).unwrap();
        std::fs::write(dir.path().join("n3.md"), text.replace("alpha", "omega")).unwrap();
        assert_eq!(v.search("omega", None).unwrap().len(), 1);
        std::fs::write(dir.path().join("n3.md"), text).unwrap();
        std::fs::remove_file(dir.path().join("n4.md")).unwrap();
        assert_eq!(v.search("alpha", None).unwrap().len(), 19);
        v.create(&note("n4", "global", "Note", "alpha")).unwrap();
        // A damaged index is replaced from the authoritative files.
        std::fs::write(dir.path().join(".index.sqlite"), b"garbage".repeat(1000)).unwrap();
        assert!(v.search("alpha", None).is_err());
        assert_eq!(v.rebuild().unwrap(), 20);
        let sort = |mut r: Vec<(String, String)>| {
            r.sort();
            r
        };
        assert_eq!(sort(v.search("alpha", None).unwrap()), sort(before.0));
        assert_eq!(v.backlinks("n2").unwrap(), before.1);
    }

    #[test]
    fn linking_keeps_everything_else_in_a_hand_written_note() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        for id in ["old", "new"] {
            v.create(&note(id, "global", id, "")).unwrap();
        }
        let rest =
            "tags: important, keep\nmore:\n  scope: nested\n---\n\n    indented code\n\ntext  \n\n";
        for (links, linked) in [
            ("links: old\n", "links: old, new\n"),
            ("links: [old]\n", "links: [old, new]\n"),
            ("links: [\"old\"]\n", "links: [\"old\", new]\n"),
            ("links:\n  - old\n", "links:\n  - old\n  - new\n"),
            ("links:\n- 'old'\n", "links:\n- 'old'\n- new\n"),
        ] {
            for eol in ["\n", "\r\n"] {
                let text = |links| {
                    let t = format!(
                        "---\nscope: \"global\"\ncreated: 2026-01-01\nsource: owner\n{links}{rest}"
                    );
                    t.replace('\n', eol)
                };
                std::fs::write(dir.path().join("hand.md"), text(links)).unwrap();
                v.link("hand", "new").unwrap();
                let now = std::fs::read_to_string(dir.path().join("hand.md")).unwrap();
                assert_eq!(now, text(linked));
                let n = v.read("hand").unwrap();
                assert_eq!(
                    (n.scope.as_str(), n.links),
                    ("global", vec!["old".into(), "new".into()])
                );
                assert!(n.body.starts_with("    indented code"));
            }
        }
        // Without links, with an empty value, and with forms we do not edit.
        for (links, ok) in [
            ("", true),
            ("links:\n", true),
            ("links: []\n", true),
            ("links: old # why\n", false),
            ("links: [] # keep me\n", false),
            ("links: # keep me\n", false),
            ("links:\n  # keep me\n  - old\n", false),
            ("links:\n  - old\n  # keep me\n", false),
            ("links:\n  - old # why\n", false),
            ("links:\n  - id: old\n    note: because\n", false),
            ("links:\n  old: because\n", false),
            ("links:\n  - old\n    continued\n", false),
            ("links:\n  - old\n    - older\n", false),
            ("links: [old, ]\n", false),
            ("links: [old,\n  older]\n", false),
            ("links: \"old\"\n", false),
            ("links: \"old, older\"\n", false),
            ("links: [[old]]\n", false),
            ("links: {old: 1}\n", false),
            ("links: |\n  old\n", false),
            ("links: &x old\n", false),
            ("links: old\nlinks: old\n", false),
            ("\"links\": [old]\n", false),
            ("links: null\n", false),
            ("links: old # because, new\n", false),
            ("? links\n: old\n", false),
            ("!!str links: old\n", false),
            ("&a links: old\n", false),
            ("...\n", false),
            ("!<tag:yaml.org,2002:str> links: old\n", false),
            ("&a:b links: old\n", false),
            ("\"\\x6cinks\": old\n", false),
            ("<<: {links: [old]}\n", false),
        ] {
            let text = format!("---\nscope: global\nsource: owner\n{links}tags: x\n---\nbody\n");
            std::fs::write(dir.path().join("hand.md"), &text).unwrap();
            assert_eq!(v.link("hand", "new").is_ok(), ok, "{links}");
            let now = std::fs::read_to_string(dir.path().join("hand.md")).unwrap();
            assert!(if ok {
                now.contains("tags: x")
            } else {
                now == text
            });
            assert_eq!(v.read("hand").unwrap().links.contains(&"new".into()), ok);
        }
    }

    #[test]
    fn created_notes_read_back_exactly_or_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        let odd = [
            "issue #12",
            "#12",
            "'quoted' and 'more'",
            "\"x\"",
            "it's",
            "a: b",
            "a:",
            "- a",
            "[a]",
            "{a}",
            "a\\n",
            "https://example.invalid/?q=1#x",
            "*",
            "&a",
            " padded ",
            "@",
            "%",
            "yes\t#no",
            "|",
            "---",
            "ϟ",
            "'",
            "a, b",
            "true",
            "No",
            "2026-01-01",
            "1e3",
            "\\t",
        ];
        for (i, value) in odd.iter().enumerate() {
            let mut n = note(
                &format!("s{i}"),
                &format!("project:{value}"),
                "T",
                "    code\n\ntext",
            );
            n.source = value.to_string();
            v.create(&n).unwrap();
            assert_eq!(v.read(&n.id).unwrap(), n, "{value:?}");
            v.link(&n.id, "s0").unwrap();
            let linked = v.read(&n.id).unwrap();
            assert_eq!(
                (linked.scope, linked.source),
                (n.scope.clone(), n.source),
                "{value:?}"
            );
            assert_eq!(v.search("code", Some(&n.scope)).unwrap().len(), 1);
        }
    }

    #[test]
    fn linking_a_symlinked_note_keeps_the_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(&dir.path().join("vault")).unwrap();
        v.create(&note("a", "global", "A", "")).unwrap();
        v.create(&note("b", "global", "B", "")).unwrap();
        let (inside, outside) = (v.path("a"), dir.path().join("elsewhere.md"));
        std::fs::rename(&inside, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &inside).unwrap();
        v.link("a", "b").unwrap();
        assert!(inside.symlink_metadata().unwrap().is_symlink());
        assert!(std::fs::read_to_string(&outside)
            .unwrap()
            .contains("links: b"));
        // The owner's file mode stays, and a dangling symlink is not free.
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o444)).unwrap();
        v.create(&note("c", "global", "C", "")).unwrap();
        v.link("a", "c").unwrap();
        assert_eq!(outside.metadata().unwrap().mode() & 0o777, 0o444);
        std::os::unix::fs::symlink("nowhere", v.path("d")).unwrap();
        assert!(v.create(&note("d", "global", "D", "")).is_err());
    }

    #[test]
    fn malformed_files_are_reported_and_do_not_disable_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(&dir.path().join("a/vault")).unwrap();
        v.create(&note("good", "global", "Good", "alpha")).unwrap();
        let path = |p: &str| dir.path().join("a/vault").join(p);
        std::fs::write(path("readme.md"), "alpha, but not a note").unwrap();
        std::fs::write(path("binary.md"), [0xff, 0xfe]).unwrap();
        std::fs::create_dir(path("folder.md")).unwrap();
        assert_eq!(v.search("alpha", None).unwrap().len(), 1);
        assert!(v.backlinks("good").unwrap().is_empty());
        assert_eq!(v.rebuild().unwrap(), 1);
        let problems = v.problems().unwrap();
        assert_eq!(problems.len(), 2);
        assert!(problems[1].contains("readme: missing metadata"));
        // A note that becomes readable is picked up without any other change.
        std::fs::set_permissions(path("good.md"), std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(v.search("alpha", None).unwrap().is_empty());
        std::fs::set_permissions(path("good.md"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(v.search("alpha", None).unwrap().len(), 1);
        // Private, including the directory created on the way.
        for (p, mode) in [
            ("a", 0o700),
            ("a/vault", 0o700),
            ("a/vault/good.md", 0o600),
            ("a/vault/.index.sqlite", 0o600),
        ] {
            let m = std::fs::metadata(dir.path().join(p)).unwrap().mode();
            assert_eq!(m & 0o777, mode, "{p}");
        }
    }

    #[test]
    fn concurrent_writers_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let v = Vault::open(dir.path()).unwrap();
        v.create(&note("hub", "global", "Hub", "")).unwrap();
        std::thread::scope(|s| {
            for i in 0..8 {
                let v = &v;
                s.spawn(move || {
                    v.create(&note(&format!("n{i}"), "global", "N", ""))
                        .unwrap();
                    v.link("hub", &format!("n{i}")).unwrap();
                    v.search("N", None).unwrap();
                    v.rebuild().unwrap();
                });
            }
        });
        assert_eq!(v.read("hub").unwrap().links.len(), 8);
    }
}
