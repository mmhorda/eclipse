---
name: eclipse-orientation
description: "Use when new to this install: where things live, which tool to reach for, what the sandbox hides"
version: 1.0.0
license: MIT
requires: [shell, read_file]
metadata:
  hermes:
    tags: [orientation, layout, sandbox, config]
---

## Where things live

The prefix (`~/.eclipse` unless `ECLIPSE_HOME` or `--config` / `ECLIPSE_CONFIG` said otherwise):

- `config.toml` — settings only, no prose
- `.env` — secrets: `ECLIPSE_WEB_AUTH_TOKEN`, `ECLIPSE_WEB_PASSWORD_HASH`. The config refers to
  them as `${NAME}`, so a key that looks empty may be set there
- `memory/MEMORY.md` — durable facts about the user and the setup
- `skills/` — saved procedures, this file among them
- `scripts/` — saved programs; last on `PATH` inside `shell` (a real command of the same name
  wins), and named in `ECLIPSE_SCRIPTS_DIR`
- `plugins/`, `profiles/` — wire manifests, and per-profile config overlays
- `state/sessions/sessions.db` — every session, in SQLite; `<session-id>.lock` sits beside it
- `state/install.json` — which build is installed, from which commit, on which channel
- `workspace/` — the file tools' root, when `tools.workspace_root` names it

`eclipse doctor` opens with the profile and the config path in use. That is the answer to "which
config am I reading" — not a guess about where it ought to be.

## Which tool

| Want | Use | Policy |
|---|---|---|
| read a file | `read_file` | allow |
| find text, or find a file | `search_files` | allow |
| write or change a file | `write_file` / `patch` | ask |
| run a command | `shell` | ask |
| fetch a public URL | `fetch` | ask |

`shell` for reading costs an approval and returns a screenful to reason about; `read_file` and
`search_files` are free and paged. Reach for them first, and keep `shell` for what only a shell can
do.

`fetch` refuses private, loopback and link-local addresses on purpose (SSRF). A LAN service is
reached with `shell` + `curl`, or with a `script` in `scripts/`.

## The sandbox

`shell` runs under bubblewrap when `[tools] shell_isolate = "process"` (the default):

- **It is a PID namespace.** `ps` sees PID 1 = `bwrap` and the handful of processes the command
  started. Host processes are invisible, so a `ps`/`pgrep` finding about the machine means nothing
  from in here.
- The network is **not** isolated by default: LAN and internet are reachable.
- The **filesystem is not hidden** in this mode: `~/.ssh`, `~/.gnupg`, `~/.aws` and `~/.hermes`
  are readable and writable from `shell`, because `process` scopes only the process tree. The hide
  list (`[tools] shell_isolate_hide`) is applied by `shell_isolate = "fs"` alone — and `fs` also
  makes the machine read-only, with only `workspace_root` and the scripts directory writable.
- Background work started inside a foreground call (`cmd &`) dies with the call's process group.
  `shell` with `background: true` is the other case: it starts a managed job that the `process`
  tool lists, waits on and kills, and that lives as long as the Eclipse process — a gateway
  restart loses it.

`write_file` and `patch` are confined to `[tools] workspace_root` — default: the directory `eclipse`
was started in — **and** to the scripts directory, which needs an absolute path. A path outside both
is refused by name, so a refusal is the confinement working, not a broken install.

## Reading and changing settings

The manual ships with the install, on disk, in two forms — read it rather than guessing a key's
name or its accepted values:

```
~/.eclipse/docs/configuration.txt     every setting and .env variable, plain text, for you
~/.eclipse/docs/configuration.html    the same, for a person
```

```sh
eclipse config docs                 # rewrite both files from this build — they describe the build
eclipse config docs --format text   # the same manual to stdout, to grep or page through
eclipse config docs --format json   # one document, for a program: name, type, default, accepts
eclipse config explain <key>        # what it does, its default, its value now, when it applies
eclipse config keys                 # every key this build reads
eclipse config show                 # the effective config, secrets redacted
eclipse config set <key> <value>    # and: unset
eclipse config check [--strict]     # keys in the file that nothing reads
eclipse config migrate --dry-run    # bring an older file's shape forward, then without --dry-run
```

The manual on disk is written by `config init`, by `install.sh`, and refreshed on every `upgrade`, so
if it is missing the install predates it — run `eclipse config docs` once rather than concluding the
setting is undocumented. Never answer "that setting does not exist" from memory: `config keys` is the
authority, and a key that is not listed there is one this build does not read.

A change applies to the **next** run, not the current process. Say that, rather than claiming a
change took effect in the run that made it.

## Worth not re-deriving

- `eclipse doctor` prints `ok` / `note` / `warn` / `problem`; only `warn` and above carry a `fix:`
  line. Its stale-lock finding is a `flock` probe, which the kernel answers for the whole machine and
  therefore correctly even from inside the sandbox: "held by pid X, which is not running" means
  nothing holds a lock on that file, and X is only the text left inside it.
- Cron is a systemd **user timer** (`cron install-timer`), not the gateway.
- `eclipse tools list` prints the registry, each tool's policy, and whether it is offered.
- `eclipse skills list` shows the procedures available; `skill_view <name>` reads one;
  `skill_manage` writes one.
- The dashboard and the gateway sign in with `ECLIPSE_WEB_USER` + `ECLIPSE_WEB_PASSWORD_HASH` in
  `.env` once `eclipse web passwd` has been run; before that, the shared `web.auth_token`.

## Memory or skill?

- A **fact** about the user or their machines, worth knowing every session → `memory`.
- A **procedure** for a kind of task — steps, commands, pitfalls → a skill.

Memory is a small budget injected into every turn whether or not it is relevant. A procedure put
there is paid for forever and read out of context; a skill is paid for once, as one line in the
index, and read only when it is wanted.
