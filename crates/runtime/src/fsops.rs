//! File access confined to a workspace directory.
//!
//! Paths are walked one component at a time from a directory descriptor with
//! `O_NOFOLLOW`, so symlinks planted in the workspace cannot redirect access.
use rustix::fs::{
    fstat, fsync, mkdirat, openat, renameat, unlinkat, AtFlags, FileType, Mode, OFlags, CWD,
};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{File, Metadata, Permissions};
use std::io::{BufRead, BufReader, Error, ErrorKind, Read, Result, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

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

/// Remove a directory and everything in it, if it exists. Tools often leave
/// read-only directories behind, which would otherwise stop half-way.
pub fn remove_tree(root: &Path) -> Result<()> {
    fn unlock(dir: &Path) -> Result<()> {
        std::fs::set_permissions(dir, Permissions::from_mode(0o700))?;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            // Not true for symlinks, so this never leaves the tree.
            if entry.file_type()?.is_dir() {
                unlock(&entry.path())?;
            }
        }
        Ok(())
    }
    // Something else can have taken its place; a symlink is not followed.
    if root.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
        return std::fs::remove_file(root);
    }
    let removed = match std::fs::remove_dir_all(root) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            unlock(root)?;
            std::fs::remove_dir_all(root)
        }
        other => other,
    };
    match removed {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn content_hash(path: &Path) -> Result<Vec<u8>> {
    let mut content = Sha256::new();
    let mut reader = BufReader::with_capacity(1 << 16, File::open(path)?);
    loop {
        let part = reader.fill_buf()?;
        if part.is_empty() {
            return Ok(content.finalize().to_vec());
        }
        content.update(part);
        let used = part.len();
        reader.consume(used);
    }
}

/// One hash over every name, mode, link target and content below `root`. Unlike
/// Git, it leaves nothing out but what `except` picks by its path below `root`.
pub fn tree_fingerprint(root: &Path, except: impl Fn(&Path, &Metadata) -> bool) -> Result<String> {
    type Except<'a> = &'a dyn Fn(&Path, &Metadata) -> bool;
    fn add(root: &Path, dir: &Path, except: Except, hash: &mut Sha256) -> Result<()> {
        let mut entries = std::fs::read_dir(dir)?.collect::<Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let (name, path) = (entry.file_name(), entry.path());
            let meta = entry.metadata()?; // Of a symlink itself.
            if except(path.strip_prefix(root).unwrap_or(&path), &meta) {
                continue;
            }
            let mut field = |bytes: &[u8]| {
                hash.update((bytes.len() as u64).to_le_bytes());
                hash.update(bytes);
            };
            field(name.as_encoded_bytes());
            field(&meta.mode().to_le_bytes());
            if meta.is_symlink() {
                field(std::fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            } else if meta.is_file() {
                field(&content_hash(&path)?);
            } else if meta.is_dir() {
                add(root, &path, except, hash)?;
                hash.update(u64::MAX.to_le_bytes()); // No name is this long.
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    add(root, root, &except, &mut hash)?;
    Ok(crate::sha256_hex(&hash.finalize()))
}

/// Whether there is nothing at `path`, not even a symlink that leads nowhere.
pub fn is_absent(path: &Path) -> bool {
    let there = path.symlink_metadata();
    there.is_err_and(|e| e.kind() == ErrorKind::NotFound)
}

/// A name next to `path` that nothing uses yet: `path.what0` and so on.
pub fn free_name(path: &Path, what: &str) -> PathBuf {
    let free = |n: u32| {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{what}{n}"));
        let name = PathBuf::from(name);
        name.symlink_metadata().is_err().then_some(name)
    };
    (0..).find_map(free).unwrap_or_default()
}

/// The names `free_name` has given out that are in use.
pub fn siblings(path: &Path, what: &str) -> Result<Vec<PathBuf>> {
    let mut prefix = path.file_name().unwrap_or_default().to_owned();
    prefix.push(format!(".{what}"));
    let prefix = prefix.as_encoded_bytes();
    let mut found = Vec::new();
    for entry in std::fs::read_dir(path.parent().unwrap_or(path))? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(prefix) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

/// Why the worktree at `root` cannot be moved, and what helps. Git connects a
/// worktree and its repository by paths in both directions: a `.git` file here,
/// `worktrees/<name>/gitdir` there. Either end in `root` would lose the other.
pub fn immovable(root: &Path) -> Option<String> {
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let list = |entries: std::fs::ReadDir| {
            let typed = |e: Result<std::fs::DirEntry>| e.and_then(|e| Ok((e.file_type()?, e)));
            entries.map(typed).collect::<Result<Vec<_>>>()
        };
        let Ok(entries) = std::fs::read_dir(&dir).and_then(list) else {
            let at = dir.display();
            return Some(format!("{at} cannot be read; make it readable"));
        };
        for (kind, entry) in entries {
            let name = entry.file_name();
            if kind.is_dir() {
                dirs.push(entry.path());
            } else if !kind.is_file() || dir == root {
                continue;
            } else if name.eq_ignore_ascii_case(".git") {
                let at = dir.display();
                return Some(format!(
                    "{at} is another worktree; move that elsewhere with git worktree move"
                ));
            } else if name == "gitdir" && is_worktree_record(&dir) {
                let repo = dir.ancestors().nth(2).unwrap_or(root);
                // Not a part of a repository, such as that of a submodule.
                let inside = repo.ancestors().take_while(|p| *p != root);
                let git = inside.filter(|p| p.ends_with(".git")).last();
                let at = git.and_then(Path::parent).unwrap_or(repo).display();
                return Some(format!(
                    "{at} is a repository with worktrees of its own; move that elsewhere and \
                     run git worktree repair in it, with the paths of those worktrees"
                ));
            }
        }
    }
    None
}

/// Whether `dir` is what a repository records of a worktree that is still
/// there. A locked one can be on a drive that is not connected.
fn is_worktree_record(dir: &Path) -> bool {
    let kept = |pointer: &[u8]| {
        let path = Path::new(OsStr::from_bytes(pointer.trim_ascii_end()));
        !is_absent(&dir.join(path)) || !is_absent(&dir.join("locked"))
    };
    let pointer = || read(dir, "gitdir", 1 << 16);
    dir.parent().is_some_and(|p| p.ends_with("worktrees"))
        && pointer().map_or(true, |p| p.is_some_and(|p| kept(&p)))
}

/// Entries Git leaves out without failing.
pub fn unrecorded(root: &Path) -> Vec<(PathBuf, &'static str)> {
    let (mut found, mut dirs) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(dir) = dirs.pop() {
        let mut leave_out = |path: &Path, why| {
            found.push((path.strip_prefix(root).unwrap_or(path).into(), why));
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            leave_out(&dir, "it cannot be read");
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let git = entry.file_name().eq_ignore_ascii_case(".git");
            if git && !(dir == root && kind.is_file()) {
                leave_out(
                    &entry.path(),
                    "a nested repository, with files Git may not record",
                );
            } else if kind.is_dir() {
                dirs.push(entry.path());
            } else if !kind.is_file() && !kind.is_symlink() {
                leave_out(&entry.path(), "not a regular file");
            }
        }
    }
    found.sort();
    found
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
    fn tree_fingerprint_sees_everything_but_the_worktree_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let at = |p: &str| dir.path().join(p);
        let pointer = |p: &Path, m: &Metadata| p == Path::new(".git") && m.is_file();
        std::fs::create_dir_all(at("a/.git")).unwrap();
        let mut last = tree_fingerprint(dir.path(), pointer).unwrap();
        std::fs::write(at(".git"), "gitdir: x").unwrap();
        assert_eq!(tree_fingerprint(dir.path(), pointer).unwrap(), last);
        let steps: [&dyn Fn() -> Result<()>; 8] = [
            &|| std::fs::write(at("a/.git/f"), "x"),
            &|| std::fs::write(at("a/.git/f"), "y"),
            &|| std::fs::set_permissions(at("a/.git/f"), Permissions::from_mode(0o750)),
            &|| symlink("one", at("link")),
            &|| std::fs::write(at("a/.git/.git"), "x"),
            &|| std::fs::remove_file(at("link")).and_then(|()| symlink("two", at("link"))),
            &|| std::fs::create_dir(at("empty")),
            &|| std::fs::rename(at("empty"), at("a/empty")),
        ];
        for (i, step) in steps.iter().enumerate() {
            step().unwrap();
            let now = tree_fingerprint(dir.path(), pointer).unwrap();
            assert_ne!(now, last, "step {i}");
            last = now;
        }
    }

    #[test]
    fn only_paths_from_elsewhere_make_a_tree_immovable() {
        let outer = tempfile::tempdir().unwrap();
        let there = outer.path().join("there");
        std::fs::write(&there, "").unwrap();
        let there = there.to_str().unwrap();
        for (file, pointer, locked, named) in [
            ("gitdir", there, false, None),
            (".git", there, false, None),
            ("notes/gitdir", there, false, None),
            ("worktrees/notes", there, false, None),
            // A fixture, or a worktree that was deleted.
            ("a/.gitted/worktrees/w/gitdir", "/nowhere/.git", false, None),
            (
                "a/.git/worktrees/w/gitdir",
                "/nowhere/.git",
                true,
                Some("a"),
            ),
            ("a/.git/worktrees/w/gitdir", there, false, Some("a")),
            (
                "a/.git/worktrees/w/gitdir",
                "../../../../../there",
                false,
                Some("a"),
            ),
            (
                "a/.git/modules/m/worktrees/w/gitdir",
                there,
                false,
                Some("a"),
            ),
            ("a/b.git/worktrees/w/gitdir", there, false, Some("a/b.git")),
            ("a/b/.git", there, false, Some("a/b")),
        ] {
            let root = outer.path().join("ws");
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!("{pointer}\n")).unwrap();
            if locked {
                std::fs::write(path.with_file_name("locked"), "").unwrap();
            }
            let why = immovable(&root);
            match named {
                None => assert_eq!(why, None, "{file} {pointer}"),
                Some(at) => {
                    let at = format!("{} is ", root.join(at).display());
                    assert!(why.as_ref().is_some_and(|w| w.starts_with(&at)), "{why:?}");
                }
            }
            std::fs::remove_dir_all(&root).unwrap();
        }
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
