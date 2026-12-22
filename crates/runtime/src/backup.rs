//! Backup and restore of durable state: the database, notes and skills.
//!
//! Not included: the owner token, which is a credential; workspaces, which are
//! disposable; and the vault index, which is derived.
use crate::engine::{Engine, EngineError};
use crate::store::Store;
use std::fs::{DirBuilder, File};
use std::io::{Error, ErrorKind, Result, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const DATABASE: &str = "state.sqlite";

fn private_dir(path: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

/// Notes and skills are the only `.md` entries of these directories.
const DOCUMENTS: [&str; 2] = ["vault", "skills"];

/// Copy the documents of one directory. One may be a symlink; its content is
/// copied. One that leads nowhere is an error, not a silent omission.
/// Names that start with a dot belong to editors.
fn copy_documents(from: &Path, to: &Path) -> Result<()> {
    private_dir(to)?;
    let entries = match std::fs::read_dir(from) {
        // Absent, and not a symlink to a drive that is not mounted.
        Err(_) if std::fs::symlink_metadata(from).is_err() => return Ok(()),
        other => other.map_err(|e| Error::new(e.kind(), format!("{}: {e}", from.display())))?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let hidden = name.as_encoded_bytes().starts_with(b".");
        let is_document = !hidden && Path::new(&name).extension().is_some_and(|e| e == "md");
        if !is_document {
            continue;
        }
        let broken = |e: Error| Error::new(e.kind(), format!("{}: {e}", entry.path().display()));
        if std::fs::metadata(entry.path()).map_err(broken)?.is_file() {
            let mut copy = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(to.join(entry.file_name()))?;
            copy.write_all(&std::fs::read(entry.path()).map_err(broken)?)?;
            copy.sync_all()?;
        }
    }
    File::open(to)?.sync_all()
}

/// Write a new backup directory. It is complete only if this returns `Ok`.
pub fn backup(engine: &Engine, dest: &Path) -> std::result::Result<(), EngineError> {
    private_dir(dest)?;
    let write = || -> std::result::Result<(), EngineError> {
        for dir in DOCUMENTS {
            copy_documents(&engine.root().join(dir), &dest.join(dir))?;
        }
        // Last, so that a backup cut short by a crash is recognizably incomplete.
        engine.store()?.backup(&dest.join(DATABASE))?;
        Store::verify(&dest.join(DATABASE))?;
        File::open(dest)?.sync_all()?;
        Ok(())
    };
    let result = write();
    if result.is_err() {
        // Created above, so nothing else is in it.
        let _ = std::fs::remove_dir_all(dest);
    }
    result
}

/// Create a new state directory from a backup, once the copy is verified.
pub fn restore(source: &Path, state: &Path) -> std::result::Result<(), EngineError> {
    // Without its log a live database looks intact but has lost its latest work.
    let log = source.join(format!("{DATABASE}-wal"));
    if std::fs::metadata(log).is_ok_and(|m| m.len() > 0) {
        return Err(EngineError::Io(Error::new(
            ErrorKind::InvalidInput,
            "the source is a state directory in use, not a backup made by koppa",
        )));
    }
    // Without a trailing slash, so that a name can be put beside it.
    let state: PathBuf = state.components().collect();
    if let Some(parent) = state.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Build beside the target and rename, so a failure leaves no half state.
    let mut tmp = state.as_os_str().to_owned();
    tmp.push(format!(".restoring-{}", std::process::id()));
    let tmp = Path::new(&tmp);
    private_dir(tmp)?;
    let build = || -> std::result::Result<(), EngineError> {
        for dir in DOCUMENTS {
            copy_documents(&source.join(dir), &tmp.join(dir))?;
        }
        let mut db = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(tmp.join(DATABASE))?;
        std::io::copy(&mut File::open(source.join(DATABASE))?, &mut db)?;
        db.sync_all()?;
        Store::verify(&tmp.join(DATABASE))?;
        // Renaming onto an existing directory works only if it is empty.
        std::fs::rename(tmp, &state).map_err(|e| match e.kind() {
            ErrorKind::DirectoryNotEmpty => Error::new(
                e.kind(),
                "refusing to overwrite an existing state directory",
            ),
            _ => e,
        })?;
        Ok(())
    };
    let result = build();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(tmp);
    }
    result
}
