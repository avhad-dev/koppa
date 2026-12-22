# Dependency inventory

Every external crate the workspace names directly, and why. Gate 1 fails if this table and the manifests disagree.

| Crate | Used by | Why |
|---|---|---|
| `close_fds` | runtime | Marks inherited descriptors close-on-exec before a sandboxed command starts. The standard library cannot do this safely. |
| `proptest` | domain (tests) | Generated command traces for gate 5. |
| `rusqlite` | runtime | Authoritative state. Links the SQLite from the Nix shell. |
| `rustix` | runtime | Safe `openat` with `O_NOFOLLOW`, needed for symlink-proof workspace access. |
| `serde_json` | runtime | Submissions, observations and wire records. |
| `sha2` | runtime | Payload identity, content reconciliation and token comparison. |
| `tempfile` | runtime (tests) | Disposable directories. |
