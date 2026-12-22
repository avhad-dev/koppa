//! Linux command confinement with bubblewrap. Every other platform refuses.
//!
//! The command sees a read-only toolchain, private `/tmp` and `/dev/shm` that
//! are each bounded by `Limits::scratch_bytes`, and
//! optionally one writable directory at `/workspace`. It has no network, no
//! host environment, no inherited descriptors and its own PID namespace that
//! dies with this process. A system call filter (`seccomp`) covers what has no
//! namespace. A second stage inside (`confine`) sets resource limits and applies
//! Landlock to the same paths, independently of the mounts.
use crate::confine::{self, Policy};
use crate::seccomp;
use koppa_harness::Limits;
use rustix::io::{fcntl_setfd, FdFlags};
use rustix::process::{setrlimit, Resource, Rlimit};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Where the second stage is mounted.
const HELPER: &str = "/koppa";

/// Held while a descriptor is meant to be inherited by exactly one child.
static SPAWNING: Mutex<()> = Mutex::new(());

/// Existing members are mounted read-only; nothing else of the host is visible.
const TOOLCHAIN: [&str; 7] = [
    "/nix/store",
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/opt",
];

/// Writable in every sandbox: bounded scratch and harmless devices.
const WRITABLE: [&str; 8] = [
    "/tmp",
    "/dev/shm",
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
];

/// Confinement could not be established, so nothing was run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sandbox unavailable: {}", self.0)
    }
}
impl std::error::Error for Unavailable {}

#[derive(Debug)]
pub struct Output {
    /// `None` when koppa stopped the command, so its effects are unknown.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

/// Host paths made visible in addition to the toolchain.
#[derive(Clone, Copy, Default)]
pub struct Mounts<'a> {
    /// Writable at `/workspace`, which is also the working directory. A `.git`
    /// file in it, the pointer of a Git worktree, stays read-only.
    pub workspace: Option<&'a Path>,
    /// Read-only, at the given path or at the same path as on the host.
    pub read_only: &'a [(PathBuf, Option<&'a str>)],
    /// Writable, at the same path as on the host.
    pub writable: &'a [PathBuf],
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    bwrap: Option<PathBuf>,
    /// The `koppa` binary, which runs the second stage.
    helper: PathBuf,
}

