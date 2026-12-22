# ADR 0003: choices made while building M2

- **One process per proposal.** An external provider is a program that reads the context and prints one proposal. It keeps no state, so recovery needs no session handling, and any language works. Long-lived protocols such as ACP can be added behind the same `Provider` trait.
- **External providers are sandboxed.** They are arbitrary programs, so they get bubblewrap with no workspace and no network. On platforms without a verified sandbox they are refused.
- **`Host` is the authority boundary.** The harness loop holds no state and no policy. Tool calls are parsed strictly, effect classes come from the parsed type, and an executor needs a `Grant`, which only a kernel decision can produce.
- **Denied calls are history.** A refused proposal is journaled, so the provider sees the refusal, recovery replays the same history, and denials count towards the step limit.
- **Acceptance criteria are checkable strings.** Koppa refuses a submission whose criteria it cannot verify itself.
- **HTTP needs an idempotency key.** Without one, a lost response could not be retried safely. The CLI generates a random key if none is given.
- **Stopping a task stops its provider.** Providers poll for cancellation. `cancel` returns once the worker has let go of the task, so nothing is left running. If that takes more than 10 seconds it says so: exit code 3, or HTTP status 202.
- **Lists come in pages.** `GET /v1/tasks?offset=N` returns a bounded page and an empty one at the end. At most 64 event streams can be open.
- **The vault index refreshes itself.** Notes can be edited with any tool, so the index compares file stamps before each search instead of trusting past writes. Files that are not valid notes are skipped and reported.
- **Koppa edits notes, it does not rewrite them.** `vault link` adds to a plain, `[bracketed]` or one-per-line list of note ids and leaves every other byte alone. It refuses any other form of `links`, comments included. Other metadata belongs to the owner.
- **One reserved name.** File writes go through `.koppa-tmp` beside the target, so tasks cannot use that name.
- **No request to the vault from tasks yet.** The vault is separate and optional; retrieval into a task's context is future work.

## Known limits
- An external provider can see host path names, though not their contents, through its own `/proc`.
- Memory and process counts of a provider are not limited yet. That arrives with commands in M3.
