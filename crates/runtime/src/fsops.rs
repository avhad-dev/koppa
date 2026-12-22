//! File access confined to a workspace directory.
//!
//! Paths are walked one component at a time from a directory descriptor with
//! `O_NOFOLLOW`, so symlinks planted in the workspace cannot redirect access.
use rustix::fs::{
    fstat, fsync, mkdirat, openat, renameat, unlinkat, AtFlags, FileType, Mode, OFlags, CWD,
};
use rustix::io::Errno;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Where `write` builds a file. One fixed name: the task lock admits one
/// writer, which thereby removes what an interrupted one left behind.
const TMP: &str = ".koppa-tmp";

/// Split a workspace-relative path, rejecting anything that could leave it or
/// touch Git's own metadata.
pub fn components(rel: &str) -> Result<Vec<&str>> {
    let bad = |why| Err(Error::new(ErrorKind::PermissionDenied, why));
    if rel.is_empty() || rel.len() > 4096 || rel.contains('\0') {
        return bad("empty, oversized or malformed path");
    }
    let mut parts = Vec::new();
    for c in Path::new(rel).components() {
        match c.as_os_str().to_str() {
            Some(s) if matches!(c, Component::Normal(_)) => {
                if s.eq_ignore_ascii_case(".git") {
                    return bad("path touches Git metadata");
                }
                if s.eq_ignore_ascii_case(TMP) {
                    return bad("path is reserved for Koppa");
                }
                parts.push(s);
            }
            _ => return bad("path must stay inside the workspace"),
        }
    }
    if parts.is_empty() || rel.ends_with('/') {
        return bad("path must name a file");
    }
    Ok(parts)
}

fn parent(root: &Path, parts: &[&str], create: bool) -> Result<OwnedFd> {
    let mut dir = openat(CWD, root, DIR, Mode::empty())?;
    for part in &parts[..parts.len() - 1] {
        if create {
            match mkdirat(&dir, *part, Mode::from_raw_mode(0o755)) {
                // Persist the new entry, or a crash could lose the whole subtree.
                Ok(()) => fsync(&dir)?,
                Err(Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        dir = openat(&dir, *part, DIR, Mode::empty())?;
    }
    Ok(dir)
}

/// Read a regular file of at most `max` bytes. `None` when it does not exist.
pub fn read(root: &Path, rel: &str, max: u64) -> Result<Option<Vec<u8>>> {
    let parts = components(rel)?;
    let open = || -> Result<OwnedFd> {
        let dir = parent(root, &parts, false)?;
        // NONBLOCK: opening a planted FIFO must not hang.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        Ok(openat(&dir, parts[parts.len() - 1], flags, Mode::empty())?)
    };
    let fd = match open() {
        Ok(fd) => fd,
        // A missing root is an error; a missing entry below it is `None`.
        Err(e) if e.kind() == ErrorKind::NotFound && root.is_dir() => return Ok(None),
        Err(e) => return Err(e),
    };
    if FileType::from_raw_mode(fstat(&fd)?.st_mode) != FileType::RegularFile {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let mut buf = Vec::new();
    File::from(fd).take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(Error::new(
            ErrorKind::FileTooLarge,
            "file exceeds the read limit",
        ));
    }
    Ok(Some(buf))
}

fn remove_tmp(dir: &OwnedFd) -> Result<()> {
    match unlinkat(dir, TMP, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Remove what an interrupted `write` to this path left behind.
pub fn discard_partial(root: &Path, rel: &str) -> Result<()> {
    remove_tmp(&parent(root, &components(rel)?, false)?)
}

/// Replace a file atomically and durably, creating parent directories.
pub fn write(root: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let parts = components(rel)?;
    let dir = parent(root, &parts, true)?;
    let name = parts[parts.len() - 1];
    remove_tmp(&dir)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut f = File::from(openat(&dir, TMP, flags, Mode::from_raw_mode(0o644))?);
    let done = f
        .write_all(bytes)
        .and_then(|()| f.sync_all())
        .map(|()| crate::checkpoint("before_rename"))
        .and_then(|()| renameat(&dir, TMP, &dir, name).map_err(Error::from));
    if done.is_err() {
        let _ = remove_tmp(&dir);
    }
    done?;
    File::from(dir).sync_all()
}

/// Content hash used to tell whether a write happened; "absent" if no file.
pub fn fingerprint(root: &Path, rel: &str, max: u64) -> Result<String> {
    Ok(read(root, rel, max)?.map_or("absent".into(), |b| crate::sha256_hex(&b)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn path_traversal_and_symlinks_are_rejected() {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(outer.path().join("secret"), "s").unwrap();
        symlink(outer.path(), root.join("dirlink")).unwrap();
        symlink(outer.path().join("secret"), root.join("filelink")).unwrap();
        for p in [
            "",
            "/",
            "..",
            "../secret",
            "a/../../secret",
            "/etc/hostname",
            "dirlink/secret",
            "dirlink/new",
            "filelink",
            ".git",
            ".git/config",
            "sub/.GIT/hooks/x",
            "sub/.koppa-tmp",
            ".koppa-tmp/x",
            "a/",
            "a\0b",
        ] {
            assert!(read(&root, p, 100).is_err(), "read {p:?}");
            // Renaming over a symlink replaces the link itself, never its target.
            if p != "filelink" {
                assert!(write(&root, p, b"x").is_err(), "write {p:?}");
            }
        }
        write(&root, "filelink", b"x").unwrap();
        assert_eq!(std::fs::read(outer.path().join("secret")).unwrap(), b"s");
        assert!(!outer.path().join("new").exists());
    }

    #[test]
    fn write_then_read_round_trips_within_limits() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path(), "a/b.txt", 9).unwrap(), None);
        assert_eq!(fingerprint(dir.path(), "a/b.txt", 9).unwrap(), "absent");
        write(dir.path(), "a/b.txt", b"hello").unwrap();
        assert_eq!(read(dir.path(), "a/b.txt", 5).unwrap().unwrap(), b"hello");
        assert!(read(dir.path(), "a/b.txt", 4).is_err());
        assert!(read(&dir.path().join("gone"), "x", 4).is_err());
        assert_eq!(std::fs::read_dir(dir.path().join("a")).unwrap().count(), 1);
    }
}
