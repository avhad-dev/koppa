//! External provider: one sandboxed process per proposal.
//!
//! The program gets the context as JSON on stdin and prints one proposal. It
//! sees neither the workspace nor the network, so it can only propose.
use crate::sandbox::{Mounts, Sandbox};
use koppa_harness::{parse_reply, Context, Limits, Provider, ProviderError, Reply};
use std::path::PathBuf;

pub struct ProcessProvider {
    pub sandbox: Sandbox,
    pub argv: Vec<String>,
    pub limits: Limits,
}

impl Provider for ProcessProvider {
    fn propose(
        &mut self,
        context: &Context,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Reply, ProviderError> {
        let unavailable = |e: String| ProviderError::Unavailable(e);
        let mut argv = self.argv.clone();
        let mut program = Vec::new();
        // An absolute program path is made visible, read-only, at a fixed place.
        if let Some(first) = argv.first_mut().filter(|a| a.starts_with('/')) {
            program.push((PathBuf::from(&*first), Some("/provider")));
            *first = "/provider".into();
        }
        let mounts = Mounts {
            read_only: &program,
            ..Mounts::default()
        };
        let stdin = context.wire().to_string().into_bytes();
        let out = self
            .sandbox
            .run_with(&argv, mounts, stdin, &self.limits, cancelled)
            .map_err(|e| unavailable(e.to_string()))?;
        if out.code != Some(0) || out.truncated {
            return Err(unavailable(format!(
                "provider process ended with {:?}",
                out.code
            )));
        }
        let reply = serde_json::from_slice(&out.stdout)
            .map_err(|_| ProviderError::Malformed("not one JSON value".into()))?;
        parse_reply(&reply)
    }
}
