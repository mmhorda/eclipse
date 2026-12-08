---
name: code-review
description: "Use when reviewing a diff, a PR, or your own change before calling it done"
version: 1.0.0
license: MIT
requires: [shell, read_file, search_files]
metadata:
  hermes:
    tags: [review, diff, quality, severity]
---

Review is not reading the diff and listing opinions. It is asking, for each change, whether the code
that runs matches the contract the author believes they wrote.

## Read the diff, then the file

Start with the shape: which files, how many insertions, what the commit message claims. Then read
each hunk **in its file**, because a diff hides the context that decides whether a line is safe —
whether an error is already handled above, whether a lock is held, whether the branch is reachable.

```bash
git diff --stat origin/develop...HEAD
git diff origin/develop...HEAD -- path/to/file
```

Then read the callers of anything whose signature or behaviour changed. A renamed parameter is a
review of every call site, not of the function.

## What to look for, in this order

1. **Correctness** — off-by-one, wrong default, a value that is computed but never used, an error
   that is logged and swallowed, a `?` that turns a recoverable failure into a dead session.
2. **Edges** — empty input, one element, a very large value, non-UTF-8, a path that is a symlink, a
   concurrent writer, a process that fails to spawn, a timeout that fires.
3. **Resources** — a child not waited on, a file not closed, a lock held across an await, an
   unbounded buffer or a `Vec` that grows with input.
4. **The test's teeth** — does this test fail if the fix is removed? A test that asserts a constant,
   or that only reaches the buggy state through a helper, is decoration.
5. **Hygiene** — dead code, a comment that now lies, a doc line contradicting the new behaviour.

## Prove what is cheap to prove

Run the suite. Run the specific test. Call the endpoint. Grep the string the code is supposed to
emit. A review that says "this looks like it would" is a guess in a confident voice, and guesses get
reviewed by the next reviewer.

## Report by severity, and only what you would defend

- **Critical** — wrong output, data loss, a security hole, a crash on a real path.
- **Warning** — a real edge that will bite, a missing test on the new branch, a resource that
  leaks only under load.
- **Suggestion** — naming, structure, an alternative worth considering. Mark it as optional.

Two rules for the list. Say where: `path:line` with the current line number. And keep it short — a
review of twenty findings is a review nobody acts on; lead with the one that would change the merge
decision.

## Hardening is not a finding

A "you should also guard against X" on a path no caller reaches adds review burden and buys nothing.
Before writing it, prove the path exists. If it only exists twice in a test, it is not a bug —
say so, and drop it.

## Reviewing your own change

Assume the author was over-confident, because it was you. Re-read the diff as if a colleague wrote
it on a Friday: what did they believe was obvious? That is where the bug is. Then check the claim
in the commit message against the code — if they disagree, the message is the lie that ships.
