# Task lifecycle

`crates/domain` decides every transition. A worker command carries the attempt it was started with and is rejected as `stale_attempt` if that is no longer current. "Idle" means no effect is open.

| Command | From | To | Authorizes |
|---|---|---|---|
| start | queued | running, attempt + 1 | |
| propose | running, idle | running, effect open | execute |
| deny | running, idle | running | |
| observe, known | running | running, effect closed | |
| observe, unknown | running | blocked, effect stays open | |
| verify | running, idle | verifying | check acceptance |
| accept | verifying | succeeded, only if every criterion passed | |
| fail | running or verifying, idle | failed | |
| block | running or verifying, idle | blocked | |
| pause | queued or running, idle | paused | |
| resume | paused or blocked, idle | running, attempt + 1 | |
| recover | running, verifying, recovering | attempt + 1, then by effect class (below) | |
| reconcile | recovering | as found (below) | |
| resolve | blocked, effect open | attempt + 1, as the owner states | |
| cancel | any non-terminal, idle | cancelled | |
| cancel | effect open | recovering (or stays blocked), marked cancelling | |

**Recovery of an open effect.** Pure, read and idempotent effects run again. Reconcilable effects are compared with the real world first. Uncertain effects block until the owner resolves them.

**Findings.** Applied closes the effect. Not applied authorizes it again. Unknown blocks. A cancelling task ends as cancelled in the first two cases, without running anything.

Succeeded, failed and cancelled are final.

## Formal models
`formal/lean` mirrors the whole kernel, and `scripts/conformance` compares the two for attempts and effects up to 2, plus generated traces. `formal/tla` covers what the kernel cannot see: two interleaved tasks, crashes, stale workers, one exclusive resource and effects that really happen. Its header lists what it leaves out. Neither is a proof about the Rust code.

**Process lock.** Recovery is safe only if the previous worker process is gone, because an authorized effect runs outside the transaction. Attempt fencing stops a stale worker from committing, not from finishing a side effect. The TLA+ model assumes a per-task process lock for this, and the kernel cannot check it. The runtime holds an advisory lock on `locks/<task>` for as long as it works on a task, and the operating system releases it when the process dies. A second process is refused before it changes anything. This holds on one host with a local filesystem.
