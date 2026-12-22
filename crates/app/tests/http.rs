//! The HTTP API over a plain socket, so the client shares no code with it.
#![forbid(unsafe_code)]
mod common;
use common::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::time::Duration;

struct Server {
    child: Child,
    address: String,
    token: String,
}

impl Server {
    fn start(k: &Koppa, park: Option<&str>) -> Server {
        let mut c = k.command(&["serve", "--listen", "127.0.0.1:0"]);
        if let Some(point) = park {
            c.env("KOPPA_PARK_AT", point)
                .env("KOPPA_PARK_FILE", k.dir.path().join("marker"));
        }
        let mut child = c
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let address = line.trim().rsplit("//").next().unwrap().to_string();
        let token = std::fs::read_to_string(k.state().join("token")).unwrap();
        Server {
            child,
            address,
            token,
        }
    }

    fn open(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> TcpStream {
        let mut s = TcpStream::connect(&self.address).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let extra: String = headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}\r\n"))
            .collect();
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n{extra}\r\n{body}",
            body.len()
        )
        .unwrap();
        s
    }

    fn raw(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut text = String::new();
        // A server that rejects a large body may close before reading it all.
        let _ = self
            .open(method, path, headers, body)
            .read_to_string(&mut text);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        (
            head.split(' ').nth(1).unwrap().parse().unwrap(),
            body.to_string(),
        )
    }

    fn call(&self, method: &str, path: &str, extra: &[(&str, &str)], body: &str) -> (u16, Value) {
        let bearer = format!("Bearer {}", self.token);
        let mut headers = vec![("Authorization", bearer.as_str())];
        headers.extend(extra);
        let (status, body) = self.raw(method, path, &headers, body);
        (
            status,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    fn submit(&self, key: &str, v: &Value) -> (u16, Value) {
        self.call(
            "POST",
            "/v1/tasks",
            &[("Idempotency-Key", key)],
            &v.to_string(),
        )
    }

    fn wait_for(&self, id: &str, phase: &str) {
        wait(phase, || {
            self.call("GET", &format!("/v1/tasks/{id}"), &[], "").1["phase"] == phase
        });
    }

    /// Whole event stream: it ends when the task has ended.
    fn events(&self, id: &str, extra: &[(&str, &str)], query: &str) -> Vec<i64> {
        let (status, body) = self.call("GET", &format!("/v1/tasks/{id}/events{query}"), extra, "");
        assert_eq!(status, 200);
        let body = body.as_str().unwrap().to_string();
        let data = body.lines().filter_map(|l| l.strip_prefix("data: "));
        data.map(|d| {
            serde_json::from_str::<Value>(d).unwrap()["seq"]
                .as_i64()
                .unwrap()
        })
        .collect()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn happy() -> Value {
    script(&[write("artifact.txt", "ok"), finish()])
}

#[test]
fn auth_is_required_everywhere_except_health() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let (status, body) = s.raw("GET", "/health", &[], "");
    assert_eq!(
        (status, serde_json::from_str(&body).unwrap()),
        (200, json!({"version": 1, "status": "ok"}))
    );
    let wrong = format!("Bearer {}", "0".repeat(64));
    let routes = [
        ("GET", "/v1/tasks"),
        ("POST", "/v1/tasks"),
        ("GET", "/v1/tasks/x"),
        ("POST", "/v1/tasks/x/cancel"),
        ("POST", "/v1/tasks/x/resume"),
        ("GET", "/v1/tasks/x/events"),
    ];
    for (method, path) in routes {
        for headers in [
            vec![],
            vec![("Authorization", wrong.as_str())],
            vec![("Authorization", "Basic eDp4")],
        ] {
            let (status, body) = s.raw(method, path, &headers, "{}");
            assert_eq!(status, 401, "{method} {path}");
            assert!(!body.contains(&s.token));
        }
    }
    assert_eq!(s.call("GET", "/v1/tasks", &[], "").0, 200);
    let o = k.run(&["serve", "--listen", "0.0.0.0:0"]);
    assert_eq!(o.status.code(), Some(1), "must not listen publicly");
}

#[test]
fn replay_over_http_is_idempotent_and_input_is_validated() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let (status, t) = s.submit("k", &happy());
    assert_eq!(status, 201);
    let id = t["id"].as_str().unwrap();
    s.wait_for(id, "succeeded");
    assert_eq!(s.submit("k", &happy()).0, 200);
    assert_eq!(s.submit("k", &script(&[finish()])).0, 409);
    assert_eq!(
        s.call("POST", "/v1/tasks", &[], &happy().to_string()).0,
        400
    );
    assert_eq!(s.submit("bad", &json!({"version": 1})).0, 422);
    assert_eq!(
        s.call("POST", "/v1/tasks", &[("Idempotency-Key", "j")], "{")
            .0,
        400
    );
    let mut huge = happy();
    huge["objective"] = json!("x".repeat(2 << 20));
    assert_eq!(s.submit("huge", &huge).0, 413);
    assert_eq!(
        s.call("GET", "/v1/tasks", &[], "")
            .1
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(s.call("GET", "/v1/tasks/nope", &[], "").0, 404);
    assert_eq!(
        s.call("POST", &format!("/v1/tasks/{id}/resume"), &[], "").0,
        409
    );
    assert_eq!(
        s.call("POST", &format!("/v1/tasks/{id}/cancel"), &[], "").0,
        409
    );
}

#[test]
fn audit_event_stream_resumes_from_a_cursor() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let id = s.submit("k", &happy()).1["id"]
        .as_str()
        .unwrap()
        .to_string();
    let all = s.events(&id, &[], "");
    assert_eq!(all.len(), 6);
    assert!(all.windows(2).all(|w| w[0] < w[1]));
    let cursor = all[2].to_string();
    assert_eq!(s.events(&id, &[("Last-Event-ID", &cursor)], ""), all[3..]);
    assert_eq!(s.events(&id, &[], &format!("?after={cursor}")), all[3..]);
    assert_eq!(
        s.call("GET", &format!("/v1/tasks/{id}/events?after=x"), &[], "")
            .0,
        400
    );
}

#[test]
fn crash_of_the_server_and_lost_clients_do_not_lose_work() {
    let k = Koppa::new();
    let s = Server::start(&k, Some("after_effect"));
    // Submit, then hang up without reading the answer.
    let auth = format!("Bearer {}", s.token);
    let headers = [("Authorization", auth.as_str()), ("Idempotency-Key", "k")];
    let gone = s.open("POST", "/v1/tasks", &headers, &happy().to_string());
    wait("the effect", || k.dir.path().join("marker").exists());
    drop(gone);
    drop(s);
    let s = Server::start(&k, None);
    let (status, t) = s.submit("k", &happy());
    assert_eq!(status, 200, "the lost submission was durable");
    let id = t["id"].as_str().unwrap();
    s.wait_for(id, "succeeded");
    let kinds = k.kinds(id);
    assert_eq!(kinds[3..5], ["recover", "reconcile"]);
}

#[test]
fn cancel_and_resume_over_http() {
    let k = Koppa::new();
    let f = k.file("s.json", &happy());
    let t = k.json(&["submit", &f, "--queue"], 0);
    let id = t["id"].as_str().unwrap().to_string();
    k.json(&["pause", &id], 0);
    let s = Server::start(&k, None);
    assert_eq!(
        s.call("GET", &format!("/v1/tasks/{id}"), &[], "").1["phase"],
        "paused"
    );
    assert_eq!(
        s.call("POST", &format!("/v1/tasks/{id}/resume"), &[], "").0,
        202
    );
    s.wait_for(&id, "succeeded");

    // A worker that was told to stop may hold the task a little longer.
    let t = k.json(&["submit", &f, "--queue", "--key", "held"], 0);
    let held = t["id"].as_str().unwrap();
    k.json(&["pause", held], 0);
    let lock = std::fs::File::create(k.state().join("locks").join(held)).unwrap();
    lock.lock().unwrap();
    let path = format!("/v1/tasks/{held}/resume");
    assert_eq!(s.call("POST", &path, &[], "").0, 202);
    std::thread::sleep(Duration::from_millis(500));
    drop(lock);
    s.wait_for(held, "succeeded");

    k.json(&["submit", &f, "--queue", "--key", "two"], 0);
    let list = s.call("GET", "/v1/tasks", &[], "").1;
    let two = list[2]["id"].as_str().unwrap();
    let (status, t) = s.call("POST", &format!("/v1/tasks/{two}/cancel"), &[], "");
    assert_eq!((status, &t["phase"]), (200, &json!("cancelled")));
}

/// Caddy with its own throwaway certificate authority, as in deploy/Caddyfile.
#[test]
fn https_client_trusts_only_the_given_authority() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let caddy = std::process::Command::new("caddy")
        .args([
            "run",
            "--config",
            &repo("deploy/Caddyfile"),
            "--adapter",
            "caddyfile",
        ])
        .env("KOPPA_HTTPS_PORT", &port)
        .env("KOPPA_UPSTREAM", &s.address)
        .env("XDG_DATA_HOME", k.dir.path().join("caddy"))
        .env("XDG_CONFIG_HOME", k.dir.path().join("caddy"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _caddy = Guard(caddy);
    let ca = k
        .dir
        .path()
        .join("caddy/caddy/pki/authorities/local/root.crt");
    wait("Caddy", || {
        ca.exists() && TcpStream::connect(format!("127.0.0.1:{port}")).is_ok()
    });
    let url = format!("https://localhost:{port}");
    let remote = |extra: &[&str], args: &[&str]| {
        let mut all = vec!["--server", url.as_str(), "--json"];
        all.extend(extra);
        all.extend(args);
        k.run(&all)
    };
    let trusted = ["--ca", ca.to_str().unwrap()];
    // The certificate can lag the socket by a moment.
    wait("the certificate", || {
        remote(&trusted, &["list"]).status.success()
    });

    let f = k.file("s.json", &happy());
    let o = remote(&trusted, &["submit", &f, "--key", "k"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let t: Value = serde_json::from_slice(&o.stdout).unwrap();
    let id = t["id"].as_str().unwrap();
    assert_eq!(t["phase"], "succeeded");
    // The stream is flushed through the proxy and resumes from a cursor.
    let events = remote(&trusted, &["events", id, "--after", "3"]).stdout;
    assert_eq!(String::from_utf8(events).unwrap().lines().count(), 3);
    assert!(
        !remote(&trusted, &["cancel", id]).status.success(),
        "ended tasks cannot be cancelled"
    );
    // A task that does not end keeps its stream open, but not for nobody.
    let paused = k.json(&["submit", &f, "--queue", "--key", "p"], 0);
    let paused = paused["id"].as_str().unwrap();
    k.json(&["pause", paused], 0);
    let events = k.lines(&["events", paused], 0).len();
    assert!(events > 0);
    // Nobody reads at all, or until there is nothing more to read for now.
    for read in [0, events] {
        let mut reader = k
            .command(&["--server", &url, "--ca", trusted[1], "events", paused])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(reader.stdout.take().unwrap());
        for _ in 0..read {
            out.read_line(&mut String::new()).unwrap();
        }
        // As long as somebody reads, it waits for more.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let early = reader.try_wait().unwrap();
        drop(out);
        let mut ended = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while ended.is_none() && std::time::Instant::now() < deadline {
            ended = reader.try_wait().unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = reader.kill();
        let _ = reader.wait();
        assert_eq!(early, None, "after {read} events");
        assert_eq!(ended.and_then(|s| s.code()), Some(0), "after {read} events");
    }
    // An error stays one, even if nobody reads.
    for wrong in [&["events", "t-none"][..], &["events", paused, "--after=-5"]] {
        let mut c = k.command(&["--server", &url, "--ca", trusted[1]]);
        let mut child = c.args(wrong).stdout(Stdio::piped()).spawn().unwrap();
        drop(child.stdout.take());
        assert_eq!(child.wait().unwrap().code(), Some(1), "{wrong:?}");
    }

    let untrusted = remote(&[], &["list"]);
    assert!(!untrusted.status.success());
    assert!(String::from_utf8_lossy(&untrusted.stderr)
        .to_lowercase()
        .contains("certificate"));
    let bad = k.dir.path().join("bad-token");
    std::fs::write(&bad, "0".repeat(64)).unwrap();
    let o = remote(
        &[&trusted[..], &["--token-file", bad.to_str().unwrap()]].concat(),
        &["list"],
    );
    assert!(String::from_utf8_lossy(&o.stderr).contains("401"));
    // Being trusted by the system is not enough.
    let o = k
        .command(&["--server", &url, "list"])
        .env("SSL_CERT_FILE", &ca)
        .output()
        .unwrap();
    assert!(!o.status.success(), "trusts the system's certificate store");
    let before = k.run(&["vault", "search", "x"]).stdout;
    assert!(!remote(&trusted, &["vault", "rebuild"]).status.success());
    assert_eq!(k.run(&["vault", "search", "x"]).stdout, before);
    let o = k.run(&["--server", "http://example.invalid", "list"]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("only sent over https"));
}

/// A server that can redirect decides where the client goes, so it never does.
#[test]
fn https_client_does_not_follow_redirects() {
    use std::io::{Read, Write};
    let k = Koppa::new();
    let token = k.dir.path().join("t");
    std::fs::write(&token, "secret").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let target = url.clone();
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut c = connection.unwrap();
            let _ = c.read(&mut [0; 4096]);
            let first = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let answer = match first {
                true => format!("307 Temporary Redirect\r\nLocation: {target}/v1/tasks?offset=9"),
                false => "200 OK".into(),
            };
            let _ = write!(
                c,
                "HTTP/1.1 {answer}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]"
            );
        }
    });
    let args = [
        "--server",
        &url,
        "--token-file",
        token.to_str().unwrap(),
        "list",
    ];
    assert!(!k.run(&args).status.success());
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
}

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_frees_the_server_and_resume_is_not_lost() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let mut slow = script(&[]);
    slow["provider"] = json!({"kind": "process", "argv": ["sleep", "600"]});
    // As many as the server works on at once.
    let ids: Vec<_> = (0..4)
        .map(|i| {
            s.submit(&format!("k{i}"), &slow).1["id"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    ids.iter().for_each(|id| s.wait_for(id, "running"));
    // Paused and resumed in the same breath, while the provider still runs.
    k.json(&["pause", &ids[0]], 0);
    let resume = format!("/v1/tasks/{}/resume", ids[0]);
    assert_eq!(s.call("POST", &resume, &[], "").0, 202);
    s.wait_for(&ids[0], "running");
    for id in &ids {
        let t = s.call("POST", &format!("/v1/tasks/{id}/cancel"), &[], "").1;
        assert_eq!(t["phase"], "cancelled");
    }
    let id = s.submit("next", &happy()).1["id"]
        .as_str()
        .unwrap()
        .to_string();
    s.wait_for(&id, "succeeded");
}

#[test]
fn limits_on_pages_and_event_streams() {
    let k = Koppa::new();
    let mut big = happy();
    big["objective"] = json!("x".repeat(900_000));
    for i in 0..7 {
        let f = k.file("s.json", &big);
        k.json(&["submit", &f, "--queue", "--key", &i.to_string()], 0);
        k.json(
            &["pause", k.lines(&["list"], 0)[i]["id"].as_str().unwrap()],
            0,
        );
    }
    let s = Server::start(&k, None);
    let mut seen = Vec::new();
    loop {
        let page = s
            .call("GET", &format!("/v1/tasks?offset={}", seen.len()), &[], "")
            .1;
        let page = page.as_array().unwrap().clone();
        assert!(page.len() < 7, "an unbounded page");
        if page.is_empty() {
            break;
        }
        seen.extend(
            page.into_iter()
                .map(|t| t["id"].as_str().unwrap().to_string()),
        );
    }
    assert_eq!(seen.len(), 7);
    assert_eq!(s.call("GET", "/v1/tasks?offset=-1", &[], "").0, 400);

    let auth = format!("Bearer {}", s.token);
    let path = format!("/v1/tasks/{}/events", seen[0]);
    let open = || s.open("GET", &path, &[("Authorization", &auth)], "");
    let mut streams: Vec<_> = (0..64).map(|_| open()).collect();
    for stream in &mut streams {
        let mut head = [0; 12];
        stream.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"HTTP/1.1 200");
    }
    assert_eq!(s.call("GET", &path, &[], "").0, 503);
    assert_eq!(s.call("GET", "/v1/tasks", &[], "").0, 200);
    // Hanging up gives the places back.
    drop(streams);
    wait("a free stream", || {
        let mut head = [0; 12];
        // Refused or cut off counts as "not yet".
        open().read_exact(&mut head).is_ok() && &head == b"HTTP/1.1 200"
    });
}

#[test]
fn security_internal_errors_stay_internal() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let id = s.submit("k", &happy()).1["id"]
        .as_str()
        .unwrap()
        .to_string();
    s.wait_for(&id, "succeeded");
    let damage = std::process::Command::new("sqlite3")
        .args(["-cmd", ".timeout 10000"])
        .arg(k.state().join("state.sqlite"))
        .arg("UPDATE tasks SET phase = 'nonsense'")
        .status();
    assert!(damage.unwrap().success());
    let (status, body) = s.call("GET", &format!("/v1/tasks/{id}"), &[], "");
    assert_eq!((status, &body["error"]), (500, &json!("internal error")));
}

#[test]
fn cancel_says_when_the_worker_is_still_there() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let f = k.file("s.json", &happy());
    // Parked, it does not notice that it should stop.
    let workers = [
        k.park(&["submit", &f], "proposed"),
        k.park(&["submit", &f], "proposed"),
    ];
    let ids: Vec<_> = k
        .lines(&["list"], 0)
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let (status, t) = s.call("POST", &format!("/v1/tasks/{}/cancel", ids[0]), &[], "");
            assert_eq!((status, &t["phase"]), (202, &json!("cancelled")));
        });
        let o = k.run(&["cancel", &ids[1]]);
        assert_eq!(o.status.code(), Some(3));
        assert!(String::from_utf8_lossy(&o.stderr).contains("not stopped"));
    });
    workers.into_iter().for_each(kill);
}

#[test]
fn remote_resume_and_cancel_report_what_happened() {
    let k = Koppa::new();
    let s = Server::start(&k, None);
    let url = format!("http://{}", s.address);
    let f = k.file("s.json", &happy());
    let t = k.json(&["submit", &f, "--queue"], 0);
    let id = t["id"].as_str().unwrap();
    k.json(&["pause", id], 0);
    // The server can only start once the lock is free. Until then the task is
    // paused, which must not be mistaken for the result.
    let lock = std::fs::File::create(k.state().join("locks").join(id)).unwrap();
    lock.lock().unwrap();
    let mut resume = k
        .command(&["--server", &url, "resume", id])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    drop(lock);
    assert!(resume.wait().unwrap().success());
    assert_eq!(k.phase(id), "succeeded");

    let worker = k.park(&["submit", &f], "proposed");
    let two = k.lines(&["list"], 0)[1]["id"].as_str().unwrap().to_string();
    let o = k.run(&["--server", &url, "cancel", &two]);
    assert_eq!(o.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&o.stderr).contains("not stopped"));
    kill(worker);
}
