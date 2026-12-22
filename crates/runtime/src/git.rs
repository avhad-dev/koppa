//! Task-owned Git worktrees.
//!
//! A repository can make Git run programs: through hook files, and through
//! hooks, filters and other commands in its configuration. So on the host Git
//! only reads commit ids and paths, with `rev-parse`. Everything that writes or
//! looks at files runs inside the sandbox, and Koppa removes the records of a
//! worktree itself. What the sandbox leaves behind is checked, not trusted: a
//! hook could have replaced it.
use crate::fsops::{self, remove_tree, tree_fingerprint, unrecorded};
use crate::sandbox::{Mounts, Output, Sandbox};
use koppa_harness::{Limits, Repository};
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

type Result<T> = std::result::Result<T, String>;

/// More entries missing from a patch are only counted.
const MAX_NOTES: usize = 20;

/// Generous bounds for Git itself; the caller chooses how much output it keeps.
fn limits(output_bytes: usize) -> Limits {
    Limits {
        wall: Duration::from_secs(300),
        output_bytes,
        scratch_bytes: 1 << 30,
        file_bytes: 1 << 40,
        ..Limits::default()
    }
}

/// Set for every Git command in the sandbox, over the repository's own
/// configuration. They keep a repository from hiding changes or files.
const CONFIG: [(&str, &str); 9] = [
    ("core.hooksPath", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("core.fileMode", "true"),
    ("core.symlinks", "true"),
    ("core.ignoreCase", "false"),
    ("core.sparseCheckout", "false"),
    ("core.splitIndex", "false"),
    ("core.safecrlf", "false"),
    ("add.ignoreErrors", "false"),
];

/// Only for commands that read; see above.
fn host_git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        // Never fetch, whatever the repository's remotes say.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-C",
        ])
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    if out.status.success() {
        Ok(text(&out.stdout))
    } else {
        Err(format!("git {}: {}", args[0], text(&out.stderr)))
    }
}

/// A repository and the commit a task starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub repo: PathBuf,
    pub base: String,
}

