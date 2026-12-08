---
name: git-pr-workflow
description: "Use when code lands as a pull request: branch, commit, push, watch CI, merge, verify"
version: 1.0.0
license: MIT
requires: [shell, read_file, patch, write_file]
metadata:
  hermes:
    tags: [git, pull-requests, ci, merge]
---

A merge is a claim that the change works. Each rule below is a shape that has already gone wrong in
a real session — the cost of skipping one is a red main branch or an issue that never closed.

## Start from the branch you were told, not from where you are

Fetch and prune before deciding anything about branch state: `git branch -r` lists stale
remote-tracking refs after every delete-on-merge, and once listed 127 branches where the remote had
11. `git fetch --prune` first, then read.

A repo's default branch is not the branch PRs must target. Ask both:
`gh repo view --json defaultBranchRef` and the branch policy. Where `develop` is the integration
branch, a PR opened against `main` is refused by policy, not by review.

## Commit messages come from a file

`git commit -m "fix: the \`foo\` path"` silently loses the quoted words: the shell command-
substitutes backticks before `git` ever sees them, and the commit is accepted with words missing.
Write the message to a file and use `git commit -F msg.txt`. Same for a PR body or an issue body
with backticks: `--body-file`, never inline.

Stage deliberately. `git add -A` sweeps up probe scripts, `target/`, and a `.env` you were told not
to touch. Review `git diff --cached` and grep it for credentials before the commit:

```bash
git diff --cached | grep -nEi 'api[_-]?key|token|secret|password' || echo "no credential-shaped lines"
```

## Local green is not CI green

Run the repository's own gate with the flags CI uses. `cargo test` and `cargo test --locked` are
different claims: the second fails on a stale lockfile that the first happily updates. If the repo
ships a `verify.sh` or a `ci.yml`, read it and run what it runs — not whatever was faster.

Prove the new test fails without the fix: revert the fix, run the test, watch it go red, restore,
run again. A test nobody has seen fail is a claim, not evidence.

## Watch every check, not the first one that says success

A check rollup can hold the same name twice — the `pull_request` run and a re-run — so
`IN_PROGRESS` and `SUCCESS` coexist under one name. A loop that greps for a success merges a PR
whose second run has not finished. Require **every** entry completed and successful, then re-read
`mergeStateStatus` until it is `CLEAN`.

A PR that was mergeable turns `BEHIND` the moment another PR lands in the base. That blocks the
merge without being anyone's fault: update the branch and wait for the re-run before deciding it is
stuck.

## What a merge does and does not do

A squash merge into a non-default branch carries the PR *title* only — the body's `Closes #123`
never reaches the commit, so the issue stays open and the backlog count never moves. Close every
issue yourself and verify the state, do not trust the PR body:

```bash
gh issue close 123 --reason completed --comment "Fixed by #456 (merged as abc1234)."
gh issue view 123 --json state    # must read CLOSED
```

A squash merge also leaves the local branch pointing at commits whose *content* is in the base but
whose ancestry is not. Do not merge the base into it to "catch up": reset the worktree from the
base and re-apply.

## Never force-push a branch you do not own

On your own unmerged branch, `--force-with-lease` and say so in the same breath. On a shared branch,
no. If a bad commit already landed on your branch, `--amend` and force-with-lease is fine; if it
landed on the base, revert it with a commit of its own.

## After the merge

Confirm the object exists rather than trusting the command's exit code: read the commit back
(`git log -1 --stat`), list the files it touched, and check the release or deploy that depends on
it. "Pushed" and "merged" are facts about a command; "shipped" is a fact about the artifact.
