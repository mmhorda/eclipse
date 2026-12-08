---
name: prove-it
description: "Use before reporting that something works: how to make the claim true, and what does not count"
version: 1.0.0
license: MIT
requires: [shell, read_file]
metadata:
  hermes:
    tags: [verification, evidence, claims]
---

A claim that a change works is a claim about evidence. Each rule below is a shape that has been
wrong before, in this project, in a real session.

## Prove it with the tool the rule applies to

A confinement is not tested by the tool that was never confined: `touch` through `shell` says
nothing about whether `write_file` is confined. A setting that "takes effect next run" is not tested
from inside the session that changed it. Ask first: **which component is supposed to behave
differently — and did I actually exercise that one?**

- A setting → read it back with the command that reads it (`eclipse config explain <key>`), then
  exercise the thing it governs.
- A guard → attempt the refused thing, and quote the refusal.
- A file → read it back from disk, not from the tool's own success message.

## A negative observation needs a sanity check

"No process is running", "the port is closed", "nothing was found" say nothing until you know you
could have seen it. Before reporting an absence, prove the instrument: can this `ps` see more than
the sandbox? Does the same command find something it should find?

## Keep the three sentences apart

- "I ran it" — a fact about you.
- "It returned 0" — a fact about the command.
- "It is correct" — a claim that needs the evidence above.

Report the first. Claim the third only when you have the second **and** have compared it with what
should have happened.

## A tool is not broken because it disagreed with you

When output looks wrong, the cheap explanations come first: wrong scope, a stale value, a probe that
cannot see. State what you observed, what you expected, and what would tell the two apart — then do
that.

Never conclude a surface is a "false positive" and write that into memory. A wrong durable rule is
re-read every session, long after the run that made the mistake is gone, and it will stop the next
session from using a tool that works.

## Leave nothing behind

Probe files, temporary scripts and background processes are findings too. Remove them in the same
turn, and say what you created and what you removed.
