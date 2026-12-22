#!/usr/bin/env python3
"""Deterministic external provider: write a file, read it back, derive another.

One JSON context on stdin, one JSON proposal on stdout. Keeps no state."""
import json
import sys

context = json.load(sys.stdin)
history = context["history"]


def call(tool, **arguments):
    return {"version": 1, "call": {"tool": tool, **arguments}}


if len(history) == 0:
    reply = call("write_file", path="draft.txt", content="hello koppa\n")
elif len(history) == 1:
    reply = call("read_file", path="draft.txt")
elif len(history) == 2:
    reply = call("write_file", path="artifact.txt", content=history[1]["observation"]["content"])
else:
    reply = {"version": 1, "finish": "copied"}
print(json.dumps(reply))
