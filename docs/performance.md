# Performance baseline

Gate 13 runs 100 complete fixture tasks one after another. Each task takes six SQLite transactions with `synchronous=FULL` and one fsynced file replacement, so disk sync time dominates.

The limit is 15 seconds, several times the M1 baseline of 1.8 seconds. Sync latency varies several-fold between disks, so a tighter limit would fail on slower machines. It catches gross regressions such as quadratic work, not small ones. Measured values are recorded per milestone in `docs/verification/`.