impl Sandbox {
    /// Use `KOPPA_BWRAP` or the first `bwrap` on `PATH`.
    pub fn detect(helper: PathBuf) -> Sandbox {
        let bwrap = match std::env::var_os("KOPPA_BWRAP") {
            Some(p) => Some(PathBuf::from(p)),
            None => std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|d| d.join("bwrap"))
                    .find(|p| p.is_file())
            }),
        };
        Sandbox { bwrap, helper }
    }

    /// See `seccomp`. This process gives up its own core dumps with it, which
    /// would hold prompts and the owner's token.
    fn stop_core_dumps() -> Result<(), Unavailable> {
        let one = Rlimit {
            current: Some(1),
            maximum: Some(1),
        };
        let pattern = std::fs::read_to_string("/proc/sys/kernel/core_pattern");
        // Zero, where it cannot be raised, only works for dumps to plain files.
        let piped = !pattern.is_ok_and(|p| !p.starts_with(['|', '@']));
        match setrlimit(Resource::Core, one) {
            Err(e) if piped => Err(Unavailable(format!("cannot turn off core dumps: {e}"))),
            _ => Ok(()),
        }
    }

    fn base(&self, limits: &Limits) -> Result<Command, Unavailable> {
        if !cfg!(target_os = "linux") {
            return Err(Unavailable("no verified backend on this platform".into()));
        }
        let bwrap = self
            .bwrap
            .as_ref()
            .ok_or_else(|| Unavailable("bwrap not found".into()))?;
        Sandbox::stop_core_dumps()?;
        let mut c = Command::new(bwrap);
        c.env_clear().args([
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
            "--cap-drop",
            "ALL",
            "--clearenv",
            "--hostname",
            "koppa",
        ]);
        for dir in TOOLCHAIN {
            match std::fs::symlink_metadata(dir) {
                // Merged-/usr systems: keep `/bin -> usr/bin` a link.
                Ok(m) if m.is_symlink() => {
                    if let Ok(target) = std::fs::read_link(dir) {
                        c.arg("--symlink").arg(target).arg(dir);
                    }
                }
                Ok(m) if m.is_dir() => {
                    c.args(["--ro-bind", dir, dir]);
                }
                _ => {}
            }
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::env::split_paths(&path)
                .filter(|p| TOOLCHAIN.iter().any(|t| p.starts_with(t)))
                .chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]),
        )
        .map_err(|e| Unavailable(e.to_string()))?;
        c.args(["--proc", "/proc", "--dev", "/dev"]);
        // These list the owner's kernel keys, which `seccomp` makes unusable.
        for list in ["/proc/keys", "/proc/key-users"] {
            if Path::new(list).exists() {
                c.args(["--ro-bind", "/dev/null", list]);
            }
        }
        for dir in ["/tmp", "/dev/shm"] {
            c.args(["--size", &limits.scratch_bytes.to_string(), "--tmpfs", dir]);
        }
        // `/dev` itself is an unbounded tmpfs; the two mounts above stay writable.
        c.args(["--remount-ro", "/dev"])
            .arg("--setenv")
            .arg("PATH")
            .arg(path)
            .args(["--setenv", "HOME", "/tmp", "--setenv", "LANG", "C.UTF-8"]);
        Ok(c)
    }

    /// Prove that confinement works here before anything is authorized to run.
    pub fn probe(&self) -> Result<(), Unavailable> {
        let limits = Limits {
            wall: Duration::from_secs(10),
            ..Limits::default()
        };
        let argv = ["sh".to_string(), "-c".into(), "exit 42".into()];
        let out = self.run(&argv, None, &limits, || false)?;
        if out.code == Some(42) {
            Ok(())
        } else {
            let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(Unavailable(format!("probe failed: {why}")))
        }
    }

    /// Run `argv`; `stop` is polled and kills the command when it turns true.
    pub fn run(
        &self,
        argv: &[String],
        workspace: Option<&Path>,
        limits: &Limits,
        stop: impl Fn() -> bool,
    ) -> Result<Output, Unavailable> {
        let mounts = Mounts {
            workspace,
            ..Mounts::default()
        };
        self.run_with(argv, mounts, Vec::new(), limits, stop)
    }

    /// `run` with extra mounts and stdin.
    pub fn run_with(
        &self,
        argv: &[String],
        mounts: Mounts<'_>,
        stdin: Vec<u8>,
        limits: &Limits,
        stop: impl Fn() -> bool,
    ) -> Result<Output, Unavailable> {
        let mut c = self.base(limits)?;
        let mut policy = Policy {
            memory_bytes: limits.memory_bytes,
            processes: limits.processes,
            file_bytes: limits.file_bytes,
            read: TOOLCHAIN.map(PathBuf::from).to_vec(),
            write: WRITABLE.map(PathBuf::from).to_vec(),
        };
        policy
            .read
            .extend(["/proc", "/dev", HELPER].map(PathBuf::from));
        let present = |p: &Path| match p.exists() {
            true => Ok(()),
            false => Err(Unavailable(format!("{} does not exist", p.display()))),
        };
        if let Some(ws) = mounts.workspace {
            if !ws.is_dir() {
                return Err(Unavailable("workspace is missing".into()));
            }
            c.arg("--bind")
                .arg(ws)
                .args(["/workspace", "--chdir", "/workspace"]);
            let pointer = ws.join(".git");
            if pointer.symlink_metadata().is_ok_and(|m| m.is_file()) {
                c.arg("--ro-bind").arg(pointer).arg("/workspace/.git");
            }
            policy.write.push("/workspace".into());
        }
        for (host, inside) in mounts.read_only {
            present(host)?;
            let inside = inside.map_or(host.clone(), PathBuf::from);
            c.arg("--ro-bind").arg(host).arg(&inside);
            policy.read.push(inside);
        }
        for path in mounts.writable {
            present(path)?;
            c.arg("--bind").arg(path).arg(path);
            policy.write.push(path.clone());
        }
        let failed = |e: std::io::Error| Unavailable(format!("cannot start bwrap: {e}"));
        let filter = seccomp::filter().map_err(failed)?;
        c.args(["--seccomp", &filter.as_raw_fd().to_string()]);
        c.arg("--ro-bind")
            .arg(&self.helper)
            .args([
                HELPER,
                "--remount-ro",
                "/",
                "--",
                HELPER,
                confine::SUBCOMMAND,
            ])
            .arg(policy.encode())
            .args(argv);
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawned = {
            let _one = SPAWNING.lock().unwrap_or_else(|e| e.into_inner());
            // Descriptors opened by our parent would otherwise reach the
            // command. Only the filter may, and bubblewrap closes it.
            close_fds::set_fds_cloexec_threadsafe(3, &[]);
            let keep = fcntl_setfd(&filter, FdFlags::empty());
            let spawned = keep.map_err(Into::into).and_then(|()| c.spawn());
            drop(filter);
            spawned
        };
        let mut child = spawned.map_err(failed)?;
        let readers = (
            capture(child.stdout.take(), limits.output_bytes),
            capture(child.stderr.take(), limits.output_bytes),
        );
        // A command that never reads must not block us, so feed it from a thread.
        // It ends when the pipe closes, at the latest when the command dies.
        if let Some(mut pipe) = child.stdin.take() {
            std::thread::spawn(move || pipe.write_all(&stdin));
        }
        let deadline = Instant::now() + limits.wall;
        let mut nap = Duration::from_millis(1);
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if Instant::now() < deadline && !stop() => {
                    std::thread::sleep(nap);
                    nap = (nap * 2).min(Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let (stdout, a) = readers.0.join().unwrap_or_default();
        let (stderr, b) = readers.1.join().unwrap_or_default();
        Ok(Output {
            code,
            stdout,
            stderr,
            truncated: a || b,
        })
    }
}

/// Keep the first `max` bytes and drain the rest so the writer never stalls.
fn capture(
    pipe: Option<impl Read + Send + 'static>,
    max: usize,
) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let (mut kept, mut truncated, mut buf) = (Vec::new(), false, [0u8; 8192]);
        if let Some(mut pipe) = pipe {
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let take = n.min(max - kept.len());
                kept.extend_from_slice(&buf[..take]);
                truncated |= take < n;
            }
        }
        (kept, truncated)
    })
}
