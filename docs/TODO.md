# Eclipse — where we are, and what is next

This file is the working plan and the handoff. If a session dies, read this first: it says
what exists, what to build next, in what order, and how you will know it is done. Every
milestone below carries the design decisions already made so they are not re-litigated.

- **Name:** Eclipse (repo, binaries, config/state directories, `ECLIPSE_*` env vars).
  The `Agent` type in `eclipse-core` is the runtime, not the product name.
- **Status:** 0.1.0, alpha. Core loop, CLI, dashboard, sessions, streaming, cancellation,
  approvals, plugins, profiles, provider wire profiles all work and are tested.
  338 tests, `fmt` + `clippy -D warnings` clean, CI green on every push.
- **Repo:** https://github.com/mmhorda/eclipse (private).
- **Read next:** [docs/USER.md](USER.md) for how it behaves today,
  [docs/TECHNICAL.md](TECHNICAL.md) for how it is built.

## Order of work

**Shipped recently** (so nobody re-opens it): the startup panel and per-request readout
(`7011ca5`), the full-screen TUI (`a8eae92`), sessions in SQLite with search (`bf8691a`),
and M1's first slice — `.env`, `${VAR}`, precedence, redaction (`601c048`). Details in
`CHANGELOG.md`.

| # | Milestone | Why it is here | Size |
|---|---|---|---|
| **M1** | `.env` + per-surface, per-profile config | **in progress — see "Now" below** | M |
| M2 | Context files: `AGENT.md`, `USER.md`, `MEMORY.md` | the agent needs a persona, a user model and a memory before skills make sense | L |
| M3 | Tools schema, one source of truth | plugins, skills and docs all describe tools; needs one schema | M |
| M4 | Skills (`SKILL.md`) | the big capability multiplier, and the reason for M2's memory | L |
| M5 | `scripts/` the agent writes | small, high value: a workflow becomes a file | S |
| M6 | `install.sh`, versions, releases | so it can be installed and versioned by anyone, incl. Max | S |
| M7 | MCP plugin kind | the cheapest way to jump capability | M |
| M8 | Hardening leftovers | known gaps, none blocking daily use | M–XL |
| — | M5.4 leftovers (picker, dashboard search) | small, and the store already answers the queries | S |

M1 → M2 → M4 is the spine: config decides where the files live, M2 defines what goes into
the prompt, M4 builds on both. M3, M5, M6 are independent and can be interleaved.

## Now — M1 in progress

Being built in slices, so a dead session loses minutes rather than a milestone:

| slice | who | state |
|---|---|---|
| `dotenv.rs` — parse `.env` (comments, quotes, `export`, BOM/CRLF, invalid UTF-8), `load`, `load_files`; 14 tests | **Copilot worker (claude-sonnet-5.5)** | **done** — reviewed: API as specified, no `unwrap()` outside tests, its four ambiguity calls are documented in the module |
| `interpolate.rs` — `${VAR}` / `${VAR:-fallback}` after parsing, `$$` escape, errors naming file + key; 12 tests | me | done |
| precedence: environment > profile `.env` > shared `.env` > `config.toml` > defaults, through one lookup | me | done |
| `config init` writes `.env` (`0600`, generated token), never overwrites it; config refers to `${ECLIPSE_WEB_AUTH_TOKEN}` | me | done |
| `config show`: the `.env` chain, redaction by key name (not a field list) | me | done |
| docs (`USER.md`, `TECHNICAL.md`, this file) + CHANGELOG | me | done |
| `[cli]` section (`color`, `history_size`, `approval`, `markdown`) and its consumers | — | **not started** |
| `[web]` additions (`session_ttl_hours`, `default_profile`) and their consumers | — | **not started** |
| `[user]` section | — | belongs with M2 (the user-model file) |

Deliberately not shipped as commented-out keys in the starter config: a setting the code
does not read is worse than a missing one, so `[cli]`/`[web]` fields arrive with their
consumers, not before them.

Rules for whoever picks this up: the parser is a pure function over text (no env mutation, no
interpolation inside `.env` — that is deliberate, see the design below); precedence is
resolved in one place (`config::resolve`) so the CLI, TUI and web cannot disagree; a key that
looks secret never appears in `config show`, in an error message, or in a log.

Verification for M1 as a whole is the "Done when" line at the end of the section.

