# Dependency inventory

Every external crate the workspace names directly, and why. Gate 1 fails if this table and the manifests disagree.

| Crate | Used by | Why |
|---|---|---|
| `axum` | app | HTTP routing and server-sent events on hyper. Only the features in use are enabled. |
| `clap` | app | Command-line parsing and help. |
| `close_fds` | runtime | Marks inherited descriptors close-on-exec before a sandboxed command starts. The standard library cannot do this safely. |
| `futures-util` | app | Turns the event cursor into the stream type axum needs. Already a dependency of axum. |
| `landlock` | runtime (Linux) | The second sandbox layer. Safe Rust over the Landlock system calls, without a C library. |
| `proptest` | domain (tests) | Generated command traces for gate 5. |
| `reqwest` | app | HTTPS client for `koppa --server`, trusting only a given certificate authority. Uses rustls. |
| `rusqlite` | runtime, vault | Authoritative state and the derived vault index. Links the SQLite from the Nix shell. |
| `rustix` | runtime, app | Safe `openat` with `O_NOFOLLOW` for symlink-proof workspace access, resource limits for commands, and `poll` to notice that nobody reads the output any more. |
| `serde` | runtime | Strict parsing of submissions. |
| `serde_json` | harness, runtime, app | Proposals, observations and wire records. |
| `sha2` | runtime | Payload identity, content reconciliation and token comparison. |
| `tempfile` | runtime, vault, app (tests) | Disposable directories. |
| `tokio` | app | Runtime for axum, and a bound on concurrent tasks. |
