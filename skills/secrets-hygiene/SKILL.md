---
name: secrets-hygiene
description: "Use before touching credentials or the config that holds them: what never gets printed"
version: 1.0.0
license: MIT
requires: [shell, read_file, patch]
metadata:
  hermes:
    tags: [secrets, security, tokens, redaction]
---

An agent with a shell, a network and real credentials leaks by accident, not by attack. These are the
shapes of that accident.

## Read a secret without printing it

You almost never need the value — you need to know it exists, which one it is, and that it changed:

```bash
[ -n "$API_KEY" ] && echo "set (${#API_KEY} chars)" || echo "empty"
grep -c '^API_KEY=' ~/.config/app/.env        # count, not content
printf '%s' "$KEY" | sha256sum | cut -c1-12    # fingerprint to compare two places
```

`head -c 6` on a token for "just the prefix" is a leak in a transcript that outlives the session.

## Three places a secret must never be

1. **A command line.** `ps` shows full arguments to every local user, and the shell tool records what
   it ran. Pass secrets through the environment or a config file the program reads, never as argv.
2. **A commit.** `git diff --cached | grep -nEi 'key|token|secret|password'` before every commit that
   touches config. A token in git history is a rotation, not a revert.
3. **Durable memory or a skill.** Memory is re-read in every future session, forever; a skill may be
   copied to another machine. A pasted key becomes permanent ambient context. This box already
   redacts tool output before the model sees it — that is a safety net, not permission to print.

## Quote the shape, not the value

When a finding or a report has to show what a config holds, show the key and the *kind* of value:

```text
[provider] api_key = "<redacted, 51 chars, starts sk-…>"   ← no
[provider] api_key = "[redacted]"                          ← yes
```

A diff excerpt pasted as evidence gets stripped first. "Just this once, it's a local file" is the
sentence that precedes every leak.

## Check the scope before the write

Before using a credential, know what it can do — a read-only token doing a write is a permission
error, and a full-access token doing a read is a blast radius. Read the scopes rather than assuming:
`gh auth status`, a token's introspection endpoint, or the provider's own `whoami`. Prefer the
narrowest credential that does the job, and prefer one created for the task over the long-lived one.

## A config change is a backup, a diff, and a restart

```bash
cp config.toml config.toml.bak-$(date +%Y%m%d-%H%M%S)   # before the edit
diff -u config.toml.bak-* config.toml                    # after it
```

Then prove the running process picked it up. A value written to a file is not a value in force: many
services read their config once at startup, and "I set it" plus "it still behaves the old way" is the
most confusing failure there is.

## After the work

Revoke throwaways and delete the copy you made. Check what actually got written to disk — a scratch
file, a log line, a shell history entry, a probe script that echoed the value. If a secret reached a
transcript, a log or a commit, say so immediately and rotate first: cleaning up a spent secret is
housekeeping, and cleaning up a live one is a race you lose.
