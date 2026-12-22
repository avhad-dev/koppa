# Threat model

**Assets:** owner token, host files, durable state, workspaces, vault, audit events.

**Trust:** the owner and the runtime are trusted. Model output, external providers, repository content, tool output, skills, submissions' text and vault notes are not. There is one owner and one host.

| Threat | Control | Tested by |
|---|---|---|
| Provider claims authority | Strict parsing; effect class and permission come from the runtime; execution needs a kernel grant | gate 8, harness and `security_` tests |
| Path or symlink escape | Component-wise `O_NOFOLLOW` walk; Git metadata refused | gate 8, `path_traversal` |
| Command reads or changes the host | Bubblewrap: read-only toolchain, writable workspace and scratch only, no network, clean environment, no inherited descriptors, no new user namespaces; a system call filter denies the kernel's keyrings, log and performance counters, `io_uring`, socket families other than Unix, IP and netlink, and core dumps | gate 8, `sandbox_` |
| Mount or namespace mistake in bubblewrap's setup | Landlock repeats the file rules and denies TCP inside the sandbox; if it is not fully enforced nothing runs | `landlock_` |
| Skill claims permissions | Skill text is context only; its metadata has no effect | `skills_are_fixed` |
| Repository or task makes Git run code on the host | Host Git only runs `rev-parse`, without fetching; all else, including worktree creation, checkout and diff, runs in the sandbox; the `.git` pointer is read-only | worktree tests |
| Task touches the primary checkout or another task | Own worktree; no other workspace is mounted; the Git directory is never mounted for commands | `security_independent_tasks` |
| Work deleted by accident | Cleanup is explicit, needs an ended task and refuses unless files and Git's records of the worktree are verifiably unchanged | `cleanup_` |
| Runaway command | Wall time, output, scratch size, file size, processes, memory per process; dies with koppa | `sandbox_bounds`, `limits_`, `crash_of_koppa` |
| Sandbox missing or broken | Probe before journaling; the task blocks | `sandbox_missing_backend`, `security_command_without` |
| Repeated side effect after a crash | Intent before effect; uncertain effects block | gates 3, 6 and 7 |
| Stranger on the local network or machine | Loopback only; bearer token in a 0600 file; HTTPS client trusts one given authority | `auth_`, `https_` |
| Leaks through logs, events and telemetry | They carry only ids, kinds, numbers and fixed categories; nothing is transmitted | gate 12, worktree tests |

## Known limits
- Limits do not cover the total size of a workspace, the combined memory of a command's processes, or CPU share. Memory limits are per process.
- Through its own `/proc`, a command or provider can see host path names, such as that of its workspace. It cannot open them.
- A command can read the whole read-only toolchain (`/nix/store`, `/usr` and similar), including any secret or listening Unix socket someone put there.
- State, including prompts, file contents and command output, is stored unencrypted in a directory only the owner can open.
- Other processes of the same user can read the token and state. Koppa does not defend against its own user.
- Landlock at ABI 4 covers files and TCP. Other sockets, signals and abstract Unix sockets are left to the namespaces and the system call filter.
- Only the mount protects a worktree's `.git` pointer; Landlock cannot exclude one file from a writable directory.
- `git_diff` and `koppa diff` can read the repository's Git directory, configuration included. Filters configured there run in the sandbox.
- A command can create a nested repository in its workspace. Running Git inside that by hand follows whatever it configures.
- When a command crashes, the kernel may log its process name and address. Commands running at the same time can signal each other through file locks on the shared toolchain, or through load.
- The system call filter denies only calls that reach host state outside every namespace. It does not shrink the kernel's attack surface. 32-bit programs cannot run in the sandbox.
- Kernel or bubblewrap vulnerabilities defeat the sandbox.
- Restoring an old backup also restores old keys, so work done after the backup can run again.
- macOS runs no commands, no external providers and no Git tasks. No other platform has been tested.

This is not a claim of production security.