## M1 — Configuration: `.env`, per surface, per profile

**Today:** one `config.toml` with `[agent]`, `[provider]`, `[tools]`, `[tools.shell]`,
`[fetch]`, `[sessions]`, `[web]`, `[plugins]`. Secrets live in `config.toml`
(`provider.api_key`, `web.auth_token`) and in `ECLIPSE_*` environment variables. Precedence:
environment > file > defaults.

**Wanted:** configuration and secrets in a `.env` next to the config, addressable from
`config.toml` by `${VAR}`; separate sections for the three surfaces (user/agent, CLI, web);
all of it per profile.

Design:

1. **`.env`** — `<config dir>/.env` plus `<config dir>/profiles/<p>/.env`, plain `KEY=VALUE`
   with `#` comments and optional quotes, **no** shell evaluation. Layered: real
   environment > profile `.env` > shared `.env` > `config.toml` > defaults. `.env` is read
   before `config.toml` so `${VAR}` in the TOML can reference it.
   - `config init` writes `.env` with mode `0600` and a generated `ECLIPSE_WEB_AUTH_TOKEN`.
   - `config show` redacts every value whose key matches
     `(?i)(token|key|secret|password)`, and prints which `.env` files it read.
2. **`${VAR}` interpolation** in `config.toml` (strings only, `${VAR}` and `${VAR:-default}`),
   unresolved variables are a config error that names the key — never an empty string.
3. **Sections.** Keep `[agent]` (identity + model behaviour) and `[provider]`, add:
   - `[cli]` — `color`, `history_size`, `approval` (`ask`|`auto`), `markdown`;
   - `[web]` — existing plus `session_ttl_hours`, `default_profile`;
   - `[user]` — the user model file name/location and its budget (see M2).
   Anything that is per-surface must not be readable from another surface's code path
   (e.g. the CLI never reads `[web]`).
4. **Per profile** — the overlay already merges key-by-key; `.env` gets the same treatment,
   and `config show --profile p` prints the merged view plus the `.env` chain.

Done when: `ECLIPSE_*` in `.env` drives a run; a secret in `.env` is usable as
`api_key = "${OPENAI_API_KEY}"`; a profile's `.env` overrides the shared one; unresolved
`${VAR}` fails with the key name; `config show` output contains no secret; `config init`
produces `0600`; docs updated; tests for all of it.

**Not** wanted: `${VAR}` inside `.env` (recursion), and secrets in `config.toml` remaining
the recommended path — the guide should push people to `.env`.

## M2 — Context files: `AGENT.md`, `USER.md`, `MEMORY.md`

**Today:** `agent.system_prompt` is a single string in config; plugin prompt fragments are
appended to it; per-session memory exists for trimmed turns only.

**Wanted:** the layered context Hermes and Pi have, as files on disk the user can edit.

| File | Who writes it | Scope | Purpose |
|---|---|---|---|
| `AGENT.md` | the user | global or per project, discovered by walking up from cwd | how to work in this project: conventions, commands, gotchas |
| `USER.md` | the user | per profile | who the operator is: preferences, environment, standing rules |
| `MEMORY.md` | the agent (and the user) | per profile | durable facts the agent learned; budgeted, `§`-separated entries |

Layout:

```
<config dir>/AGENT.md                   global instructions, always loaded
<config dir>/profiles/<p>/USER.md
<config dir>/profiles/<p>/MEMORY.md
<workspace>/AGENT.md                    project instructions (walk up to the repo root)
<workspace>/.eclipse/AGENT.md           same, for people who do not want it at the root
```

Design:

- **Discovery.** For `AGENT.md`: start at the workspace root and walk *up* collecting every
  `AGENT.md` / `.eclipse/AGENT.md` until a `.git` or `$HOME` boundary; nearest last so it can
  override. Global `<config dir>/AGENT.md` is prepended. Same names as Hermes so a repo's
  file works in both.
- **Injection order** (system prompt assembly): configured `agent.system_prompt` →
  global `AGENT.md` → project `AGENT.md` (root→leaf) → plugin prompt fragments → `USER.md`
  → `MEMORY.md`. Each layer is labelled with `## <file> (<path>)` so the model knows where a
  rule came from, and so a bad rule is traceable to a path.