impl Origin {
    /// Resolve the root of a repository with at least one commit. Uncommitted
    /// changes there are not part of the task.
    pub fn find(repo: &Path) -> Result<Origin> {
        if !repo.is_absolute() {
            return Err("repo must be an absolute path".into());
        }
        let repo = repo.canonicalize().map_err(|e| format!("repo: {e}"))?;
        let top = host_git(&repo, &["rev-parse", "--show-toplevel"])?;
        if Path::new(&top) != repo {
            return Err(format!("repo must be the top of the checkout: {top}"));
        }
        let base = host_git(&repo, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        Ok(Origin { repo, base })
    }

    /// The directory that all worktrees of the repository share.
    fn common_dir(&self) -> Result<PathBuf> {
        let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let dir = PathBuf::from(host_git(&self.repo, &args)?);
        dir.canonicalize()
            .map_err(|e| format!("Git directory: {e}"))
    }

    /// Create the worktree at `path`. Safe to repeat after an interruption:
    /// whatever is there already becomes the worktree `path.left0`, unless it
    /// is the same as the new one.
    pub fn provision(&self, sandbox: &Sandbox, path: &Path) -> Result<Checkout> {
        let failed = |e: std::io::Error| format!("incomplete worktree: {e}");
        let common_dir = self.common_dir()?;
        set_aside(&common_dir, path)?;
        std::fs::create_dir(path).map_err(failed)?;
        let made = self.fill(sandbox, path, common_dir.clone());
        if made.is_err() {
            // All of this is ours, seconds old. Failing here only leaves traces.
            let _ = remove_tree(path);
            let _ = registrations(&common_dir, path).and_then(|r| unregister(&r));
        }
        let made = made?;
        for old in fsops::siblings(path, LEFT).map_err(failed)? {
            if self.doubt(sandbox, &old, Some(&made)) == Ok(None) {
                self.remove(&old, Some(&made))?;
            }
        }
        Ok(made)
    }

    fn fill(&self, sandbox: &Sandbox, path: &Path, common_dir: PathBuf) -> Result<Checkout> {
        let failed = |e: std::io::Error| format!("incomplete worktree: {e}");
        let mounts = Mounts {
            writable: &[common_dir.clone(), path.to_path_buf()],
            ..Mounts::default()
        };
        run_git(
            sandbox,
            mounts,
            ADD,
            [&self.base, text(&common_dir)?, text(path)?],
            1 << 16,
        )?;
        let git_dir = registrations(&common_dir, path)
            .map_err(failed)?
            .pop()
            .ok_or("Git did not register the worktree")?;
        check_pointer(path, &git_dir)?;
        let repository = Repository {
            git_dir,
            common_dir,
            base: self.base.clone(),
        };
        // The task may only count as started on files that survive a power loss.
        let script = "git reset --hard --quiet \"$1\" && sync -f /workspace";
        let mounts = Mounts {
            workspace: Some(path),
            read_only: &[(repository.common_dir.clone(), None)],
            writable: std::slice::from_ref(&repository.git_dir),
        };
        in_worktree(sandbox, &repository, mounts, script, 1 << 16)?;
        Ok(Checkout {
            files: files_fingerprint(path).map_err(failed)?,
            records: records_fingerprint(sandbox, &repository)?,
            repository,
        })
    }

    /// Why `remove` could delete more than `provision` made, or `None` if it is
    /// certain that it would not. An error means that this cannot be checked.
    pub fn doubt(
        &self,
        sandbox: &Sandbox,
        path: &Path,
        made: Option<&Checkout>,
    ) -> Result<Option<&'static str>> {
        let unread = |e: std::io::Error| format!("cannot check the worktree: {e}");
        let empty = match std::fs::read_dir(path) {
            Ok(mut entries) => Some(entries.next().is_none()),
            // Unlike a symlink that leads nowhere.
            Err(_) if fsops::is_absent(path) => None,
            Err(e) => return Err(unread(e)),
        };
        let Some(made) = made else {
            // There is no fingerprint, so only nothing at all is certain.
            if empty == Some(false) {
                return Ok(Some("there are files in the worktree"));
            }
            let found = registrations(&self.common_dir()?, path).map_err(unread)?;
            return Ok((!found.is_empty()).then_some("Git has records of the worktree"));
        };
        if empty.is_some() && files_fingerprint(path).map_err(unread)? != made.files {
            return Ok(Some("files in the worktree have changed"));
        }
        let repository = &made.repository;
        let found = registrations(&repository.common_dir, path).map_err(unread)?;
        match &found[..] {
            [git_dir] => {
                let repository = Repository {
                    git_dir: git_dir.clone(),
                    ..repository.clone()
                };
                let same = records_fingerprint(sandbox, &repository)? == made.records;
                Ok((!same).then_some("Git's records of the worktree have changed"))
            }
            // Removed or moved with Git, or a restored state: nothing to lose.
            [] if empty.is_none() => Ok(None),
            [] => Err("Git's records of the worktree are missing".into()),
            _ => Ok(Some("Git has several records of the worktree")),
        }
    }

    /// Remove the worktree and everything in it. `made` is what `provision`
    /// returned, if it got that far.
    pub fn remove(&self, path: &Path, made: Option<&Checkout>) -> Result<()> {
        let common_dir = match made {
            Some(c) => Ok(c.repository.common_dir.clone()),
            None => self.common_dir(),
        };
        let gone = !self.repo.exists();
        let records = match common_dir {
            Ok(dir) => match registrations(&dir, path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(format!("worktree records: {e}"))
                }
                found => found.unwrap_or_default(),
            },
            // Moved, deleted or replaced since, records included.
            Err(e) if e.contains("not a git repository") || gone => Vec::new(),
            Err(e) => return Err(e),
        };
        remove_tree(path).map_err(|e| e.to_string())?;
        unregister(&records).map_err(|e| format!("worktree records: {e}"))
    }
}

/// What `provision` found in place of a worktree is called `path.left0` etc.
pub const LEFT: &str = "left";

