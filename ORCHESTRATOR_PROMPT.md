# Koppa — agent kickoff and recovery

## Paste into T3 Code or another coding agent

> Open the existing `~/koppa` project. Read `AGENTS.md` and `SPEC.md` before changing files. This is an initialized bootstrap repository, not a ZIP import and not a completed runtime. Validate the baseline, then implement M1–M4 in order. Keep a checkpoint, use a separate evaluator when the active harness supports it, and commit each verified milestone separately. Work only in this checkout. Do not push or deploy. Do not use live providers or transmit telemetry.

## Phase 0 — validate the existing checkout

1. Confirm that the current repository is the workspace selected by the operator. Inspect `git status --short --untracked-files=all`, recent commits, and configured remotes. Do not reinitialize Git, add a remote, import another checkout, overwrite unexplained changes, or recreate the bootstrap commit.
2. Read the canonical instructions and role definitions. Confirm Git, Nix flakes, the current platform, and the available agent roles. Seed missing ignored handoff files from `.harness/templates/` and establish the single-writer lock. Treat this setup as unverified.
3. Inspect the checked-in `flake.lock` and `Cargo.lock`; use them as pins. Run `nix develop -c ./scripts/doctor` and record prerequisites and actual output. Do not regenerate locks as routine setup. If compatibility or a scoped dependency requires a lock change, justify it and review the diff.
4. Start the earliest incomplete milestone with a written contract. Use isolated fixtures and capture evidence for the exact tested tree. Keep progress updates to three short lines. The agents build the software; this prompt and the public README do not assert that the features are already implemented.

## Completion

The expected end state is the integrated CLI task in SPEC.md M4: a fixture provider and a selected skill, a kernel-authorized tool call, durable state, crash recovery, an isolated Git worktree, a sandboxed Linux command, and local telemetry visible in `inspect`. Passing unit tests for disconnected helpers is not enough. Report commit IDs, actual gate results, platform limits and any blockers. Do not push; publishing is a separate operator decision.

## Resume after interruption

Read `AGENTS.md`, `SPEC.md`, and the active progress, sprint, and evaluator files under `.harness/`. Compare them against Git status, recent commits and the staged candidate. Reconcile interrupted commits and lock ownership before writing. Re-run evidence that no longer matches the candidate and continue from the earliest incomplete step. Never reset unexplained changes or replay an uncertain effect.