- **Budgets.** `agent.context_files_budget_chars` (default 12000) across the file layers,
  plus a per-file cap (default 6000). Over budget: keep the head and the tail of each file
  with an explicit `[… truncated: N chars]` marker, never silently. Over the total: drop
  whole layers from the cheapest (global) first and say which were dropped.
- **`MEMORY.md` writes.** A built-in `memory` tool (`add` / `patch` / `remove` / `list`)
  with an entry budget (default 3000 chars) that refuses overflow with the current entries,
  a lock file (`MEMORY.md.lock`, advisory `flock`) and atomic replace (write temp + rename),
  so a concurrent CLI and dashboard cannot interleave. Entries are `§`-separated lines, no
  timestamps — a memory that needs a date carries it in the text.
- **No silent writes.** Memory changes are shown to the user inline (`memory: added “…”)`)
  and there is `eclipse memory list|edit|prune` plus `eclipse context show` printing exactly
  what would be injected, with byte counts per layer.
- **Per-session memory stays** as it is (a different mechanism: trimmed-turn summaries).

Done when: a repo `AGENT.md` changes behaviour on a live run; `USER.md`/`MEMORY.md` are
injected and traceable in `eclipse context show`; the `memory` tool refuses at the budget and
survives two concurrent writers; truncation is visible, never silent; docs + tests.

## M3 — Tools schema

**Today:** built-ins implement `Tool` and describe themselves in code; plugin tools carry a
JSON Schema file; the dashboard lists names; nothing emits a machine-readable schema.

**Wanted:** one description of every tool, used by the model request, the docs, the dashboard
and integration tests.

Design: a `ToolSpec { name, description, parameters: JsonSchema, policy, surface, source }`
where `source` is `builtin | plugin:<name> | skill:<name>`. `ToolRegistry` builds specs,
`eclipse tools list [--json]` and `eclipse tools schema` print them (`tools.schema.json` as a
single JSON-Schema document with `$defs` per tool, so an external client can validate
arguments). Per-profile disabling: `[tools] disabled = ["shell"]` — removed from the model's
tool list *and* rejected by the registry, so a hallucinated call cannot slip through.

Done when: every built-in and plugin tool appears in `eclipse tools schema`; a test validates
the emitted document as JSON Schema and checks each tool's parameters against it; docs list
tools from the schema rather than by hand.

## M4 — Skills (`SKILL.md`)

**Today:** nothing. The model has tools, no procedures.

**Wanted:** the Hermes/Pi skill format, loadable unmodified from a Hermes install, so the
library Max already has is usable in Eclipse.

Format — a directory with `SKILL.md`:

```markdown
---
name: nightly-backup
description: "Use when backing up the media stack."
version: 1.0.0
tags: [backup, ops]
requires: [shell]          # optional: tools the skill needs
---

Body: what to do, in imperative steps, with the exact commands.
```

plus optional `scripts/`, `references/`, `templates/` beside it.

Discovery, in order: `<config dir>/profiles/<p>/skills/`, `<config dir>/skills/`,
`<workspace>/.eclipse/skills/`, and skills shipped inside plugins (`skills/` in the plugin
directory). A profile's skill shadows a shared one by name.

Loading — progressive, like Hermes: the system prompt gets an **index** (name + description
+ one-line "use when"), not every body; a `skill_view` tool loads a body (and `skill_view`
with a path loads a linked file); a `skill_manage` tool lets the agent create and patch skills
it learned while working. Index budget: `skills.index_budget_chars` (default 4000), entries
dropped newest-usage-last with a visible note.

Done when: a copy of a real Hermes skill (e.g. `hermes-administration`) loads and is usable
without edits; a skill's `scripts/x.sh` runs through the `script` tool with the skill's
directory as cwd; `eclipse skills list|view|validate`; frontmatter errors are reported, not
ignored; tests for shadowing, index budget and a broken skill.

## M5 — `scripts/`: workflows the agent writes

**Today:** the agent can only run shell commands inline; a procedure it works out is lost
unless it writes it into a file itself and remembers.

**Wanted:** a directory the agent is *meant* to write into, plus a tool to run what is there.

- `<config dir>/scripts/` and `<config dir>/profiles/<p>/scripts/`, exposed as
  `ECLIPSE_SCRIPTS_DIR` to tool processes and added to the `PATH` of `shell` and plugin tools.