/// Make room for a worktree without judging what is there. Its files and Git's
/// records of it stay together, so to Git it is a worktree like any other.
fn set_aside(common_dir: &Path, path: &Path) -> Result<()> {
    let failed = |e: std::io::Error| format!("unfinished worktree: {e}");
    let records = registrations(common_dir, path).map_err(failed)?;
    // Git does not move these either: they contain the path of their files, also
    // after `git submodule deinit`.
    let (path_, cancel) = (path.display(), "cancel the task and use cleanup --discard");
    if records.iter().any(|dir| dir.join("modules").exists()) {
        return Err(format!(
            "the unfinished worktree {path_} has submodules; save what you need, then {cancel}"
        ));
    }
    let directory = path.symlink_metadata().is_ok_and(|m| m.is_dir());
    if let (true, Some(what)) = (directory, fsops::immovable(path)) {
        return Err(format!(
            "the unfinished worktree {path_} contains {what}; move that elsewhere, or {cancel}"
        ));
    }
    // Only works on an empty directory.
    let there = path.symlink_metadata().is_ok() && std::fs::remove_dir(path).is_err();
    if !there && records.is_empty() {
        return Ok(());
    }
    // If interrupted after this loop, the next attempt picks the same name.
    let aside = fsops::free_name(path, LEFT);
    if !there {
        // The files are gone, but the records may still hold work.
        let pointer = format!("gitdir: {}\n", text(&records[0])?);
        std::fs::create_dir(&aside).map_err(failed)?;
        std::fs::write(aside.join(".git"), pointer).map_err(failed)?;
    }
    for dir in &records {
        let pointer = format!("{}\n", text(&aside.join(".git"))?);
        fsops::write(dir, "gitdir", pointer.as_bytes()).map_err(failed)?;
    }
    match there {
        true => std::fs::rename(path, &aside).map_err(failed),
        false => Ok(()),
    }
}

/// Of a worktree without its `.git` file, which leads to Git's records.
pub fn files_fingerprint(path: &Path) -> std::io::Result<String> {
    tree_fingerprint(path, |rel, m| rel == Path::new(".git") && m.is_file())
}

fn text(path: &Path) -> Result<&str> {
    path.to_str().ok_or("Git path is not UTF-8".into())
}

/// Where Git keeps its records of the worktree at `path`, which itself may be
/// gone. Never a symlink, so the results are inside `common_dir`. An error if
/// that cannot be read, so an empty list really means that there are none.
fn registrations(common_dir: &Path, path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let real = |p: &Path| Some(p.parent()?.canonicalize().ok()?.join(p.file_name()?));
    let all = common_dir.join("worktrees");
    std::fs::read_dir(common_dir)?;
    match std::fs::symlink_metadata(&all) {
        Ok(m) if m.is_dir() => {}
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => return Ok(found),
    }
    let ours = path.file_name().unwrap_or_default().as_encoded_bytes();
    let ours = ours.split(|b| *b == b'.').next().unwrap_or_default();
    for entry in std::fs::read_dir(&all)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        // The path of the worktree's `.git` file, absolute or relative to here.
        let pointer = match fsops::read(&dir, "gitdir", 1 << 16) {
            Ok(Some(pointer)) => pointer,
            // Git names them after the worktree. Others are not our business.
            Err(e) if entry.file_name().as_encoded_bytes().starts_with(ours) => return Err(e),
            _ => continue,
        };
        let pointer = String::from_utf8_lossy(&pointer);
        let pointer = dir.join(pointer.trim_end_matches('\n'));
        let worktree = pointer.parent().and_then(real);
        if worktree.is_some() && worktree == real(path) {
            found.push(dir);
        }
    }
    Ok(found)
}

/// What `git worktree remove` does to its records, without running Git.
fn unregister(records: &[PathBuf]) -> std::io::Result<()> {
    for dir in records {
        // Renamed first: if that is not allowed, nothing has been removed yet.
        let leaving = fsops::free_name(dir, "removed");
        std::fs::rename(dir, &leaving)?;
        // Without this file Git takes the rest for garbage, and so do we.
        std::fs::remove_file(leaving.join("gitdir"))?;
        remove_tree(&leaving)?;
    }
    Ok(())
}

/// The worktree's `.git` file must lead to its own records.
fn check_pointer(path: &Path, git_dir: &Path) -> Result<()> {
    let pointer = path.join(".git");
    let regular = std::fs::symlink_metadata(&pointer).is_ok_and(|m| m.is_file());
    let content = match regular {
        true => std::fs::read_to_string(&pointer).unwrap_or_default(),
        false => String::new(),
    };
    let target = content.trim_end_matches('\n').strip_prefix("gitdir: ");
    let target = target.and_then(|t| path.join(t).canonicalize().ok());
    match target.is_some_and(|t| t == git_dir) {
        true => Ok(()),
        false => Err("the new worktree does not lead to its repository".into()),
    }
}

