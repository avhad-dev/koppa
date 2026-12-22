//! Real confinement checks. On Linux these need a working bubblewrap and must
//! not be skipped; elsewhere only refusal is checked.
#![forbid(unsafe_code)]
use koppa_runtime::sandbox::{Limits, Output, Sandbox};
use std::path::Path;
use std::time::{Duration, Instant};

fn sh(script: &str, ws: Option<&Path>, limits: &Limits) -> Output {
    let argv = ["sh".to_string(), "-c".into(), script.into()];
    Sandbox::detect().run(&argv, ws, limits, || false).unwrap()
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
    assert!(Sandbox::detect().probe().is_err());
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    #[test]
    fn sandbox_allows_the_workspace_and_denies_the_host() {
        Sandbox::detect()
            .probe()
            .expect("bubblewrap must work on Linux");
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
        assert!(Sandbox::detect()
            .run(&argv, Some(&gone), &limits, || false)
            .is_err());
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
        Sandbox::detect().probe().unwrap();
    }
}
