//! Effect shell around the pure kernel: durable state, confined files, sandbox.
#![forbid(unsafe_code)]

/// Like `eprintln!`, but a closed pipe is not a reason to panic half-way.
#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "koppa: {}", format_args!($($arg)*));
    }};
}

pub mod auth;
pub mod backup;
pub mod confine;
pub mod engine;
pub mod executor;
pub mod fsops;
pub mod git;
pub mod process;
pub mod sandbox;
mod seccomp;
pub mod store;
pub mod submission;

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// Test hook: park forever at `name` so a test can kill the process there.
#[cfg(feature = "failpoints")]
pub fn checkpoint(name: &str) {
    if std::env::var("KOPPA_PARK_AT").is_ok_and(|v| v == name) {
        if let Ok(marker) = std::env::var("KOPPA_PARK_FILE") {
            let _ = std::fs::write(marker, name);
        }
        loop {
            std::thread::park();
        }
    }
}
#[cfg(not(feature = "failpoints"))]
pub fn checkpoint(_name: &str) {}