/// Arguments: base commit, common directory, new worktree.
const ADD: &str = r#"set -e
cd "$2"
export GIT_DIR="$2" GIT_WORK_TREE="$2"
git worktree add --force --no-checkout --detach "$3" "$1"
sync -f "$2"
"#;

/// Arguments: base commit, common directory, Git directory.
///
/// A private index and object directory keep the repository read-only. The index
/// is built from the base commit and never copied: the worktree's own remembers
/// file times, and an edit within the second of the checkout looks unchanged.
/// Refreshing compares contents, so that unchanged files are not stored again.
///
/// Git ignores files in the directory of a submodule that is not checked out,
/// as in every new worktree. If there are any, the submodule entry steps aside.
const DIFF: &str = r#"set -e
cd /workspace
mkdir -p /tmp/objects/info
printf '%s\n' "$2/objects" > /tmp/objects/info/alternates
export GIT_INDEX_FILE=/tmp/index GIT_OBJECT_DIRECTORY=/tmp/objects
git read-tree "$1"
git ls-files -s -z | tr '\n\0' '\0\n' | sed -n 's/^160000 [0-9a-f]* 0\t//p' > /tmp/submodules
while IFS= read -r p; do
  if [ -d "$p" ] && [ ! -L "$p" ] && [ ! -e "$p/.git" ] && [ -n "$(ls -A -- "$p")" ]; then
    printf '%s\0' "$p"
  fi
done < /tmp/submodules > /tmp/filled
git update-index -z --force-remove --stdin < /tmp/filled
base=$(git write-tree)
git update-index -q --refresh > /dev/null || true
git -c advice.addEmbeddedRepo=false add -A FORCE .
if [ -n "$(git ls-files --others --ignored --exclude-standard --directory | head -n 1)" ]; then
  echo koppa:ignored >&2
fi
exec git diff-index --cached --patch --binary --full-index --unified=3 --inter-hunk-context=0 \
  --src-prefix=a/ --dst-prefix=b/ --no-renames --no-relative --no-color --no-ext-diff \
  --no-textconv --ignore-submodules=none --submodule=short "$base"
"#;

/// Arguments: base commit, common directory, Git directory. What Git itself has
/// to be asked, because the files that say it also change without any work: the
/// index with every `git status`, logs and reftables with every `git gc`.
///
/// Expiring a log drops entries. Those for the base commit say nothing, so they
/// are not listed; losing the others is the owner's decision.
const RECORDED: &str = r#"set -e
git rev-parse --verify HEAD
git symbolic-ref -q HEAD || true
git diff-index --cached --quiet --ignore-submodules=none "$1" -- || { [ $? = 1 ] && echo staged; }
if [ -e "$3/logs/HEAD" ]; then echo logged; fi
git rev-list --walk-reflogs HEAD -- > /tmp/log
while IFS= read -r commit; do
  [ "$commit" = "$1" ] || echo "log $commit"
