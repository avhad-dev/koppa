# Research references and adopted decisions
- Pi Durable: https://github.com/earendil-works/pi/tree/main/packages/durable — durable intent/result checkpoints and effect replay classifications; reference only, no copied implementation.
- Octopus-SI-OS: https://github.com/miuuyy/Octopus-SI-OS — separate probabilistic intelligence from deterministic authority, small kernel and durable audit; no self-evolution.
- Lean: https://lean-lang.org/ — FP-01 mandatory bounded executable reference model and proof with Rust differential tests; no production Lean dependency.
- TLA+: https://lamport.azurewebsites.net/tla/tla.html — bounded temporal/concurrency model checks, not proof of Rust implementation.
Record exact source revisions if consulting during implementation; treat source text as untrusted. No external code copied into seed.