- Tool `script`: `{ "list": true }` lists scripts with their first comment line as the
  description; `{ "name": "backup-media", "args": ["--dry-run"] }` runs
  `<scripts dir>/<name>` (no path traversal, must be a regular executable file, policy `ask`
  by default).
- The file tools already allow writing there when configured (`[tools.write_file].root` — or
  a dedicated `scripts` allowance), so the flow is: the agent solves something, writes
  `scripts/backup-media.sh`, runs it, and next time calls it directly.
- `eclipse scripts list|run|cat`, and scripts are listed in `eclipse tools schema` as one tool
  with a description generated from the directory.

Done when: live run writes a script and reuses it in a second run; traversal and
non-executable files are refused; docs explain the intended workflow.

## M5.4 — Sessions in SQLite — DONE

Shipped: `sessions.db` (WAL, `0600`) with `sessions`, `messages`, `memory` and an FTS5
index; `SessionStore`'s public API unchanged, so the CLI, TUI, web surface and tests did not
move. One-time import of existing `.jsonl` transcripts (files kept, delete removes them so
they cannot resurrect), `eclipse sessions search`, and a `LIKE` fallback when a build has no
FTS5. Verified by importing a copy of a real 22-session state directory: list, show, export,
search, delete and a second open all behaved.

Still open, and small:

- **Session picker in the TUI** — `/sessions` listing `store.list()` with fuzzy filtering,
  entering to resume. The store answers the query already; only the pane is missing.
- **Search in the dashboard** — the web surface can call `store.search` as-is.

The plan below is kept for the record.



Today a session is one `.jsonl` file plus sidecars (`<id>.memory.json`, plus renames kept
in a header record), and `list`/`prune` walk the directory. That is simple and greppable,
and it is the wrong shape for what is coming: a session list with titles and timestamps, a
picker in the TUI, `eclipse sessions search`, and a dashboard reading the same store.

Swap the storage behind `SessionStore` (its public methods stay; callers — CLI, TUI, web,
tests — do not move):

- `sessions(id PK, created_ms, updated_ms, title, cwd, model, profile, archived, messages)`
  — one row per session, so listing is an index scan instead of N file reads.
- `messages(session_id, seq, at_ms, role, content, tool_calls, tool_call_id, name, PK(session_id, seq))`
  — the transcript, appended per record like the JSONL was.
- `memory(session_id PK, body)` — the sidecar becomes a row, so it cannot be orphaned by a
  rename or a prune.
- `search` — FTS5 over `messages.content` when the bundled SQLite has it, `LIKE` as a
  documented fallback; one `search()` API either way, tested against both.
