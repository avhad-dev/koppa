# Performance baseline

Gate 13 submits 3 tasks of 49 file writes each through the real CLI, three times over, and keeps the best round. Each effect takes four SQLite transactions with `synchronous=FULL`, two of them for telemetry, and one fsynced file replacement, so disk sync time dominates.

The limit is 20 seconds per round, against about 2.5 seconds measured at M2. Sync latency varies several-fold between disks and under load, so a tighter limit would fail on slower or busier machines. The gate catches gross regressions, such as quadratic work, not small ones.

Measured values are recorded per milestone in `docs/verification/`.
