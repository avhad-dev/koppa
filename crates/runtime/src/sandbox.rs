//! Linux command confinement with bubblewrap. Every other platform refuses.
//!
//! The command sees a read-only toolchain, private `/tmp` and `/dev/shm` that
//! are each bounded by `Limits::scratch_bytes`, and
//! optionally one writable directory at `/workspace`. It has no network, no
//! host environment, no inherited descriptors and its own PID namespace that
//! dies with this process.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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

#[derive(Clone, Debug)]
pub struct Limits {
    pub wall: Duration,
    pub output_bytes: usize,
    pub scratch_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            wall: Duration::from_secs(60),
            output_bytes: 64 * 1024,
            scratch_bytes: 64 * 1024 * 1024,
        }
    }
}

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
    /// `None` when the command was killed, so its effects are unknown.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    bwrap: Option<PathBuf>,
}

impl Sandbox {
    /// Use `KOPPA_BWRAP` or the first `bwrap` on `PATH`.
    pub fn detect() -> Sandbox {
        let bwrap = match std::env::var_os("KOPPA_BWRAP") {
            Some(p) => Some(PathBuf::from(p)),
            None => std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|d| d.join("bwrap"))
                    .find(|p| p.is_file())
            }),
        };
        Sandbox { bwrap }
    }

    fn base(&self, limits: &Limits) -> Result<Command, Unavailable> {
        if !cfg!(target_os = "linux") {
            return Err(Unavailable("no verified backend on this platform".into()));
        }
        let bwrap = self
            .bwrap
            .as_ref()
            .ok_or_else(|| Unavailable("bwrap not found".into()))?;
        // Descriptors opened by our parent would otherwise reach the command.
        close_fds::set_fds_cloexec_threadsafe(3, &[]);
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
        self.run_with(argv, workspace, &[], Vec::new(), limits, stop)
    }

    /// `run` with extra read-only mounts (host path, sandbox path) and stdin.
    pub fn run_with(
        &self,
        argv: &[String],
        workspace: Option<&Path>,
        read_only: &[(PathBuf, String)],
        stdin: Vec<u8>,
        limits: &Limits,
        stop: impl Fn() -> bool,
    ) -> Result<Output, Unavailable> {
        let mut c = self.base(limits)?;
        if let Some(ws) = workspace {
            if !ws.is_dir() {
                return Err(Unavailable("workspace is missing".into()));
            }
            c.arg("--bind")
                .arg(ws)
                .args(["/workspace", "--chdir", "/workspace"]);
        }
        for (host, inside) in read_only {
            if !host.exists() {
                return Err(Unavailable(format!("{} does not exist", host.display())));
            }
            c.arg("--ro-bind").arg(host).arg(inside);
        }
        c.args(["--remount-ro", "/", "--"]).args(argv);
        let mut child = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Unavailable(format!("cannot start bwrap: {e}")))?;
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