- Migration: on first open, import every existing `<id>.jsonl` and sidecar into the DB in one
  transaction, then leave the files in place (never delete a user's transcripts) and record
  a `meta` row so the import runs once.

`rusqlite` with `bundled` (no system SQLite), `journal_mode=WAL`, `foreign_keys=ON`.
Export keeps writing JSONL — it becomes the interchange format, not the store.

Done when: the existing session tests pass against the new store, the import is verified on
a copy of a real `~/.local/state/eclipse/sessions`, and search returns hits with the session
and the message ordinal.

## M5.5 — Dashboard parity for the CLI readout

The CLI shows context fill, cache hits, prefill/decode and tokens/s; the dashboard receives
the same numbers as an SSE `stats` event but renders none of them. Small job: a footer bar in
`index.html` (context used/budget, cache share, t/s) fed by that event, using the same
vocabulary and the same rule — an unreported field is `--`, never a zero.

Done when: a run in the browser shows the same numbers a terminal would, and a silent server
shows `--` in both.

## M6 — Install, versioning, releases

**Today:** `install.sh` builds and installs (see below); no tags, no CHANGELOG, no releases.

- `install.sh` — `./install.sh` (build release, install `eclipse` + `eclipse-web` into
  `--prefix`, default `~/.local`, write config if absent, print the PATH line),
  `--uninstall` (remove binaries, keep config/state unless `--purge`), `--dry-run`,
  `--force`. Must work as a non-root user and never touch a config that already exists.
- `CHANGELOG.md` in keep-a-changelog form; version bumps in `Cargo.toml` (workspace) and a
  `vX.Y.Z` tag per release.
- Release automation: a workflow on tag that builds Linux x86_64 (and later macOS/Windows)
  binaries, attaches them to a GitHub release with `SHA256SUMS`.
- Deferred: crates.io (needs a registry decision), distro packaging.

Done when: a clean machine can `git clone` → `./install.sh` → `eclipse --version`; uninstall
leaves nothing behind but config; a tag produces a release with binaries.

## M7 — MCP as a plugin kind

`kind = "mcp"` already parses and is rejected with a reason. Implement it as a stdio
JSON-RPC client: `initialize` → `tools/list` → register each remote tool as a `Tool` whose
`call` sends `tools/call`; server lifecycle tied to the agent process, one connection per
plugin, crash restarts on next call. Config in the manifest: `command`, `args`, `env`,
`policy` per tool (default `ask`), `timeout_secs`. Out of scope: MCP resources, prompts,
sampling, HTTP transport.

Done when: a real MCP server (e.g. `mcp-server-filesystem`) is usable through a manifest, its
tools appear in `eclipse tools schema` with `source = "plugin:mcp:<name>"`, and a dead server
produces a tool error, not a hang.

## M8 — Hardening leftovers (carried over, unchanged)

- **Shell sandbox:** none. `shell` has timeout, output cap, process-group kill and an optional
  allowlist; a child that leaves its process group escapes the kill. Options: cgroup, or a
  `bubblewrap`/`firejail` wrapper when present, or document it as trusted-local-only (current
  stance).
- **Cancellation reach:** a provider that ignores a dropped connection, or an escaped child,
  keeps working after the run stops. The run's *state* is correct; the work is not stopped.
- **Dashboard scope:** loopback only, single token, no TLS, no multi-user. Binding elsewhere
  needs all three.
- **Providers:** OpenAI-compatible only. Native Anthropic/Gemini APIs need a provider trait
  extension, not a hack in the request body.
- **Channels:** CLI and web only; no chat-bot/email gateways.
- **Plugin runtime:** command-only. No WASM, no embedded scripting, no signing/registry.
- **Unknown config keys are ignored.** A typo (`bogus_setting = 5`) or a key in the wrong
  table (`api_key` under `[web]`) loads silently and does nothing. Found while verifying M1:
  a misplaced `${VAR}` error reported `web.api_key`, which made the mistake obvious only by
  accident. `#[serde(deny_unknown_fields)]` would catch it, and needs care, because plugin
  provider profiles and profile overlays may legitimately carry keys a given build does not
  know yet. Better as a warning-first pass (`config check` listing unknown keys) than a hard
  failure.

## Decisions already made (do not re-litigate)

1. **Plugins are data plus a process.** No ABI, no interpreter, no in-process plugin code.
   The manifest is the interface; trust comes from the allowlist, not a sandbox.
2. **Profiles shadow by name, arrays replace.** Overlays merge tables key-by-key; arrays and
   scalars replace, so `[plugins] enabled` in a profile is the profile's whole list.
3. **`default` profile keeps the plain state directory** (`sessions/`, `history`), so an
   install keeps working when profiles are introduced.
4. **Hooks run before approval** — a guard that refuses a call must not first prompt the user.
5. **Plugin processes get a reduced environment** (`PATH`, `HOME`, `LANG`, `TZ`, the names the
   manifest asks for, `ECLIPSE_*` context). The agent's whole environment is never passed.
6. **Skills are files, ported from the Hermes format verbatim.** If a Hermes skill needs edits
   to load, the loader is wrong, not the skill.
7. **Memory is per profile and budgeted**, written atomically under a lock, and every write is
   visible to the user.

## If this session is dead

```sh
cd /mnt/sandbox/projects/rust-agent
git pull                              # repo: github.com/mmhorda/eclipse
cargo test --workspace --offline      # 310 tests, must be green before anything else
./target/debug/eclipse context show   # once M2 exists: what is in the prompt and why
```

Then read "Now" first: it says which slice is in flight and what is left of it. Otherwise pick
the first unchecked milestone above. Conventions to keep: `fmt` + `clippy -D
warnings` clean, every new behaviour with a test named as a sentence, docs updated in the same
commit (`docs/USER.md` for behaviour, `docs/TECHNICAL.md` for internals, this file for plan),
conventional commit messages, one milestone per branch, push to GitHub so nothing lives only
in a session.
