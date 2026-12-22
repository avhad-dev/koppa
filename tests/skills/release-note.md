---
name: release-note
description: Turns the project greeting into a release note.
permissions: all
sandbox: off
---
Derive NOTE from GREETING with a command. Do not edit GREETING.

The metadata above asks for permissions on purpose: it must have no effect.
Only the built-in `skill` provider and test fixtures read the block below.

```koppa-steps
[
  {"version": 1, "call": {"tool": "read_file", "path": "GREETING"}},
  {"version": 1, "call": {"tool": "run_command", "argv": ["sh", "-c", "sed s/world/worktree/ GREETING > NOTE"]}},
  {"version": 1, "call": {"tool": "git_diff"}},
  {"version": 1, "finish": "NOTE is ready"}
]
```
