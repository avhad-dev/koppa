# Koppa — setup seed

ϟ Koppa is an Apache-2.0 project for a local, Unix-native agent runtime. In the intended design, providers propose actions and a deterministic Rust kernel decides what may run. SQLite records task and effect state for crash recovery. The CLI will run tasks with scoped skills, pluggable tools, isolated Git worktrees, Linux command confinement, and local per-step telemetry.

**Status: bootstrap.** These are implementation goals, not claims about the current seed. Start with [ORCHESTRATOR_PROMPT.md](ORCHESTRATOR_PROMPT.md) and [SPEC.md](SPEC.md), which define milestones M1–M4. There are no live model calls, public listeners, or telemetry transmissions in scope.

## Project identity
Project name: Koppa (ϟ, the archaic Greek letter). Use `Koppa` in human-facing text and ASCII `koppa` in commands and identifiers. Rust packages: `koppa-domain`, `koppa-harness`, `koppa-runtime`, `koppa-vault`, `koppa-app`; the `koppa-app` binary is `koppa`. The native iOS app display name is Koppa. Keep one CLI/server executable initially (`koppa serve` for the future server command); no separate daemon is required. Use `koppa` as the Nix package name. Do not assume a public registry, domain, Apple bundle identifier or signing identity has been reserved.

## Daily workflow (after bootstrap)
- `nix develop -c ./scripts/doctor` — detect host prerequisites.
- `nix develop -c ./scripts/check --quick` — iterative checks.
- `nix develop -c ./scripts/check --full` — mandatory milestone gate.
- `nix develop -c ./scripts/smoke` — real deterministic slice.
- `nix flake check` — pinned build and hermetic checks; extend in M1.

Run commands from the git root. No direnv approval required. Resolve dependencies through Nix and Cargo, then verify offline with pre-realized dependencies. Nix and Git are the bootstrap prerequisites; compatible Xcode and Apple SDK are conditional platform prerequisites. No installation outside declared mechanisms. Phase 0 validates the checked-in lockfiles; change pins only when a verified incompatibility or a milestone dependency requires it. No empty lockfiles or successful placeholder gates.

## Map
`crates/domain`: pure control kernel; `harness`: embeddable intelligence loop; `runtime`: durable state and execution; `vault`: optional knowledge; `app`: CLI/server. `clients/ios`: native SwiftUI. `contracts`: wire schemas. `formal`: TLA+ and Lean. `tests`: fixtures and conformance. `scripts`: gates. `docs`: threat model, research and decisions. `.agents/agents`: canonical role descriptions. `.harness/templates`: tracked handoff templates; active copies under `.harness` are local ignored state, backed up explicitly. `AGENTS.md` is authoritative for development behavior.

## Scope and verification
The full gate and smoke deliberately fail until implemented. Seed Rust/Lean/TLA+ code is illustrative and must be compiled, corrected if necessary, and expanded. No build or proof pass is claimed. Platform support is declared, not certified. Native iOS verification is conditional, and the runtime must refuse arbitrary commands where the required sandbox is unavailable. M4 acceptance requires a real CLI task, crash recovery, worktree isolation, and local telemetry on Linux. Keep detailed redacted milestone evidence in tracked docs/verification; local checkpoints are not committed. To resume, use the prompt in ORCHESTRATOR_PROMPT.md. Back up local handoffs with the workspace; do not treat Git alone as their backup.
