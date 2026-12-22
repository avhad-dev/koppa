//! CLI commands against a running server, over the public HTTP API.
use crate::Result;
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Certificate, StatusCode, Url};
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Remote {
    client: Client,
    base: Url,
    token: String,
}

impl Remote {
    /// `ca` is trusted for this connection only; without it, nothing is.
    pub fn new(server: &str, ca: Option<&Path>, token_file: &Path) -> Result<Remote> {
        let base = Url::parse(server)?;
        let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if base.scheme() != "https" && !(base.scheme() == "http" && local) {
            return Err("the token is only sent over https, or over http to this machine".into());
        }
        let roots = match ca {
            Some(path) => Certificate::from_pem_bundle(&std::fs::read(path)?)?,
            None => Vec::new(),
        };
        let client = Client::builder()
            .tls_certs_only(roots)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()?;
        let token = std::fs::read_to_string(token_file)
            .map_err(|e| format!("{}: {e}", token_file.display()))?;
        Ok(Remote {
            client,
            base,
            token: token.trim().into(),
        })
    }

    fn url(&self, path: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| "invalid server address")?
            .pop_if_empty()
            .extend(["v1", "tasks"])
            .extend(path);
        Ok(url)
    }

    fn send(&self, request: RequestBuilder) -> Result<Response> {
        let response = request.bearer_auth(&self.token).send().map_err(|e| {
            // reqwest hides the interesting part, such as a TLS failure.
            let cause = std::iter::successors(std::error::Error::source(&e), |c| c.source()).last();
            cause.map_or(e.to_string(), |c| format!("{e}: {c}"))
        })?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        let body: Value = response.json().unwrap_or_default();
        Err(format!(
            "server: {status}: {}",
            body["error"].as_str().unwrap_or("no details")
        )
        .into())
    }

    pub fn submit(&self, key: &str, submission: &Value) -> Result<Value> {
        let request = self.client.post(self.url(&[])?);
        Ok(self
            .send(request.header("Idempotency-Key", key).json(submission))?
            .json()?)
    }

    pub fn list(&self) -> Result<Vec<Value>> {
        let mut all: Vec<Value> = Vec::new();
        loop {
            let from = [("offset", all.len())];
            let page = self.client.get(self.url(&[])?).query(&from);
            let page: Vec<Value> = self.send(page)?.json()?;
            if page.is_empty() {
                return Ok(all);
            }
            all.extend(page);
        }
    }

    pub fn task(&self, id: &str) -> Result<Value> {
        Ok(self.send(self.client.get(self.url(&[id])?))?.json()?)
    }

    /// The task, and whether the server had finished the action by then.
    pub fn act(&self, id: &str, action: &str) -> Result<(Value, bool)> {
        let response = self.send(self.client.post(self.url(&[id, action])?))?;
        let done = response.status() == StatusCode::OK;
        Ok((response.json()?, done))
    }

    /// Follow events after `cursor` until the task ends, reconnecting from the
    /// last one seen when the connection breaks or times out. `accepted` runs
    /// once, when the server has not refused the request.
    pub fn events(
        &self,
        id: &str,
        mut cursor: i64,
        accepted: impl FnOnce(),
        mut each: impl FnMut(&str),
    ) -> Result<()> {
        use std::io::{BufRead, BufReader};
        let mut accepted = Some(accepted);
        loop {
            let request = self.client.get(self.url(&[id, "events"])?);
            let response = self.send(request.header("Last-Event-ID", cursor.to_string()))?;
            if let Some(accepted) = accepted.take() {
                accepted();
            }
            for line in BufReader::new(response).lines() {
                let Ok(line) = line else { break };
                if let Some(data) = line.strip_prefix("data: ") {
                    cursor = serde_json::from_str::<Value>(data)?["seq"]
                        .as_i64()
                        .ok_or("event without seq")?;
                    each(data);
                }
            }
            if ended(&self.task(id)?) {
                return Ok(());
            }
        }
    }

    /// Wait until the task ends or needs its owner. `resumed` is the attempt
    /// that was just resumed: until a new one starts, it is still stopped.
    pub fn settled(&self, id: &str, resumed: Option<u64>) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let task = self.task(id)?;
            let started = resumed.is_none_or(|a| task["attempt"].as_u64() > Some(a));
            let stopped = matches!(task["phase"].as_str(), Some("blocked" | "paused"));
            if ended(&task) || stopped && (started || Instant::now() > deadline) {
                return Ok(task);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn ended(task: &Value) -> bool {
    matches!(
        task["phase"].as_str(),
        Some("succeeded" | "failed" | "cancelled")
    )
}
