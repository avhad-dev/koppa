//! Real confinement checks. On Linux these need a working bubblewrap and must
//! not be skipped; elsewhere only refusal is checked.
#![forbid(unsafe_code)]
use koppa_harness::Limits;
use koppa_runtime::sandbox::{Output, Sandbox};
use std::path::Path;
use std::time::{Duration, Instant};

fn sandbox() -> Sandbox {
    Sandbox::detect(env!("CARGO_BIN_EXE_koppa").into())
}
fn sh(script: &str, ws: Option<&Path>, limits: &Limits) -> Output {
    let argv = ["sh".to_string(), "-c".into(), script.into()];
    sandbox().run(&argv, ws, limits, || false).unwrap()
}
fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[cfg(not(target_os = "linux"))]
#[test]
fn sandbox_refuses_on_unsupported_platforms() {
    assert!(sandbox().probe().is_err());
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    #[test]
    fn sandbox_allows_the_workspace_and_denies_the_host() {
        sandbox().probe().expect("bubblewrap must work on Linux");
        let outer = tempfile::tempdir().unwrap();
        let ws = outer.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        std::fs::write(outer.path().join("secret"), "host-secret").unwrap();
        let limits = Limits::default();
        let ok = sh("echo made > out && cat out", Some(&ws), &limits);
        assert_eq!(
            (ok.code, ok.stdout.as_slice()),
            (Some(0), b"made\n".as_slice())
        );
        assert_eq!(std::fs::read(ws.join("out")).unwrap(), b"made\n");

        let secret = outer.path().join("secret");
        let home = std::env::var("HOME").unwrap_or("/home".into());
        // Prove the tools exist, so that a denial below is not "not found".
        let tools = sh("command -v unshare mount", None, &limits);
        assert_eq!(tools.code, Some(0), "util-linux missing from the toolchain");
        for denied in [
            format!("cat {}", secret.display()),
            format!("echo x > {}/escaped", outer.path().display()),
            "cat ../secret".into(),
            format!("ls {home}/"),
            "ls /home/ /root/".into(),
            "cat /etc/passwd".into(),
            "echo x > /usr/koppa-probe".into(),
            "echo x > /nix/store/koppa-probe".into(),
            "echo x > /koppa-probe".into(),
            "unshare -U true".into(),
            "mount -t tmpfs none /tmp".into(),
        ] {
            let o = sh(&denied, Some(&ws), &limits);
            assert_ne!(o.code, Some(0), "allowed: {denied}: {}", text(&o));
            assert_ne!(o.code, Some(127), "never ran: {denied}");
            assert!(!text(&o).contains("host-secret"));
        }
        assert!(!outer.path().join("escaped").exists());
    }

    #[test]
    fn sandbox_has_no_network_environment_or_host_processes() {
        // A live listener proves denial is isolation, not a dead port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
        let limits = Limits::default();
        let o = sh(
            &format!("exec bash -c 'echo > /dev/tcp/127.0.0.1/{port}'"),
            None,
            &limits,
        );
        assert_ne!(o.code, Some(0));
        std::env::set_var("KOPPA_TEST_CANARY", "env-secret");
        assert!(!text(&sh("env", None, &limits)).contains("env-secret"));
        let pids = sh("ls /proc | grep -c '^[0-9]'", None, &limits);
        let n: u32 = text(&pids).trim().parse().unwrap();
        assert!(n < 10, "sees {n} processes");
    }

    #[test]
    fn sandbox_cannot_reach_kernel_keys_or_the_kernel_log() {
        // Keyrings belong to the user, not to a namespace. The calls name only
        // the caller's own process keyring, so a failing test changes nothing.
        let script = r#"
import ctypes, mmap, os, platform
x86 = platform.machine() == "x86_64"
add, request, control, log = (248, 249, 250, 103) if x86 else (217, 218, 219, 116)
libc = ctypes.CDLL(None, use_errno=True)
wide = lambda n: ctypes.c_long(n)
def denied(number, *args):
    ctypes.set_errno(0)
    assert libc.syscall(wide(number), *args) == -1, number
    assert ctypes.get_errno() == 1, (number, ctypes.get_errno())
denied(add, b"user", b"koppa-test", b"x", wide(1), wide(-2))
denied(request, b"user", b"koppa-test", None, wide(0))
denied(control, wide(0), wide(-2), wide(0))
denied(log, wide(10), None, wide(0))
if x86:
    denied(0x40000000 | control, wide(0), wide(-2), wide(0))
    # The same keyctl through the 32-bit entry point: mov eax, 288; int 0x80; ret
    page = mmap.mmap(-1, 4096, prot=mmap.PROT_READ | mmap.PROT_WRITE | mmap.PROT_EXEC)
    page.write(bytes.fromhex("b820010000cd80c3"))
    at = ctypes.addressof(ctypes.c_char.from_buffer(page))
    assert ctypes.CFUNCTYPE(ctypes.c_int)(at)() == -1
for name in ("/proc/keys", "/proc/key-users"):
    try:
        assert open(name).read() == "", name
    except OSError:
        pass
print("keys-checked")
"#;
        let argv = ["python3".to_string(), "-c".into(), script.into()];
        let o = sandbox().run(&argv, None, &Limits::default(), || false);
        let out = text(&o.unwrap());
        assert!(out.contains("keys-checked"), "{out}");
    }

    #[test]
    fn sandbox_opens_only_sockets_that_stay_inside() {
        // vsock (40) ignores network namespaces. Denied kinds must fail as the
        // filter's EPERM, not because this kernel happens to lack them.
        let script = r#"
import ctypes, errno, platform, socket
for family in range(64):
    try:
        socket.socket(family, socket.SOCK_STREAM).close()
        result = 0
    except OSError as e:
        result = e.errno
    inside = family in (socket.AF_UNIX, socket.AF_INET, socket.AF_INET6, socket.AF_NETLINK)
    assert (result != errno.EPERM) if inside else (result == errno.EPERM), (family, result)
libc = ctypes.CDLL(None, use_errno=True)
perf = 298 if platform.machine() == "x86_64" else 241
for number in (425, perf):
    assert libc.syscall(ctypes.c_long(number), None, None) == -1
    assert ctypes.get_errno() == errno.EPERM, number
a, b = socket.socketpair()
a.send(b"sockets-checked")
print(b.recv(100).decode())
"#;
        let argv = ["python3".to_string(), "-c".into(), script.into()];
        let o = sandbox().run(&argv, None, &Limits::default(), || false);
        let out = text(&o.unwrap());
        assert!(out.contains("sockets-checked"), "{out}");
    }

    #[test]
    fn sandbox_has_its_own_session() {
        // Otherwise a command could type into the owner's terminal. A session
        // that started outside the PID namespace shows up as 0.
        let script = "read -r _ _ _ _ _ session _ < /proc/self/stat; test $session != 0";
        assert_eq!(sh(script, None, &Limits::default()).code, Some(0));
    }

    #[test]
    fn sandbox_starts_many_commands_at_once() {
        let start = |i: usize| {
            move || {
                text(&sh(
                    &format!("echo {i}; ls /proc/self/fd | wc -l"),
                    None,
                    &Limits::default(),
                ))
            }
        };
        let running: Vec<_> = (0..24).map(|i| std::thread::spawn(start(i))).collect();
        for (i, r) in running.into_iter().enumerate() {
            // stdin, stdout, stderr and the directory itself.
            assert_eq!(r.join().unwrap(), format!("{i}\n4\n"));
        }
    }

    #[test]
    fn sandbox_hides_descriptors_inherited_by_koppa() {
        // The shell opens fd 9 on a secret, then runs this test binary, which
        // starts the sandbox. The command must not find the descriptor.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret"), "fd-secret").unwrap();
        let o = std::process::Command::new("sh")
            .arg("-c")
            .arg("exec 9<\"$1\"; \"$2\" --exact linux::child_fds --ignored --nocapture")
            .arg("sh")
            .arg(dir.path().join("secret"))
            .arg(std::env::current_exe().unwrap())
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&o.stdout);
        assert!(o.status.success() && out.contains("fds-checked"), "{out}");
        assert!(!out.contains("fd-secret"), "{out}");
    }
    #[test]
    #[ignore = "helper run by sandbox_hides_descriptors_inherited_by_koppa"]
    fn child_fds() {
        assert!(Path::new("/proc/self/fd/9").exists(), "fixture lost fd 9");
        let o = sh("cat <&9; echo fds-checked", None, &Limits::default());
        println!("{}", text(&o));
    }

    #[test]
    fn sandbox_bounds_time_output_and_scratch() {
        let limits = Limits {
            wall: Duration::from_millis(500),
            output_bytes: 1000,
            scratch_bytes: 1024 * 1024,
            ..Limits::default()
        };
        let start = Instant::now();
        let ws = tempfile::tempdir().unwrap();
        let o = sh(
            "(sleep 1; echo late > late) & sleep 30",
            Some(ws.path()),
            &limits,
        );
        assert_eq!(o.code, None);
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1200));
        assert!(
            !ws.path().join("late").exists(),
            "a descendant outlived the command"
        );
        let o = sh("head -c 100000 /dev/zero", None, &limits);
        assert_eq!((o.stdout.len(), o.truncated), (1000, true));
        for target in ["/tmp/big", "/dev/shm/big", "/dev/big"] {
            let o = sh(
                &format!("head -c 5000000 /dev/zero > {target}"),
                None,
                &limits,
            );
            assert_ne!(o.code, Some(0), "{target} is unbounded");
        }
        let gone = ws.path().join("gone");
        let argv = ["true".to_string()];
        assert!(sandbox()
            .run(&argv, Some(&gone), &limits, || false)
            .is_err());
    }

    #[test]
    fn sandbox_bounds_memory_processes_and_file_size() {
        let ws = tempfile::tempdir().unwrap();
        let limits = Limits {
            memory_bytes: 256 << 20,
            processes: 20,
            file_bytes: 1 << 20,
            ..Limits::default()
        };
        let run = |script: &str, limits: &Limits| sh(script, Some(ws.path()), limits).code;
        // Each command works with the defaults and fails under the limit.
        for script in [
            "head -c 5000000 /dev/zero > big && test $(stat -c %s big) = 5000000",
            "for i in $(seq 40); do sleep 0.3 & done; test $(jobs -r | wc -l) = 40",
            "head -c 400000000 /dev/zero | tail -n 1 | wc -c",
            "ulimit -n 1024 && ulimit -c 0 && ! ulimit -n 4096 && test $(ulimit -v) = unlimited -o $(ulimit -v) -gt 1000000",
        ] {
            assert_eq!(run(script, &Limits::default()), Some(0), "{script}");
            assert_ne!(run(&format!("set -o pipefail; {script}"), &limits), Some(0), "unbounded: {script}");
        }
        std::fs::remove_file(ws.path().join("big")).unwrap();
    }

    #[test]
    fn sandbox_missing_backend_fails_closed() {
        let exe = std::env::current_exe().unwrap();
        for bad in ["/nonexistent/bwrap", "/bin/sh"] {
            let o = std::process::Command::new(&exe)
                .args(["--exact", "linux::child_probe", "--ignored"])
                .env("KOPPA_BWRAP", bad)
                .status()
                .unwrap();
            assert!(!o.success(), "{bad} accepted as a sandbox");
        }
    }
    #[test]
    #[ignore = "helper run by sandbox_missing_backend_fails_closed"]
    fn child_probe() {
        sandbox().probe().unwrap();
    }
}