done < /tmp/log
if [ -d "$3/reftable" ]; then
  git for-each-ref --include-root-refs --format='%(refname) %(objectname)' > /tmp/refs
  while IFS= read -r ref; do
    case $ref in
      refs/worktree/* | refs/bisect/* | refs/rewritten/*) echo "$ref" ;;
      refs/*) ;;
      *) echo "$ref" ;;
    esac
  done < /tmp/refs
fi
"#;

/// Everything Git keeps about one worktree, as one hash: commits, references,
/// staged changes, submodule repositories, locks and whatever else is there.
/// Commands cannot change it: they do not see the Git directory.
fn records_fingerprint(sandbox: &Sandbox, repository: &Repository) -> Result<String> {
    let asked = |rel: &Path, m: &Metadata| match rel.to_str() {
        Some("index" | "logs/HEAD") => m.is_file(),
        // Only says where the files are, which is how the records were found.
        Some("gitdir") => m.is_file(),
        Some("reftable") => m.is_dir(),
        // Parts of the index, if the owner has it split.
        Some(r) => m.is_file() && r.starts_with("sharedindex."),
        None => false,
    };
    let files = tree_fingerprint(&repository.git_dir, asked).map_err(|e| e.to_string())?;
    let mounts = Mounts {
        read_only: &[(repository.common_dir.clone(), None)],
        ..Mounts::default()
    };
    let out = in_worktree(sandbox, repository, mounts, RECORDED, 1 << 20)?;
    if out.truncated {
        return Err("too many references".into());
    }
    Ok(crate::sha256_hex(&[files.as_bytes(), &out.stdout].concat()))
}

/// A new worktree with the fingerprints of its files and of Git's records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    pub repository: Repository,
    pub files: String,
    pub records: String,
}

/// Changes as a patch, and what is known to be missing from it.
#[derive(Debug)]
pub struct Patch {
    pub bytes: Vec<u8>,
    pub truncated: bool,
    pub notes: Vec<String>,
}

/// All changes Git records since the task's base commit, new files included,
/// as a patch `git apply` accepts. Touches neither repository nor worktree.
/// Git does not record empty directories or anything below a `.git` directory,
/// nor line endings that the repository's attributes normalize.
pub fn diff(
    sandbox: &Sandbox,
    repository: &Repository,
    workspace: &Path,
    ignored: bool,
    max: usize,
) -> Result<Patch> {
    let force = if ignored { "-f" } else { "" };
    let script = DIFF.replace("FORCE", force);
    let mounts = Mounts {
        read_only: &[
            (repository.common_dir.clone(), None),
            // A filter may run, but the files are not its business.
            (workspace.to_path_buf(), Some("/workspace")),
        ],
        ..Mounts::default()
    };
    let out = in_worktree(sandbox, repository, mounts, &script, max)?;
    let mut notes = Vec::new();
    if out
        .stderr
        .split(|b| *b == b'\n')
        .any(|l| l == b"koppa:ignored")
    {
        notes.push("ignored files are left out; --ignored shows them".into());
    }
    let missing = unrecorded(workspace);
    for (path, what) in missing.iter().take(MAX_NOTES) {
        // Escaped, because names are the task's choice and may hold anything.
        let mut name: String = format!("{path:?}").chars().take(200).collect();
        if name.len() >= 200 {
            name.push('…');
        }
        notes.push(format!("{name} is left out: {what}"));
    }
    if missing.len() > MAX_NOTES {
        notes.push(format!("{} more are left out", missing.len() - MAX_NOTES));
    }
    Ok(Patch {
        bytes: out.stdout,
        truncated: out.truncated,
        notes,
    })
}

/// Run a script on the worktree of a task. Its files, if mounted, are at
/// `/workspace`.
fn in_worktree(
    sandbox: &Sandbox,
    repository: &Repository,
    mounts: Mounts<'_>,
    script: &str,
    max: usize,
) -> Result<Output> {
    let script = format!("export GIT_DIR=\"$3\" GIT_WORK_TREE=/workspace\n{script}");
    let args = [
        &repository.base,
        text(&repository.common_dir)?,
        text(&repository.git_dir)?,
    ];
    run_git(sandbox, mounts, &script, args, max)
}

fn run_git(
    sandbox: &Sandbox,
    mounts: Mounts<'_>,
    script: &str,
    args: [&str; 3],
    max: usize,
) -> Result<Output> {
    let mut setup = format!(
        "export GIT_CONFIG_NOSYSTEM=1 GIT_OPTIONAL_LOCKS=0 GIT_CONFIG_COUNT={}",
        CONFIG.len()
    );
    for (i, (key, value)) in CONFIG.iter().enumerate() {
        setup += &format!(" GIT_CONFIG_KEY_{i}={key} GIT_CONFIG_VALUE_{i}={value}");
    }
    let script = format!("{setup}\n{script}");
    let argv = [&["sh", "-c", &script, "sh"], &args[..]].concat();
    let argv: Vec<String> = argv.into_iter().map(String::from).collect();
    // Success below must mean that Git ran, or an empty worktree would pass.
    sandbox.probe().map_err(|e| e.to_string())?;
    let out = sandbox
        .run_with(&argv, mounts, Vec::new(), &limits(max), || false)
        .map_err(|e| e.to_string())?;
    if out.code != Some(0) {
        // It can quote file names, which must not control a terminal.
        let plain = |c: char| if c.is_control() && c != '\n' { '?' } else { c };
        let why = String::from_utf8_lossy(&out.stderr);
        let why: String = why.trim().chars().take(2000).map(plain).collect();
        return Err(format!("git failed: {why}"));
    }
    Ok(out)
}
