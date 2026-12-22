#!/usr/bin/env python3
"""Deterministic external provider: follows the `koppa-steps` of a skill.

The subprocess twin of the built-in `skill` provider, which also reports usage."""
import json
import re
import sys

context = json.load(sys.stdin)
texts = [skill["text"] for skill in context["skills"]]
steps = json.loads(re.search(r"\n```koppa-steps\n(.*?)\n```", texts[0], re.S).group(1))
reply = steps[len(context["history"])]
print(json.dumps({**reply, "usage": {"input_tokens": 100, "output_tokens": 10, "cost_microusd": 7}}))
