# Koppa

ϟ Koppa is an Apache-2.0 project for a local, Unix-native agent runtime. Providers propose actions and a deterministic Rust kernel decides what may run. SQLite records task and effect state for crash recovery. The CLI runs tasks with selected skills, typed tools, isolated Git worktrees, confined Linux commands and local per-step telemetry.

**Status: M4.** All of this works on Linux with deterministic providers, in-process or as sandboxed programs. No model is connected yet. [SPEC.md](SPEC.md) defines milestones M1–M4, and `docs/verification/` records what was tested for each. There are no live model calls, public listeners, or telemetry transmissions in scope.

## Project identity
Project name: Koppa (ϟ, the archaic Greek letter). Use `Koppa` in human-facing text and ASCII `koppa` in commands and identifiers. Rust packages: `koppa-domain`, `koppa-harness`, `koppa-runtime`, `koppa-vault`, `koppa-app`; the `koppa-app` binary is `koppa`. The native iOS app display name is Koppa. Keep one CLI/server executable initially (`koppa serve` for the future server command); no separate daemon is required. Use `koppa` as the Nix package name. Do not assume a public registry, domain, Apple bundle identifier or signing identity has been reserved.

## Daily workflow
- `nix develop -c cargo fetch --locked` — once, and after dependency changes; everything after this works offline.
- `nix develop -c ./scripts/doctor` — detect host prerequisites.
- `nix develop -c ./scripts/check --quick` — iterative checks.
- `nix develop -c ./scripts/check --full` — mandatory milestone gate.
- `nix develop -c ./scripts/smoke` — end-to-end smoke of the real binary.
- `nix flake check` — pinned build and hermetic checks.

Run commands from the git root. No direnv approval required. Resolve dependencies through Nix and Cargo, then verify offline with pre-realized dependencies. Nix and Git are the bootstrap prerequisites; compatible Xcode and Apple SDK are conditional platform prerequisites. No installation outside declared mechanisms. Phase 0 validates the checked-in lockfiles; change pins only when a verified incompatibility or a milestone dependency requires it. No empty lockfiles or successful placeholder gates.

## Try it
From the Nix shell, with `cargo build` done:

```sh
export KOPPA_STATE=$(mktemp -d)
target/debug/koppa submit tests/fixtures/valid/submission.json --key demo
target/debug/koppa list
target/debug/koppa inspect <id>
target/debug/koppa serve            # http://127.0.0.1:7433, token in $KOPPA_STATE/token
```

A submission names an objective, a provider and acceptance criteria that Koppa checks itself against the bytes in the workspace: `file:<path>:sha256:<hex>` or `file:<path>:equals:<text>`. If a task is interrupted, `koppa resume <id>` continues it. If Koppa cannot tell whether an effect happened, the task blocks until you run `koppa resolve <id> applied` or `not-applied`.

**Git tasks (Linux).** With `"repo": "/path/to/checkout"` in the submission, the task works in its own worktree of the current commit, and your checkout stays as it is. Skills are Markdown files the provider gets to read:

```sh
target/debug/koppa skill add tests/skills/release-note.md
target/debug/koppa submit task.json     # like tests/fixtures/valid/submission-skill.json
target/debug/koppa inspect <id>         # effects, plus time, tokens and cost per step
target/debug/koppa diff <id> | git apply
target/debug/koppa cleanup <id> --discard
```

Koppa never merges and never deletes a workspace by itself.

**Sandbox.** Commands, external providers and Git tasks need bubblewrap and Linux 6.7 or newer. Without them Koppa refuses to run commands instead of running them unconfined.

Other commands: `schedule` for cron or systemd timers, `backup` and `restore`, `vault` for linked notes, and `cancel`, `pause` and `events`. `koppa --help` lists them all.

**HTTPS.** Run `koppa serve`, then `caddy run --config deploy/Caddyfile`. Clients must trust Caddy's own authority explicitly: `koppa --server https://localhost:8443 --ca <data dir>/caddy/pki/authorities/local/root.crt list`. Nothing is installed into the system trust store.

## Map
`crates/domain`: pure control kernel; `harness`: embeddable intelligence loop; `runtime`: durable state and execution; `vault`: optional knowledge; `app`: CLI/server. `clients/ios`: native SwiftUI. `contracts`: wire schemas. `formal`: TLA+ and Lean. `tests`: fixtures and conformance. `scripts`: gates. `docs`: threat model, research and decisions. `.agents/agents`: canonical role descriptions. `.harness/templates`: tracked handoff templates; active copies under `.harness` are local ignored state, backed up explicitly. `AGENTS.md` is authoritative for development behavior.

## Scope and verification
Passing gates are evidence for the tested tree and host named in `docs/verification/`, nothing more. The formal models are checked, but they are not proofs about the Rust code. Platform support is declared, not certified. Native iOS verification is conditional, and the runtime must refuse arbitrary commands where the required sandbox is unavailable. Keep detailed redacted milestone evidence in tracked docs/verification; local checkpoints are not committed. To resume, use the prompt in ORCHESTRATOR_PROMPT.md. Back up local handoffs with the workspace; do not treat Git alone as their backup.
