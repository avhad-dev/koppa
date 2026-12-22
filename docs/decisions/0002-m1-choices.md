# ADR 0002: choices made while building M1

- **Effect class name.** The seed schema said `reconcile`; SPEC says `reconcilable`. The schema now follows SPEC. Nothing consumed the old value.
- **Bubblewrap in M1.** Gate 8 needs a real sandbox test from M1, so the sandbox module arrives here instead of in M3.
- **Full kernel in M1.** The complete lifecycle was modelled at once, because the Lean and TLA+ models are only useful against the real transition table.
- **No rejection loop after failed acceptance.** A task whose acceptance check fails ends as failed. Retrying with a new plan is left for later.
- **Advisory database as a flake input.** This pins the RustSec snapshot and keeps gate 8 offline.
- **Host integration outside `nix flake check`.** Sandbox, HTTP and Git tests need namespaces the Nix build sandbox does not grant. `nix flake check` covers build, unit tests, lint, format, formal models and schemas; `scripts/check --full` covers the rest.
- **`failpoints` feature.** Crash tests need to stop a process at an exact point. The hook only parks the process, and it is not compiled into the Nix package.
- **Second nixpkgs pin.** nixpkgs dropped `x86_64-darwin` after 26.05, so the declared target no longer evaluated. That system alone now uses the 26.05 branch, which upstream supports only until the end of 2026. The target is evaluated, never built, and will need to be dropped or re-homed.
- **Crates are `publish = false`.** No registry name has been reserved, and this lets `cargo deny` keep rejecting wildcard versions while allowing path dependencies.
