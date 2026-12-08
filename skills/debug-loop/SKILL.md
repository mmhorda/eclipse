---
name: debug-loop
description: "Use when something is broken and the cause is unknown: reproduce, isolate, fix, prove"
version: 1.0.0
license: MIT
requires: [shell, read_file, search_files, patch]
metadata:
  hermes:
    tags: [debugging, diagnosis, tests, evidence]
---

The expensive mistake is not a wrong guess — it is a guess that was never tested and then reported
as a cause. Every rule here exists because that happened.

## Reproduce first, as a command

Before a theory, get a command that fails, and quote it with its exit code. A bug you cannot
reproduce is a question to ask, not a task to fix. If the failure only appears sometimes, say what
you know: how often, under what load, with which input — and then narrow the window deliberately
rather than adding a sleep and calling it a race.

## Read the error, not the summary

The failing line is in the output. Read the whole message before the first search: the tool usually
names the field, the path, or the type that is wrong. A truncated summary ("connection failed")
sent people looking at networks for a missing file.

Then check the instrument before you trust an absence. "No process is running", "the port is closed"
and "nothing matched" mean nothing until you know the command could have seen it. Run it with a
known-present input once.

## The caller decides whether a bug is real

Reading a function in isolation can make a leak, a race or a bad state look real when no caller ever
reaches it. Trace it before filing it:

```bash
search_files pattern="name_of_the_function" output_mode="content"
```

If the only thing that reaches the bad state is a hand-written call twice in a test, the premise is
synthetic — say so and drop it. This has been filed as a bug and disproven under review more than
once.

## Change one thing and name it

One hypothesis per iteration, and say out loud which observation would disprove it. A batch of three
"probably fine" edits that makes the symptom vanish leaves you with no cause and a diff you cannot
review.

When the fix is in, check what else asserted the old behaviour. A test that fails after a correct
fix is a real find about the old contract, not noise to delete.

## A test you have never seen fail is a claim

Write the test, then revert the fix, run it, and watch it go red. Restore and run it green. Two
"passing" tests in one session were passing with the bug fully present: one whose fixture happened
to contain the key first, one whose helper wrapped its arguments so the code under test never ran.

## A hang is not a failure

A deadlocking test never prints `FAILED` — it sits at `running 1 test` and eats the whole CI
budget. Bound it:

```bash
timeout 900 ./verify.sh < /dev/null
```

When a suite that normally takes 5 minutes passes 10, inspect the process tree and open file
descriptors (`ps -eo pid,etime,args`, `ls -l /proc/<pid>/fd`) before waiting longer. In a test, wrap
the risky operation in an explicit timeout so the fixed tree cannot hang either.

## Leave nothing behind

Probe files, temporary scripts, background processes and modified configs are findings too. Remove
them in the same turn, and say what you created and what you removed. A leftover probe in a workspace
is the next session's mystery.
