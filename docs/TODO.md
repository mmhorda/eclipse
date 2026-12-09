# Eclipse — where we are, and what is next

This file is the working plan and the handoff. If a session dies, read this first: it says
what exists, what to build next, in what order, and how you will know it is done. Every
milestone below carries the design decisions already made so they are not re-litigated.

- **Name:** Eclipse (repo, binaries, config/state directories, `ECLIPSE_*` env vars).
  The `Agent` type in `eclipse-core` is the runtime, not the product name.
- **Status:** **0.28.0**, **beta**, **public** (cut 2026-12-09). M1–M27 are done. The tree is
  **212 849 lines of Rust in four crates** — `eclipse-core` 130 637, `eclipse-cli` 48 960,
  `eclipse-web` 23 997, `eclipse-gateway` 9 255 — plus a hand-written dashboard (`index.html`,
  7 829 lines) and a TOML writer that keeps a file's comments. **2 975 test functions**, `fmt` +
  `clippy -D warnings` clean, CI green on both jobs (`verify` running the suite, and MSRV 1.95
  compiling every target) for every push. **No issue is open:** `#1315` (the verbatim tail is
  bounded by tokens, not only by turns) and `#1310` (a weak judge is named by `doctor` and by the
  turn that escalated whole) shipped here, and the second is the half of `#1271` that reports a
  judge before it costs another card.
- **What it is now:** a whole agent from one binary, and no service needed to start it. The loop
  — streaming, reasoning, tool calls, compaction — behind three front ends over one command
  table (REPL, full-screen TUI, loopback dashboard); sessions in SQLite with search and
  cross-session recall; approvals in and out of process plus a third `smart` mode; providers as
  routes with fallback, an `aux` route and typed provider options; skills, plugins (command, and
  MCP over stdio and Streamable HTTP), profiles, scripts, `execute_code`, deferred tools,
  structured output, scheduled jobs and flares; shell isolation through bubblewrap; and the
  gateway carrying the OpenAI-compatible `/v1/chat/completions` endpoint, the dashboard and the
  scheduled upgrade check on one pid, with both upgrade channels and four crates on crates.io.
- **Repo:** https://github.com/mmhorda/eclipse (Apache-2.0), **public since 2026-11-28**. Every
  tag from `v0.1.0` to `v0.28.0` is a GitHub release carrying an x86_64 Linux tarball and
  `SHA256SUMS`. All four crates are on crates.io from **0.13.2** onward and the set is current
  through **0.28.0**, published bottom-up — `eclipse-core` → `eclipse-web` → `eclipse-cli` →
  `eclipse-gateway` — from the tag (`#241`). The CLI's *package* is `eclipse-cli` and its binary
  is `eclipse`: the bare `eclipse` name on crates.io belongs to an unrelated project, so
  `cargo install eclipse-cli` is what a stranger types. The repository is the only remote copy, so a push is the backup, and the
  update notice works because the release API answers without a token.
- **What the work is now:** not milestones. The `agy` audit turned the loop, the surfaces and the
  docs over line by line and filed **228 issues**; every one of them is closed, and so is the rest
  of the backlog — **0 open** at the 0.24.0 cut. What is left is the `Later` list and the
  non-goals. A new finding gets an issue in the audit's shape: what is true today with a
  `path:line`, the proof, and a **Done when** list. *The audit backlog* section below is the
  record of that sweep, not a queue.
- **How a release is cut:** `chore(release): X.Y.Z` on a branch off `develop` — the workspace
  version in `Cargo.toml` together with the four internal pins (the CLI and the web crate on
  `eclipse-core`, the gateway on both), `Cargo.lock`, and the dated `CHANGELOG.md` section —
  merged into `develop`, then a pull request from `develop` into `main` merged with a **merge
  commit** (the branch policy refuses anything else, and a squash loses the shared history), and
  the tag cut on that merge commit. The release workflow refuses a tag that is not an ancestor of
  `origin/main`, and refuses one whose version disagrees with `Cargo.toml`. Publishing the crates
  is a separate step in dependency order, when it is worth doing.
- **A release that adds, removes or renames a config key bumps `CONFIG_VERSION`** and writes
  `crates/eclipse-core/tests/fixtures/starter-v<N>.keys`; `tests/config_shape.rs` fails until it
  does. Without the bump the file's stamp says the new shape is the old one, so `config migrate`
  prints `N -> N` and `doctor`'s "written for shape vN" warning cannot fire — 0.16.0 shipped
  `[search]` that way (`#702`).
- **Read next:** [docs/USER.md](USER.md) for how it behaves today,
  [docs/TECHNICAL.md](TECHNICAL.md) for how it is built, [docs/RIG-STUDY.md](RIG-STUDY.md)
  for the gap analysis against rig.rs that M9–M15 come from.

## Reading this file

Five things live here, and each has its own kind of section:

- **Where we are and what is next** — the head of this file, then *Order of work* (the milestone
  record), then *Now* (the release in hand) and *The audit backlog* (the queue that replaced
  milestone planning).
- **The design of a milestone, and its "done when"** — its own `## M<n>` section.
- **What a landed milestone did *not* deliver** — the matching `## M<n> state` section (M4, M5,
  M12 slices 1–3, M18, M9b, M19, M22, M23, M25, M26, M27). Read it before re-opening anything.
- **The defect programme** — *The audit backlog*, which names clusters and issue numbers rather
  than restating each finding.
- **Decisions already made** — the things settled once so they are not argued again. M8 is
  closed (decisions 15–18).

Commit messages and `CHANGELOG.md` say what changed and when; this file says why.

## Contents

`Order of work` · `Now` · `The audit backlog` · M1 · M2 · M17 · M18 · M3 · M3b · M4 (+ state) ·
M5 (+ state) · M5.4 · M5.5 · M6 · M16 · M7 · M8 · M9 (+ M9b state) · M10 · M11 · M12 (+ 3 state
slices) · M13 · M14 · M22 · M15 · M19 (+ state) · M20 · M21 · M23 · M26 · M24 · M25 · M27 · M1
slice record · Later · Decisions · If this session is dead

## Order of work

**Every milestone is closed**, M1 through M27. The two tables below are the record of what each
one was and why it exists; the five that landed last are named again under *Now*, because a
reader who stops at the tables would think M24 and M25 were still ahead. Nothing here is a
queue — the queue is *The audit backlog*.

**Shipped, newest last** (so nobody re-opens it): 0.4.0 shell isolation and 0.4.1's isolation
report; 0.5.0 settings, `doctor` and the archive as memory; 0.6.0 the gateway as one process;
0.7.0 a day of repairs; 0.8.0–0.9.0 the dashboard becoming a program and not a viewer; 0.10.0
`config migrate`; 0.11.0 the two shipped skills; 0.12.0 sight; 0.12.5–0.13.3 the four crates
reaching crates.io and the audit's first forty-odd confirmed defects closing. Details in
`CHANGELOG.md`.

| # | Milestone | Why it is here | Size |
|---|---|---|---|
| **M1** | `.env` + per-surface, per-profile config | **done** — `[user]` landed with M2 | M |
| **M2** | Context files: `AGENT.md`, `USER.md`, `MEMORY.md` | **done** — the agent knows who it is talking to, and a repo can tell it how to work | L |
| **M3** | Tools schema, one source of truth | **done** — `tools list`, `tools schema`, `[tools] disabled`; plugins, skills and docs all describe the one descriptor | M |
| **M4** | Skills (`SKILL.md`) | **done** — the big capability multiplier, and the reason for M2's memory; the `script` tool followed in M5 | L |
| **M5** | `scripts/` the agent writes | **done** — a workflow becomes a file: `script` tool, `eclipse scripts`, `write_file` into the directory, scripts on `shell`'s `PATH` | S |
| **M6** | `install.sh`, versions, releases | **done** — one directory, one install script, a version that `--version` and the tag agree on, every tag from `v0.1.0` to `v0.4.1` published with binaries, repo public | S |
| **M16** | First run: `eclipse setup` | **done** — the door: no install should need a hand-edited TOML to start | M |
| **M3b** | Approvals and model selection | **done** — the two things felt within an hour of installing: a y/N prompt for everything, and one model with no way to see what the server serves | S |
| ~~M17~~ | ~~Resume and switch sessions~~ | **done** — `-c`, `/resume`, `/new`, `--last`; workspace scoping deliberately left out | S |
| **M18** | Update check and `eclipse upgrade` | **done** — both channels upgrade with one command and `--check` for cron: a checkout is pulled and rebuilt, a release tarball is verified and swapped in with `.old` for a rollback | S–M |
| **M19** | Slash-command completion | **done** — one command table behind both front ends and `/help`; Tab in the REPL, a `/` menu in the TUI; `## M19 state` lists what it did not deliver | S |
| **M20** | Deferred tools (`tool_search`/`tool_describe`/`tool_call`) | **done** — `[tools] deferred`; the three are registered only when something is deferred, and `tool_call` routes through the same funnel as a direct call | M |
| **M21** | `execute_code` + the tool bridge | **done** — a program the agent writes can call its tools through a Unix socket; `script` gets it too | M |
| **M7** | MCP plugin kind | **done** — a stdio JSON-RPC client; a server's tools land in the registry as `plugin:mcp:<name>`, one process per server. See `## M7 state` | M |
| **M8** | Hardening leftovers | **done** — `config check`, the `ETXTBSY` retry and cancellation reach are closed; what remains is stance, not work. See `## M8` | M–XL |
| — | M5.4 leftovers (picker, dashboard search) | **done** — the `/resume` filter and `/api/search` | S |

**Loop maturity** (from [RIG-STUDY.md](RIG-STUDY.md) — the agent loop itself, not the
product around it). Order matters: M9 is the extension point every later milestone uses.

| # | Milestone | Why it is here | Size |
|---|---|---|---|
| **M9** | Hook surface + per-turn request patch | **done** (`975318d`) — surface in; **M9b** made it reachable (`[hooks]`, `redact-secrets`); two M9b items stay blocked on M13/M14, see `## M9b state` | L |
| **M11** | Per-run budget + tool concurrency | **done** — `run --max-iterations`, the web body field, and `[tools] concurrency`; see the section | S–M |
| **M10** | Provider options + error taxonomy | **done** (`32009f9`) — `ProviderFailure` with status/body/request id/hint, a policy that retries what never got an answer and repeats a cut stream once, and typed `top_p`/`seed`/`stop`/`reasoning_effort`/`parallel_tool_calls`/`tool_choice` | M |
| **M12** | Model routes, fallback, aux tasks, subagents | **done** (slices 1–3; see `## M12 state — slice 3` for what it did *not* deliver) — routes and fallback, the `aux` route, the role table, and the `delegate` tool | L |
| **M14** | Streaming + tracing + cassette | **done** — `ReasoningDelta`/`ToolCallDelta` through every surface, spans with GenAI attribute names, a cassette that replays with no server running; `## M14 state` lists what it left out | M |
| **M13** | Durable runs, out-of-process approvals | **done** — approval survives the process that asked; scoped to pending calls, not a second state machine. See `## M13 state` | L |
| **M15** | Structured output (`run_typed`) | **done** — `--schema`/`[agent] output_schema`, `run_typed`, one retry carrying the parse error. See `## M15 state` | S–M |
| **M22** | Compaction: compile the handoff, then one bounded question | **done** (22a–22d; see `## M22 state`) — replaces drop-the-oldest trimming with the `nox-compact` design: deterministic compile of the middle window, one validated judgement pass on `aux`, and the harness that measures both | S / L / M / S–M in four slices |

Recommended order was the table order, and **every milestone in both tables is closed**, M22
included: M7 (the MCP plugin kind) and M8 (the hardening list) were the last two product-side
ones, and M8's work items — `config check`, the `ETXTBSY` retry, cancellation reach — are done.
Its four stance entries are decisions 15–18 below. The follow-up tail closed with it: M5.4's
leftovers, M15's `cron --schema`, M7's `--no-mcp` and `[plugins] mcp_timeout_secs`, and M5.5.

**The five that landed after these tables were written** — named here because a reader who stops
at the tables would think they were still ahead:

| # | Milestone | What it delivered |
|---|---|---|
| **M23** | Sessions you can manage | pinned is a column; pin, rename and delete from the dashboard behind the CSRF token; one ordering rule behind every surface |
| **M24** | Settings in both surfaces, and `eclipse doctor` | one `config set` behind a TUI pane and a web page; `doctor` finds what will not load and can disable it instead of failing the run |
| **M25** | The gateway | one process, one systemd user unit: the dashboard, `/v1/chat/completions` and the scheduled upgrade check on the same pid; cron keeps its own timer |
| **M26** | Cross-session recall | the archive injected as memory (off by default), archive-wide discovery, and the ranking that keeps the two from fighting |
| **M27** | The mouse owns what capture took | drag-select with edge scrolling, a button-2 Copy/Paste/Clear menu, `wl-copy`/`xclip`/`xsel` then OSC 52 — selection and paste back from `EnableMouseCapture` |

**What "done" does not mean.** It means the milestone's own acceptance criteria are met and
pinned by tests — not that nothing was left out. Each `## M<n> state` section lists what its
milestone deliberately did not do, and those lists are the real backlog: a milestone that left
something open still left it open when nothing later claimed it, which is exactly how most of
the audit's findings survived as long as they did.

## Now — 0.13.4, cut 2026-12-03

**The release in hand.** 0.13.4 is the same `agy` audit worked in batches instead of one issue per
pull request: **twenty findings** across five families, every one of them a place where the tool
said something it did not do. Two config passes closed the writer — a `[[provider.route]]` header
did not end `[provider]`, so `config set` edited a route and reported success, and `set_in_text`
never re-ran `context.validate()`, so it saved files that every later command refused. The
sandbox learned that a hide is a file too (`#552` was hiding directories and missing `~/.netrc`).
The MCP transport stopped losing servers — a byte-range `drain` that panicked mid-character, a CRLF
stream that never split, a session id reused after the server forgot it. The CLI stopped lying:
a goal loop that re-fired on cancel, `doctor --fix --json` reporting what it had just fixed,
`approve` ignoring `--yes`, `--dry-run` pruning sessions, `run -` telling the model a person had
refused something nobody was asked. And a cancelled run now closes its own ledger row.

**Two core slices landed as groundwork, not as features**: `#656` parses a unified diff once and
`#657` gives the session a plan it keeps, with the `plan` tool that writes it. Nothing draws them
yet — they are `pub` in `eclipse-core` with no caller, which is why they ride a patch release. The
version that ships them to a person is **0.14.0**, when the renderers land.

**How the work was batched, and why it is the rule now.** One issue per pull request was ~3
minutes of CI plus an update-branch per issue. Grouping by the file an issue names — five per pull
request, four families plus one — put twenty findings through five CI cycles. The cost is real and
was paid twice: two batches touching `config.rs` conflicted when the first merged, and a change to
the settings catalogue broke a *dashboard* test that `-p eclipse-core` cannot see, so anything
touching `choices()` or `about()` runs the workspace suite. Every new test was run against the
unfixed code first; three existing tests turned out to encode the bug they were meant to catch.

**Where the backlog stands now:** 188 closed, **40 open — 12 major, 28 minor.** What is left is
mostly the two architecture-shaped ones (`#549` a per-run `TurnResults`, `#558` usage returned
alongside the message) and the TUI/dashboard minors. They get their own pull requests; neither
belongs in a batch of local fixes.

## The audit backlog

**What the audit was.** `agy` 1.5.23 on `gemini-4-neon-high`, print mode, `--mode plan`,
read-only: seven passes over the config surface, execution and cancellation, state and I/O, the
web and gateway surfaces, the CLI verb core, the feature commands, and the TUI with the docs as
a contract. Every finding was opened and checked by hand at the cited line before it was kept;
each issue carries a severity, a `path:line`, the quote that proves it, and a **Done when** list.
The working file is `/mnt/sandbox/projects/eclipse-audit/findings.md` (55 KB, deliberately
outside the repository); the issues are the durable copy.

**Where it stands:** 188 closed, **40 open — 12 major, 28 minor.** The clusters, majors named so
the order is arguable against numbers rather than adjectives:

| Cluster | Majors open | Major issues |
|---|---|---|
| Config writer, validation, and who a file belongs to | 0 | **done** — #535 #537 #540 #542 #543 #546 |
| MCP transport | 0 | **done** — #564 #568 |
| Isolation, approvals and the web boundary | 3 | #574 #575 #587 |
| Concurrency, cancellation, goals and flares | 5 | #549 #555 #573 #583 #607 |
| The TUI and the dashboard | 4 | #563 #608 #609 #610 |

The 28 minors sit in the same areas plus state/cron persistence and the docs that disagree with
the code, and are mostly one- or two-line findings.

Six of the majors are one shape — **a gate that reports success while the thing it guards is
wrong** (`#535` writes keys into the wrong section, `#540` saves a config that cannot load,
`#575` sends one route's key to another route's endpoint, `#586` weakens `deny` policies on a
re-run of `setup`, `#552` drops every regular file from the hide list, `#549` defeats the #482
memory taint gate). They go first inside each cluster, because a wrong success message is worse
than a refusal.

**How a finding becomes a fix.** One branch per issue, named after it (`fix/535-writer-section`,
`fix/598-tick-lock`), one pull request into `develop`, squash-merged on green, and the issue
closes with the merge. A fix that discovers a second defect files a new issue in the same
session rather than folding it in silently, so a cluster can grow while it is being worked —
which is expected, and better than a finding that survives only in a commit message.
Every fix quotes the behaviour it changes in `CHANGELOG.md`, in the voice the audit used: what
was true, what is true now.

**What is not the audit.** Eight enhancements (#641–#648: local provider profiles, Ollama Cloud
as a provider `setup` offers, search, mid-run input, `/stop`, the dashboard's reload, reasoning
display, an audio lane) and three roadmap items (#171 write-capable flares, #242 `shell_isolate`
cgroups, #509 the bot adapter). They are real requests with issues of their own and they are not
in the remediation order: a defect that makes the tool lie outranks a feature that makes it
useful, and the audit is what is in front.

## M1 slice record (closed)

M1 was built in slices, so a dead session lost minutes rather than a milestone. Kept as the
record of what each slice cost and what was reviewed — nothing in it is open:

| slice | who | state |
|---|---|---|
| `dotenv.rs` — parse `.env` (comments, quotes, `export`, BOM/CRLF, invalid UTF-8), `load`, `load_files`; 14 tests | **Copilot worker (claude-sonnet-5.5)** | **done** — reviewed: API as specified, no `unwrap()` outside tests, its four ambiguity calls are documented in the module |
| `interpolate.rs` — `${VAR}` / `${VAR:-fallback}` after parsing, `$$` escape, errors naming file + key; 12 tests | me | done |
| precedence: environment > profile `.env` > shared `.env` > `config.toml` > defaults, through one lookup | me | done |
| `config init` writes `.env` (`0600`, generated token), never overwrites it; config refers to `${ECLIPSE_WEB_AUTH_TOKEN}` | me | done |
| `config show`: the `.env` chain, redaction by key name (not a field list) | me | done |
| docs (`USER.md`, `TECHNICAL.md`, this file) + CHANGELOG | me | done |
| `[cli]` section (`color`, `history_size`, `approval`, `markdown`) and its consumers | me | **done** — each field drives something real: `Style`, the rustyline cap, `allow_all`, the markdown printer |
| `[web]` additions (`session_ttl_hours`, `default_profile`) and their consumers | me | **done** — the cookie and the server-side expiry share one number; `default_profile` is resolved by reloading, so overlay and paths match a `--profile` run |
| `[user]` section | — | belongs with M2 (the user-model file) |

**M1 is done** except the `[user]` section, which lands with M2 because the file it points
at is M2's deliverable. Everything in `[cli]` and `[web]` is read by the code — that was the
rule that kept them out of the starter config until now.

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

**State: done.** Three modules, all pure or narrowly scoped:

- `context_files.rs` — discovery and assembly, no I/O beyond reading. The project walk starts at
  the workspace and goes *up*, collecting `AGENT.md` or `.eclipse/AGENT.md`, stopping after the
  directory that holds `.git` and never above `$HOME`; the list is reversed so the nearest file
  is injected last and gets the last word. Paths are canonicalised before they go in a label.
- `memory.rs` — `MEMORY.md` as `§`-separated entries, with the budget, the `flock` and the
  atomic replace.
- `tools_memory.rs` — the `memory` tool over that file, `add` / `patch` / `remove` / `list`.
  Registered as `allow`: it writes the agent's own file, not the user's data, and every change
  is reported in the transcript. A `deny` in `[tools]` is not needed to keep it quiet — the
  budget is what keeps it honest.

Decisions worth keeping:

- **What a model sees is not what the file stores.** `MEMORY.md` is injected as a bullet list:
  `§` on its own line is a storage detail, and a model reading separators is a model reading
  noise. `USER.md` and `AGENT.md` go in verbatim — they are the user's own prose.
- **Drop cheapest-first, clip the survivor.** Past the total budget, the broadest `AGENT.md` goes
  first, then narrower ones, then `MEMORY.md`, then `USER.md` — and the last file left is clipped
  to fit rather than dropped, because a `USER.md` missing its tail is recoverable and an agent
  that no longer knows who it is talking to is not. Both caps are hard: the truncation marker is
  counted inside them. Every drop and every clip is named in the notes `eclipse context show`
  prints.
- **A missing directory is not an error.** No config directory, no profile directory, no files:
  an empty `Context`, and the prompt is just the configured string.
- **The profile decides where the files live.** The default profile keeps them in the config
  directory; a named profile in `profiles/<name>`. `[user] file` / `memory_file` are resolved
  there unless absolute, which is what M1's `[user]` section was waiting for.
- **Memory has no timestamps.** The file is meant to be read and edited by hand; a memory that
  needs a date carries it in the text.
- **`prune` keeps the newest.** With no timestamps, "oldest" means "earlier in the file", so
  pruning drops from the top until the budget is met — the entry written last is the one in use.

Verified by hand as well as by test: a mock provider recorded the request a real `eclipse run`
sent from a repository with a root and a nested `AGENT.md`, and the system message carried the
global rule, the repo rule, the leaf rule, the user model and the memory, in that order and
labelled; the model then called `memory add`, the file grew, and the tool result came back in
the next request.

One seam was cut early, for M12: the trimmed-turn summary no longer calls the main provider
directly. `Agent::with_aux_provider` is what `summarise()` uses, and it defaults to the main
provider — so today nothing changes, but assigning housekeeping to a cheaper model becomes
config plus a route lookup instead of surgery on the loop. Two tests pin it either way
(`the_summary_is_an_auxiliary_task_and_can_go_to_another_provider`,
`without_an_aux_provider_the_main_one_does_both`).

Left for later, deliberately: skills (`SKILL.md`, M4) on top of this; a `[user]` overlay that
differs per profile *surface* (CLI vs dashboard) — the section is one file today; and a
`MEMORY.md` conflict strategy beyond "last writer wins inside the lock" (no merging, no
provenance).

## M17 — Resume and switch sessions

**Done.** `eclipse -c` reopens the most recently used session for the profile; `/resume` lists
the recent ones in the interface (age, size, id) and switches without a restart; `/new` starts a
fresh session; `sessions show <id> --last N` is the look-before-you-switch.

Decisions:
- **`--continue` is resolved once, in `real_main`,** before dispatch. `run` has its own `-s` and
  the interface reads the global one, so resolving in one place is what stops them disagreeing.
  The first version did not, and `-c run` quietly started a new session instead of continuing —
  which is why the test continues a session and then checks the earlier turn is still in the
  request body.
- **Blocks are rebuilt from records by call id.** The store keeps messages; a call and its
  result are two messages but one block. `blocks_from` does that pairing, marks a call with no
  result as failed-and-interrupted rather than leaving it spinning, and reports a result with no
  call as a visible warning instead of dropping it.
- **An interrupted session is announced.** The runtime has always answered a dangling call with
  `interrupted before the tool finished`; the gap was that nobody was told, so a resumed
  conversation began with the model reading an invented answer as its own. Now the block says
  `✗ … the run was interrupted` and opening the session warns once.

**Not done, deliberately:**
- **Workspace scoping.** "Most recent across two projects is a coin flip" stands: the `sessions`
  table has no `workspace` column, and `--continue` says it is per profile rather than guessing
  from a preview. Adding the column is a small migration, but old rows would have no value, so
  the rule needs deciding (probably: an unknown workspace matches, and the newest matching row
  wins) rather than being bolted on.
- **The dashboard has no session list.** It already has the store; it needs a pane, not a query.
- **`eclipse resume` as a subcommand.** `-c` covers it; a second spelling of the same thing is
  one more thing to keep in step.

## M18 — Update check and `eclipse upgrade`

**Today:** no version source beyond the crate version. `install.sh` builds from a checkout and
there is nothing to upgrade *to* until M6 tags releases, so this is the half of M6 that faces
the user.

Wanted:

- **A marker, so `upgrade` knows what it is upgrading.** `install.sh` writes
  `<state>/install.json`: `channel` (`source` | `release`), `prefix`, `commit`, `installed_at`.
  Without it `upgrade` guesses, and guessing at "did I install from a checkout or a tarball"
  is how a self-updater overwrites the wrong thing.
- **`eclipse upgrade`** for a source install: `git fetch` in the recorded checkout, show what
  is new (`git log --oneline HEAD..origin/main`, capped), refuse on a dirty tree instead of
  clobbering local edits, `git pull --ff-only`, then rebuild and reinstall through
  `install.sh --no-build` semantics. Config and sessions are never touched.
- **`eclipse upgrade --check`**: exit 0 when current, 1 when behind, printing the commits.
  Scriptable, and the only thing a cron job needs.
- **A notice, not a phone-home.** Once a day at most, one unauthenticated `GET` to the public
  repo (or a release tag once they exist), 2 s timeout, cached in the state dir, failures
  silent, never blocking a run. `[update] check = "daily" | "weekly" | "off"`, and the docs say
  plainly that this is the only outbound request the tool makes that is not a model call. A
  sovereign tool that quietly checks in is not sovereign.

Decisions:

- **Release installs need a release channel — written, in M18 state below.** A `release` channel
  upgrade downloads a binary and its checksum from GitHub Releases, verifies, and replaces the
  binary atomically (keeping `.old` for one rollback). It landed after the rest of M18, once M6
  had published tags to download.
- **Never upgrade during a run.** A run holds the binary; replacing it mid-turn is a way to
  lose a session.
- **No silent major-version jumps.** A `release` upgrade that crosses a semver major prints
  what changes and asks, even with `--yes`.

Done when: a source checkout upgrades with one command and reports the commits it took; a
dirty tree is refused with the reason; `--check` exits 1 when behind; a release-channel upgrade
verifies its checksum and can be rolled back by renaming `.old` back.

### M18 state

**Done for the source channel.** Four code areas, in commits: `feat(core)` (`http`, `update`,
`[update]`, `session::held_locks`), `feat(install)` (the marker and `--upgrade`), `feat(cli)`
(`eclipse upgrade`, then the notice). 728 tests, up from 685. Behaviour in `docs/USER.md` →
"Upgrading"; design in `docs/TECHNICAL.md` → "Install marker, upgrade and the update notice".

**Delivered.** The marker (`channel`, `prefix`, `workspace`, `commit`, `installed_at`, plus
`build`); `eclipse upgrade` with the dirty-tree, held-run, no-binary and release refusals, the
capped list with its count, `--dry-run`; `--check` with exits 0/1/2; the notice with its cache,
and `[update]` in `config show` and the starter config; one HTTP GET path shared with `fetch`.

**The `release` channel landed after this list was written.** `eclipse upgrade` on a release
install now asks for the newest tag (`[update] releases`, default
`api.github.com/repos/mmhorda/eclipse/releases/latest`), downloads that tag's tarball and
`SHA256SUMS`, verifies the SHA256, unpacks, requires the unpacked `eclipse --version` to name the
tag it just downloaded, and only then swaps both binaries in by rename, keeping the previous ones
as `<name>.old`. The record is rewritten last, with `version` set. `install.sh` writes `release`
from an unpacked tarball: binaries beside the script and no `Cargo.toml` is what tells it so, and
it reads the tarball's `VERSION` file. A major jump prints the version pair and the release page
and asks; with no TTY it refuses rather than assuming. `--check` asks the release question and
downloads nothing; `--dry-run` asks it and prints the plan.

**Not delivered — and why.**

- **The update notice compares versions now, and the marker records one.** *Closed:* a release
  install's notice says `a newer eclipse is available (v0.3.0, installed 0.2.0)`, comparing
  `tag_name` with the marker's `version`; a source install still compares commits. What is not
  done is the same comparison for a *source* install against tags — it keeps comparing commits,
  because that is what `git pull` takes.
- **Nothing downloads a changelog.** A major prompt names the release page rather than quoting
  the notes: the notes are one more request, and a link is honest about where they are.
- **Windows.** Held-run detection is a unix `flock` probe; elsewhere it reports nothing.
- **A dry run that shows what is new.** It cannot without fetching, which it does not do.
- **A fresh-run guarantee.** The held-run check is a snapshot; a run that starts after it is
  not stopped.

**Decisions to keep.** `upgrade` does *not* use `install.sh --no-build`: that installs the old
`target/` after a pull, so a new `--upgrade` flag builds first (and skips config creation).
`workspace` is recorded rather than derived from the prefix. A stale install (marker commit ≠
HEAD) counts as behind. The notice prints from the previous run's answer and a user-set
`[update] remote` may be a LAN host.

## M3 — Tools schema

**Done.** One description of every tool, and four consumers that cannot disagree about it.

`ToolDescriptor { name, description, parameters, policy, source, advertised }` is built by
`ToolRegistry::descriptors()`; the model request (`specs()`), `eclipse tools list`,
`eclipse tools list --json` and `eclipse tools schema` all derive from it. `source` is
`builtin`, `plugin:<name>` or `skill:<name>` (the last for M4) — and a plugin tool now carries
its directory's name through `plugins::PluginTool`, so the listing can say who to blame.

- **One registry, two callers.** The CLI and the agent both build their registry through
  `runtime::registry_for`, extracted for exactly this reason: a listing assembled by a second
  code path is a listing that will eventually describe a registry the agent does not have.
- **`eclipse tools schema`** prints one JSON Schema (2020-12) document: `$id urn:eclipse:tools`,
  `$defs` holding every registered tool's parameters schema, and `oneOf` with one branch per
  *advertised* tool, pinning `name` with `const` and pointing `arguments` at `$def`
  through a JSON Pointer (escaped, so a plugin cannot break it with a `/` or `~` in a name).
  A denied or disabled tool is in `$defs` and not in `oneOf`: the document says what a client
  may call, and still describes the arguments of what it may not.
- **The keyword vocabulary is closed, in a test.** `check_schema` in `tools.rs` walks the
  emitted document against a fixed keyword list and resolves every `$ref`. This is not a
  general validator and is not meant to be: it catches the failure that actually hurts — a
  typo'd keyword (`requried`, `descrition`) that every model server silently ignores, leaving
  a tool whose arguments are unconstrained. It was checked from outside as well, by a
  throwaway Python checker against the real `tools schema` output: right calls valid, missing
  required field invalid, wrong type invalid, a disabled tool's call invalid, an unknown name
  invalid, an extra property invalid.
- **`[tools] disabled = ["shell"]`** is stronger than `deny` and applies to plugin tools:
  `ToolRegistry::disable` runs once after everything is registered (a plugin tool's name is
  only known once plugins load), the tool leaves `specs()`, and a call that names it is
  refused with "disabled in the config (`[tools] disabled`)" rather than the generic
  "disabled by policy". A name that matches nothing is reported with the list of what does
  exist: a silent typo here is a tool the operator believes is off.

Amended from the plan: `surface` was dropped. It was meant to say which interface may call a
tool, but nothing needs that distinction — the policy already decides what runs, and inventing
a second axis would have given two answers to one question. `advertised` covers the one thing
the listing genuinely has to report.

**Left for later, deliberately:** `[tools] disabled` is a list of names, not a pattern or a
group. The dashboard has no tool view at all today — when it gets one, it should read
`tools list --json` rather than grow a second registry walker. And the hand-written table in
`docs/USER.md` stays: it documents the *default policies*, which the arguments schema does not
carry, while `eclipse tools list` is authoritative for a particular install.

## M3b — Approvals and model selection

**Done.** Three things Max hit within an hour of installing: a y/N prompt for `date`, no way to
say "stop asking about this one", and one model per config with no way to see what the server
serves.

**Approvals are a decision, not a keypress.** `Once` / `Session` / `Deny`, in an arrow-key menu
at a terminal and as `[y/s/N]` through a pipe. The cursor rests on `Deny`, because an accidental
Enter must not run a command. "For this session" is a `SessionAllows` set shared across the
turns of one interface session and checked before any prompt is drawn — verified end to end on
a real PTY: turn 1 shows the menu, turn 2 runs `shell` with no prompt, and both tool results
reach the model. Nothing is written to the config; a new session asks again.

Decisions:
- **Per tool, per session, in memory.** A config write from a keypress is a file edit nobody
  reviewed. If a command should never be asked about, `shell_allowlist` + `shell = "allow"` says
  so in a place you can read, and `docs/USER.md` now says that too.
- **`Deny` is the default cursor position**, not `Allow`. One arrow press for a yes is a cheap
  price for "Enter never runs anything".
- **The TUI modal and the CLI prompt are the same three answers.** Two interfaces with two
  vocabularies is how "why does this feel different" starts.

**A model can be chosen at runtime.** `eclipse models` lists what the endpoint reports and
marks the configured one; `--model NAME` and `/model` (list, `/model 2`, `/model NAME`) switch
for one run or one session without touching the file. The seam is `RunCtx.provider`: resolved
per run from the stored `ProviderConfig` plus an override, which is the slot M12's route table
will fill. `Agent::set_model` builds the provider once to fail fast on a name the server will
not take.

**An opening pane.** `eclipse` now opens on a drawn wordmark, the version, the model, the
endpoint, the workspace and the tools it is actually offered, grouped by source. Cheap because
the transcript is a view: `Block` never becomes a message, so nothing on the wire changed.

(Written when M3b closed, before M4 and M7.) What it deliberately did *not* have then was a skills
section and an MCP section, because there were no skills and no MCP client yet — a banner that lists
features as if they were there is a lie on the first screen. Both slotted in without rework, as
predicted: the pane now takes `skills: skills_found.by_source()`, and an MCP server's tools list
under `plugin:mcp:<name>` with every other plugin tool. `ToolSource::Skill(name)` is still unused,
because a skill is Markdown the model reads rather than code Eclipse runs.

The cost was in the layout, as expected: the wordmark cannot be a literal (it wraps at 70
columns), and values the program does not control — an endpoint, a workspace path — have to be
trimmed against the frame width or they draw past the edge. `fitting()` does both, and a test
sweeps widths 20 to 140.

**`/model` is flat because the config is flat.** Max asked for `/model` to list providers first
and then that provider's models. It cannot yet, and the reason is not the picker: `Config` has one
`provider: ProviderConfig`, so there is exactly one endpoint to ask. Two levels need a
`[providers.<name>]` table with a per-provider `model`, a default, and fallbacks — that is M12,
which the run-time seam (`RunCtx.provider`) was built for. When M12 lands, `/model` becomes one
list of *(provider, model)* pairs navigated in two steps, not two separate features. Recorded
here so the config lands in a shape the picker can read rather than being retrofitted later.

**Left for M17, deliberately:** a session does not record which model answered it, so a
resumed session runs the configured model. Recording it is a schema column and a migration —
worth doing with the rest of the session work rather than bolted on here. The dashboard has no
model picker either; when it gets one it should call the same `Agent::list_models`.

## M4 — Skills (`SKILL.md`)

**State: done.** What landed, and what was decided, is under "M4 state" below the plan.

**Today (before M4):** nothing. The model had tools, no procedures.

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

## M4 state — what landed

**State: done.**

**What landed:**

- `skills.rs`: a hand-written frontmatter parser (no YAML crate; the registry cache has none and
  the build is offline), discovery across the four roots, shadowing by `name`, and the budgeted
  index. Plain and quoted scalars, flow and block sequences, block scalars, trailing comments,
  empty values, CRLF and a BOM are accepted. Unknown keys and nested blocks such as Hermes's
  `metadata.hermes` are ignored. A verbatim Hermes skill
  (`crates/eclipse-core/tests/fixtures/hermes-skill/SKILL.md`) loads with no edits.
- Errors are reported, never ignored: missing `name`, an unterminated fence, an empty body,
  invalid UTF-8, a `SKILL.md` that is a directory, a malformed value under a known key (the
  line is named). A broken skill is listed as broken with the reason and is not in the prompt.
- `[skills] index_budget_chars` (default 4000). The index is the last layer of the system
  prompt, after `MEMORY.md`; `eclipse context show` prints it with chars and bytes per layer
  and the drop notes.
- `skill_view` (`allow`) and `skill_manage` (`ask`: `create`, `patch`, `write_file`), both in
  `runtime::registry_for` so the CLI listing and the agent cannot disagree.
- `eclipse skills list [--json] | view <name> | validate`; `validate` exits non-zero and names
  each broken skill. The opening pane has a `skills` group by source.

**Decisions worth keeping:**

- **A broken skill never shadows a working one.** Otherwise a typo in a profile's copy would
  hide the shared one without any sign in the prompt. The report still lists it and says so.
- **The budget covers the whole injected text, preamble included**, and entries are dropped from
  the end of the order workspace, profile, plugin, shared, then by name. The drop note names
  every dropped skill. `index_budget_chars = 0` means no cap. The index is not counted against
  `context_files_budget_chars`; it has its own number.
- **The plan's "newest-usage-last" is not implemented.** Nothing records skill usage, and
  inventing a counter for one ordering rule would be a second store. The order is by closeness
  to the user instead, and the note says what went.
- **No `dirs` or `enabled` in `[skills]`.** Nothing would read them. No `ECLIPSE_SKILLS_*`
  environment override either: `[agent]`, `[user]` and the other sections have none, and
  `apply_env` only handles provider keys.
- **The prompt index is a snapshot taken when the agent is built; the tools rediscover on every
  call.** A skill the agent creates is visible to `skill_view` at once and to the prompt on the
  next run.
- **`create` writes the profile's skills directory when a profile is active**, the shared one
  otherwise, and refuses any existing name, broken or not. `patch` needs `old` to match
  exactly once and refuses an edit that would leave `SKILL.md` unparseable or rename the skill.
  `write_file` is limited to `references/`, `scripts/` and `templates/`, and will not write
  through a symlink. Plugin skills are read-only.
- **`requires` is informational.** It adds a note to the index line; nothing checks that the
  named tools exist or are enabled.
- Category folders (`skills/<category>/<name>/SKILL.md`, as Hermes lays them out) are walked to
  depth 3; hidden directories are skipped.
- `ToolSource::Skill(name)` stays **unused**. M3 added the variant for the listing, and M4 has
  no honest user for it: a skill is a procedure for the model, not a tool provider, and
  registering a fake tool per skill would only put noise in `eclipse tools list`.

**The deviation from the plan, and why:** the plan's done-when says a skill's `scripts/x.sh`
runs through the `script` tool with the skill's directory as cwd. There is no `script` tool;
that is M5 and M4 does not build it. Instead the existing `shell` tool takes an optional
`cwd`, accepted only when it resolves (symlinks followed) inside the workspace or inside the
directory of a valid discovered skill. Anything else is refused, naming the path, where it
resolved to and why. It is not a sandbox — the command can still `cd` elsewhere — it is what
lets a skill's `bash scripts/backup.sh` behave as written. M5's `script` tool replaces this
stand-in for scripts the agent writes.

**Done when** (each a test by name; see the coverage map in `TECHNICAL.md`): a real Hermes
skill loads unmodified; shadowing names the winner; the budget drops entries with a visible
note; a broken skill is reported and kept out of the index; a linked file is readable and
`../` is refused; `skill_manage create` refuses an existing name; `skills validate` exits
non-zero.

**Left for later, deliberately:** the `script` tool (M5); skill-provided tools and any use of
`ToolSource::Skill`; usage-based dropping from the index; a `dirs` list for extra roots;
editing plugin-shipped skills; enforcing `requires`; and showing a skill's `version` or `tags`
anywhere but `skills view`.

## M5 state — what landed

**State: done.**

**What landed:**

- `Config::scripts_dir(env)` and `[tools] script` (`ask`). The directory is `scripts/` under
  `context_dir`, so it is the profile's when a profile is in effect and the shared one
  otherwise, and it is always absolute.
- `tools_script.rs`: the `script` tool (`list`, or run by name with `args`), the refusal table,
  the listing, and the environment a script gets. `shell` and `script` share one
  `run_to_completion` (timeout with a process-group kill, output cap, drop kills the group), so
  they cannot drift apart. `ToolRegistry::from_config_full` takes the scripts directory;
  `registry_for` passes it.
- `shell`: scripts directory first on `PATH` and `ECLIPSE_SCRIPTS_DIR`; `cwd` accepts it.
  Plugin tool and hook processes get `ECLIPSE_SCRIPTS_DIR` (`Plugins::with_scripts_dir`).
- `write_file`: the scripts directory is a second allowed root, confined against its own
  canonical form; every other path is refused with both roots named.
- `eclipse scripts list [--json] | run <name> [args...] | cat <name>`.
- Docs: USER (a Scripts section), TECHNICAL (module rows, storage layout, tool environment,
  build-once description, coverage map), CHANGELOG.

**Decisions worth keeping (the plan was ambiguous, or silent, on each):**

- **`list` needs no approval, decided once.** `Tool::needs_approval(&self, args) -> bool`
  (default `true`) is consulted by `ToolRegistry::dispatch_call` when the policy is `ask`;
  `ScriptTool` answers `false` for exactly the calls that parse as `{"list": true}`. A
  call that does not parse needs approval, so a malformed call can never skip the prompt.
  `deny` and `disabled` still block listing: they never ask anything. There is no second
  tool and no second code path.
- **`list` refuses `args` as well as `name`.** The plan only names `name`; `args` with no
  `name` has no meaning either, and silently dropping it is the guess the plan says not to
  make.
- **`null` is an absent argument; any other wrong type is `InvalidArgs`**, naming the argument
  (and `args[i]` for an element). This is M4's lesson, applied.
- **The plan says `PATH` of `shell` *and plugin tools*; the task says only `shell`, and
  `ECLIPSE_SCRIPTS_DIR` for plugins.** Plugins get the variable and no `PATH` change. A plugin
  runs a command it trusts, and putting an agent-writable directory ahead of the system on its
  `PATH` would let a script named `git` replace the `git` a plugin meant to run.
- **With `shell_allowlist` set, the scripts directory is not put on `shell`'s `PATH`**, only in
  `ECLIPSE_SCRIPTS_DIR`. The allowlist resolves its program through `PATH`, so otherwise a
  script named after an allowed program would run in its place and the allowlist would be
  decoration. The allowlist still constrains `shell` only; `script` has its own policy.
- **`write_file` does not set the executable bit.** It would be one more thing the approval
  prompt does not show. The agent runs `chmod +x` through `shell`; the descriptions of
  `write_file` and `script` say so, and a script that is not executable is refused with
  `chmod +x` in the reason and is flagged (not hidden) in `list`.
- **A file with no `#!` line** is refused by the kernel (`ENOEXEC`); the tool says what to add
  rather than printing `Exec format error`. Eclipse does not guess an interpreter.
- **Scripts are flat.** A name has no separator, so the directory has no subdirectories as far
  as the tool is concerned; `list` shows regular files only, and skips dotfiles (editor swap
  files, `.DS_Store`).
- **A description is the first `#` line after an optional shebang; empty `#` lines are
  skipped** and the result is cut at 200 characters. Only the first 4 KiB of each file is
  read, and a listing is capped at 200 scripts with "N more not shown". A symlink that leaves
  the directory is listed, flagged, and never read, so `list` cannot be used to read a file
  elsewhere.
- **The tool description is built once, when the registry is created.** `Tool::description`
  cannot be computed per call. It names up to 20 scripts; `{"list": true}` is the
  authoritative answer if the directory changed during the run, and the description says so.
- **`eclipse scripts run` has no timeout and inherits stdio.** The timeout limits an agent; a
  person can press Ctrl-C, and a pipeline needs the script's real stdin and stdout. It exits
  with the script's code (`128+n` for a signal). A refusal goes to stderr and exits `126`, so
  it cannot be confused with a script that returned `1`.
- **`eclipse scripts cat` reads at most 1 MiB** (the M4 rule: bound any read of a file the
  agent wrote) and works on a file that is not executable.
- The script's `$0` is its canonical path, so what was checked is what runs.
- `--config <file>` does not move the scripts directory: it follows `context_dir`, like the
  other per-profile directories, which derives from `XDG_CONFIG_HOME` / `HOME`.

**Done when** (each a test by name; see the coverage map): a live run writes a script and a
second run calls it by name (`a_run_writes_a_script_and_a_later_run_calls_it_by_name`);
traversal, an absolute path, a missing file and a non-executable file are each refused with a
reason; a script that overruns `shell_timeout_secs` is killed along with a child it started;
`PATH` and `ECLIPSE_SCRIPTS_DIR` reach `shell` and `ECLIPSE_SCRIPTS_DIR` reaches a plugin
process; `write_file` refuses a path outside both roots, naming both.

**Left for later, deliberately:** `read_file` into the scripts directory (the agent can
`shell cat` it, and `eclipse scripts cat` is for people); subdirectories; a `PATH` change for
plugins; a timeout on `eclipse scripts run`; setting the executable bit from `write_file`;
interpreter guessing for a file with no shebang; per-script policy (every script is `ask`
together, or none); a `scripts` allowance for tools other than `write_file`; and Windows
(executability is a Unix mode check, and the process-group kill is Unix only).

## M5 — `scripts/`: workflows the agent writes — DONE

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

- ~~**Session picker in the TUI**~~ — **done twice over**: `/resume` shipped the list, and the
  filter followed (every printable key narrows by case-insensitive subsequence over title,
  preview and id; arrows move; `esc` clears then closes; the title counts `3 of 12 stored`).
  The store answers the query, as predicted; only the filter was missing.
- ~~**Search in the dashboard**~~ — **done**: `GET /api/search?q=` over `store.search`, rendered
  as `session · #n role · the snippet` rows under a find box, with a debounced query, a
  newest-answer-wins sequence number, and the session list restored from a DOM clone (no markup
  is ever rebuilt from data).
- ~~**Model picker in the dashboard**~~ — **done** (`## M5.6`): the header label is a button, the
  list is the endpoint's own, a pick is a runtime choice for the next turn, and the list offers
  the way back when a pick is in force.

The plan below is kept for the record.



*(As it was before M5.4.)* A session was one `.jsonl` file plus sidecars (`<id>.memory.json`, plus
renames kept in a header record), and `list`/`prune` walked the directory. That is simple and greppable,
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

## M5.5 — Dashboard parity for the CLI readout — DONE

The CLI shows context fill, cache hits, prefill/decode and tokens/s; the dashboard receives
the same numbers as an SSE `stats` event but renders none of them. Small job: a footer bar in
`index.html` (context used/budget, cache share, t/s) fed by that event, using the same
vocabulary and the same rule — an unreported field is `--`, never a zero.

Done when: a run in the browser shows the same numbers a terminal would, and a silent server
shows `--` in both.

### M5.5 state — what shipped

The event already existed; what was missing was the bar — and the bar found two numbers that were
not what a terminal would have shown.

The page now has `#stats` between the log and the message box, filled by `statsLine()`: `ctx
30.0K/279K · first 1.5s · wall 2.9s · ↑48 t/s · ⚡19.0K (63%)`. `tokens()` and `duration()` are
ports of the CLI's `short_tokens`/`short_duration`, so `1m35s` and `30.0K` read the same in both
surfaces, and every field falls back to `--` — including `latency_ms == 0`, which is what a
provider that reports nothing leaves behind. Two Rust tests pin it: one drives a streaming
provider that reports llama.cpp-shaped timings and asserts the parsed `stats` payload field by
field; the other drives a silent one and asserts the payload carries `null`, not `0`, and that
the page has the fallback.

What the bar exposed, and what changed with it:

- **`TurnStats.budget_tokens` was the config field, not the rail.** It carried
  `provider.context_budget_tokens` verbatim, so a session governed by `compact_at` of the window
  reported `0` — "no budget" to any reader, while the loop was in fact watching a rail. The CLI hid
  this by recording the budget it had resolved at startup and ignoring a 0 from the event
  (`Status::record_with_context`). The event now carries `Agent::context_budget()`, the number the
  request was actually planned against, and the CLI's guard stays as a no-op.
- **The dashboard never asked the endpoint for the model's window.** `eclipse-web` built its agent
  and started serving, so with only `[context] compact_at` configured the browser process had
  *no* budget at all: nothing to draw, and — worse — nothing for compaction to trigger on, while
  the same conversation in the terminal would have been compacted at 85% of a probed 328K. The
  probe moved into core (`Agent::probe_advertised_window`) and both front ends call it once at
  startup, capped at 2 s and best effort.
- **`ctx` prefers the server's own prompt count**, falling back to the chars/4 estimate only when
  the server said nothing — the CLI's `line()` rule. Before that the bar read `ctx 51` where the
  terminal read `3.9K`, because the estimate does not include the tokenizer, the chat template or
  the tool schemas.

Not done, deliberately:

- **The bar has no meter.** The CLI draws context fill as 12 columns with the compaction threshold
  marked; the dashboard prints text. A meter is a second implementation of the same judgement.
- **The denominator is the rail, not the window.** The CLI draws `used/window` and marks the rail
  inside it (328K, marked at 85%); the browser has no meter to put a mark in, so it prints
  `used/budget` — the number compaction actually watches. Adding `window_tokens` to the event is
  what closing that would take.

## M5.6 — The dashboard picks a model — DONE

The last M5.4 leftover. The terminal could list and switch models (`/model`); the browser could
only read the name the process started with, printed as a static `model: …` in the header. That is
the one place the two surfaces disagreed about what the next turn would cost, and with a
327K-window model the cost is not cosmetic.

Done when: a click in the page switches the model an actual run uses, the header follows, and the
config file is untouched.

### M5.6 state — what shipped

`GET /api/models` answers `{model, configured, models}`, the list coming from the provider's own
`GET <base_url>/models`; `POST /api/model` applies `Agent::set_model` for the next run and
`{"model": null}` goes back to the configured name. The header's label became a button: click it
and the endpoint's models appear in the sidebar with the current one marked, plus
`back to <name> (what the config names)` whenever a runtime choice is in force. Esc, a click
outside, or a second click closes it; a slow answer for an older open is dropped by a sequence
number, the way the find box already worked. Rows are built with `textContent` — a model id is
endpoint-written text.

A pick also re-probes the endpoint for that model's window in the background (2 s bound), because
the rail belongs to the model, not to the process: the same thing `/model` does in the
interface. Without it a switch from a 131K model to a 327K one would keep compacting at 85% of
131K, and a switch the other way would plan a request larger than the endpoint accepts.

Verified live against the six models `:18011` serves, through the containerised browser and the
header-rewriting proxy: the list rendered, a pick moved the header and the status line, a turn on
the picked model answered, a body naming a model the endpoint does not serve failed with the
endpoint's own `model 'no-such-model' not found` (so the choice is on the wire, not only on
screen), and `back to …` restored the configured model and a working turn. Seven tests pin the
rest, including the null-versus-absent body and the 502 for an unreachable endpoint.

Not done, deliberately:

- **Routes.** With a chain configured the page still shows only the selected route's models; there
  is no way to choose the provider first, which `/model` does in the interface. A dashboard with a
  route chain is not a thing anyone has asked for.
- **The choice is not saved.** It lives in the `eclipse-web` process, like `/model`, and a restart
  goes back to the config. Writing it to the file would make one click a standing change to every
  surface.
- **A pick is not marked in the session.** The store records no model per message, so a reloaded
  transcript cannot say which model answered which turn. `/model` has the same blind spot.

## M6 — Install, versioning, releases

**Done so far: the layout, which had to come first.** An install now puts everything in one
directory, `$ECLIPSE_HOME` (default `~/.eclipse`): `bin/`, `config.toml`, `.env`, `memory/`
(`AGENT.md`, `USER.md`, `MEMORY.md`), `skills/`, `plugins/`, `profiles/<name>/`, `workspace/`,
`state/` (sessions, history, `install.json`). `install.sh` installs into `<root>/bin` and
symlinks `~/.local/bin/eclipse` there. This had to land before the first tag: after a release it
is a breaking change with a migration burden for every install, and before one it is a `mv`.
`migrate.rs` does the `mv` — automatically on the first command, with `--dry-run` to preview —
so the one existing install is the only one that will ever need it.

Two decisions worth keeping: XDG is not consulted at all (two roots is the thing this fixes, and
honouring it "sometimes" would be worse), and the checkout stays where the user put it, recorded
in `install.json` rather than copied into the root — a working tree with `target/` is 2GB and
belongs where it is edited.

**Still to do:** the cron timer from M21's `cronjob_manage` belongs here too — `install.sh` is
what would install the systemd user timer.

**Landed:** `install.sh` (build release, install into `--prefix`, default `$ECLIPSE_HOME` or
`~/.eclipse`, write config if absent, print the PATH line; `--uninstall` keeps config/state,
`--purge` removes them, `--dry-run`, `--force`, `--no-build`, `--upgrade`), verified by hand on
a clean `$HOME`: install → `eclipse --version`, a second install leaving an edited
`config.toml` byte-identical, `--uninstall` removing the binaries and the symlinks while the
sessions survive, `--uninstall --purge --force` removing the directory. It refuses before
building when `cargo` is missing or has no toolchain to run, rather than forwarding rustup's
error. `.github/workflows/release.yml` builds on a `v*` tag and refuses a tag that disagrees
with `Cargo.toml`, runs the suite first, and attaches the tarball, `SHA256SUMS` and the
CHANGELOG section as the notes. `CHANGELOG.md` carries one `0.1.0` section (nothing in it was
ever released) and `v0.1.0` is tagged.

**The release exists:** `v0.1.0` is tagged and published with
`eclipse-v0.1.0-x86_64-unknown-linux-gnu.tar.gz` and `SHA256SUMS`; the tarball was downloaded
again, checksum-verified, unpacked and run (`eclipse 0.1.0`). Two bugs only a real run finds,
both now fixed in the workflow: `sha256sum -- *` matched the staging directory as well as the
tarball, and `ubuntu-latest` had glibc 2.43 — newer than Debian 13's 2.41 — so the first
published binary could not start on the machine it was built for. The release now builds on
`ubuntu-22.04` (a 2.35 floor) and packaging reads the newest `GLIBC_` symbol in the binary and
fails if it rises above that floor. The download needs GLIBC 2.34 as published.

**Public since this release:** `github.com/mmhorda/eclipse` is public, so an anonymous
`git clone` works (checked) and the release page and API answer without a token. M18's
`[update]` check therefore has something real to read — untested on a released install,
because no machine has one yet.

**Landed — scheduled prompts.** `eclipse cron add|list|run|logs|remove|install-timer|
remove-timer`, jobs in `cron/jobs.toml` (append and single-block cut, so hand edits survive),
`cronjob_manage` for the agent (policy `ask`, and it cannot run a job — that is the tick's
authority, where there is a lock and a log), schedules in local time via `libc` with a pure-Rust
civil-date conversion, a tick lock that is taken over after thirty minutes, and runs written to
`cron/runs/<job>/<ms>.md`. `install.sh --with-timer` installs the systemd user timer.
Exercised end to end against a live server: add → tick → real reply → delivered file → state →
`logs`, and a failing run (wrong model id) that wrote the error, recorded `failed` and exited 1.

Two bugs the live runs found and the tests did not: `saturating_sub` clamps at the type's bounds
rather than at zero, so a lock file written a few milliseconds ahead of our clock read as 584
years old and every tick took it over; and the run-log header printed "in 0s" where a timestamp
belonged.

**Still to do:** `session` continuity for a job (resume a named session between runs, so a
recurring prompt accumulates context instead of starting cold each time), and per-job `[agent]
max_iterations`. Neither is in the file format yet. macOS and Windows
binaries, and `[update]`'s release-channel check, follow the repository going public. Deferred:
distro packaging.

Done when: a clean machine can `git clone` → `./install.sh` → `eclipse --version`; uninstall
leaves nothing behind but config; a tag produces a release with binaries.

## M16 — First run: `eclipse setup`

**Today (before this):** `install.sh` installed two binaries and `eclipse config init` wrote
a starter config with `base_url = ""`. Typing `eclipse` then failed with *"provider.base_url
is not set … run `eclipse config init`"* — advice that leads back to the same empty file. The
real first five minutes were: run init, open an editor, paste a URL and a model, run again.
The TUI was there and working; it was just locked behind a hand-edited TOML.

**Wanted:** the door. `eclipse setup` asks for the six things a working install needs and
writes them; bare `eclipse` on an install with no provider offers the same, then continues
into the interface.

Design decisions to hold:

- **A wizard, not a form.** Line prompts on stdout, answers on stdin, every question with a
  default that is the current value — so the second run is "change one thing". No TUI for
  this: it has to work over ssh on a 40-column terminal and in a test with piped stdin.
- **Write only what was asked.** `config::toml_set_string` replaces one line inside one
  section (or un-comments a template line, or adds the key). Comments, ordering and every
  line the wizard never mentioned survive. `config init` still exists and still writes the
  whole starter.
- **Secrets go to `.env`, never the config.** The key is written as `ECLIPSE_API_KEY=` in
  `.env` (`0600`) and the config only names the variable (`api_key_env`), so the config
  stays paste-into-a-bug-report safe. The key is never echoed back.
- **Prove it before writing.** The edited text is parsed as a `Config` and read back
  (`base_url`/`model` must equal what was asked) *before* the file is replaced; a wizard that
  can leave an unloadable config behind is worse than no wizard.
- **The server is asked, not assumed.** `GET {base_url}/models` (4 s) lists what is served so
  the model is a number, and a server that does not answer is reported but never blocks the
  write — a server you have not started yet is not a reason to refuse to save.
- **The dashboard answer cannot break the config.** The starter refers to
  `${ECLIPSE_WEB_AUTH_TOKEN}`, so the token is written either way; "no" only means the wizard
  does not set it up or point at it. (Found by a test, not by reasoning: declining it
  produced a config that failed to load.)
- **No input, no file.** EOF at any question cancels and writes nothing.

Done when: a fresh install reaches a working `eclipse` with no hand-editing, a second run
changes one answer and keeps everything else, and the config the wizard writes is the config
the program runs with.

**State: done.** `eclipse-cli/src/setup.rs` (the questions, the presets, the `.env` writes),
`config::toml_value` / `toml_set_string` / `parse_text` / `save_config_text` /
`save_dotenv_var` / `dotenv_var` and `provider::list_models` in core, `eclipse setup` in the
CLI, and the first-run question in the no-subcommand path. Four integration tests drive the
real binary with piped answers against a local server: setup→run, setup twice (token and
untouched lines survive), bare `eclipse` with no stdin (fails fast, writes nothing), and the
first-run question setting everything up in one go. Verified by hand as well: after `setup`,
bare `eclipse` in a real pty draws the interface with the model the wizard picked.

Left for later, deliberately: a `setup` that writes a **profile** overlay (`--profile work`)
rather than the main config — it needs M2's `[user]` file to decide what a profile means;
prompting for `context_budget_tokens`/`temperature` (both have honest defaults and are better
edited once you have used it); and a `setup --check` that re-tests the server without asking
anything.

## M7 — MCP as a plugin kind — DONE

*(The brief as written, when `kind = "mcp"` still parsed and was rejected with a reason. What
landed is under `### M7 state`.)* Implement it as a stdio
JSON-RPC client: `initialize` → `tools/list` → register each remote tool as a `Tool` whose
`call` sends `tools/call`; server lifecycle tied to the agent process, one connection per
plugin, crash restarts on next call. Config in the manifest: `command`, `args`, `env`,
`policy` per tool (default `ask`), `timeout_secs`. Out of scope: MCP resources, prompts,
sampling, HTTP transport.

Done when: a real MCP server (e.g. `mcp-server-filesystem`) is usable through a manifest, its
tools appear in `eclipse tools schema` with `source = "plugin:mcp:<name>"`, and a dead server
produces a tool error, not a hang.

### M7 state — what shipped

**Done.** `crates/eclipse-core/src/mcp.rs`: `initialize` → `tools/list` (following `nextCursor`) →
`tools/call`, over newline-delimited JSON-RPC on stdio. `[[mcp]]` in a plugin manifest declares one
server (`command`, `args`, `env`, `cwd`, `timeout_secs`, `policy`, per-tool `policies`, `prefix`,
`override`, `disabled`); every tool it lists is registered with `source = plugin:mcp:<name>`, the
server's `inputSchema` passed through, and the same policy/approval/hook/`disabled` funnel as any
other tool. Verified against the reference `@modelcontextprotocol/server-filesystem`: 12 of its 14
tools registered (`read_file` and `write_file` refused for colliding with built-ins), and a live
`inkling-2-mini` run called `list_directory` and answered from its output.

**Design notes worth keeping:** the connection is published only after the handshake (the first
draft deadlocked re-entering the mutex it was spawned under); a timeout kills the child because a
blocking read cannot be interrupted, and the next call starts a fresh server (that *is* the crash
restart — no supervisor); calls are serialised per server because one stdio pipe cannot answer two
questions; `Plugins` caches started servers so the warning path and `Agent::from_config` do not
start two.

**Not done, by design:** MCP resources, prompts, sampling and roots; the HTTP/SSE transport; tool
`list_changed` notifications (a server that adds a tool at runtime needs a restart to be noticed);
and no per-server `max_output_bytes` (the registry's cap applies, as for every tool).

**~~Follow-up worth doing~~ — half done:** `--no-mcp` and `[plugins] mcp_timeout_secs` are in
(the flag is a `#[serde(skip)]` field on the config, set once in `load_config`, because
`Agent::from_config` is the door every front end uses; `McpSettings(None)` makes `mcp_tools` return
before it spawns anything, and a test asserts the process really is not started by watching for a
file a canary server would have touched). Still open: a startup line saying which servers started
and how long they took — the first `npx` call can take seconds the readout does not explain.

## M8 — Hardening leftovers — CLOSED in 0.4.1

**Where this stands:** closed. The three work items were done earlier (`config check`, the
`ETXTBSY` retry, cancellation reach); the four *stance* entries are decisions 15–18 below; and the
one thing this section called the biggest remaining gap — **no shell isolation** — landed in 0.4.0
and was corrected in 0.4.1. Nothing here is open, and `docs/USER.md` says what a person sees. The
history below is kept because the reasoning is why the shape is what it is.

**Cancellation reach — what was actually fixed.** The run's *state* was always right; the work was
not. Now: the model request is dropped and the socket closed (`cancel_reach.rs` watches a server see
end-of-file, which is the only half a client owns); a `shell` child's whole descendant tree is
signalled, so a `setsid` grandchild no longer escapes the group kill — the first attempt looked
right and did nothing, because `Running`'s `child` field is `kill_on_drop` and dropped *before* the
guard that does the walking, reparenting the escapee to init; a `delegate` child is run with the
parent's flag, so a cancelled parent stops the subagent instead of leaving it calling the model for
minutes; and an MCP call stops waiting within 100 ms and stops its server. What is left, honestly:
a double-forked daemon reparented to init needs cgroups, and a backend that ignores a closed socket
is not something a client can stop.

- **Shell sandbox:** none, and this is the biggest remaining gap. `shell` has a timeout, an output
  cap, a process-group kill and an optional allowlist; the kill now also walks `/proc` for
  descendants, so a child that leaves the process group no longer survives *as long as it is still
  a child of something we can see*. What is missing is isolation itself — filesystem, network, and a
  daemon that double-forks and is reparented to init. Options: cgroup, or a `bubblewrap`/`firejail`
  wrapper when present, or document it as trusted-local-only (current stance).
- ~~**Cancellation reach:**~~ **done** — see the note above. What remains is the part no client can
  fix (a backend that ignores a closed socket) and the part that needs cgroups (a daemon reparented
  to init), both stated in `USER.md` under Ctrl-C rather than left to be discovered.
- **Dashboard scope:** loopback only, single token, no TLS, no multi-user. Binding elsewhere
  needs all three.
- **Providers:** OpenAI-compatible only. Native Anthropic/Gemini APIs need a provider trait
  extension, not a hack in the request body.
- **Channels:** CLI and web only; no chat-bot/email gateways.
- **Plugin runtime:** command-only. No WASM, no embedded scripting, no signing/registry.
- ~~**Unknown config keys are ignored.**~~ **Done — `eclipse config check`**, warning-first as
  planned. The schema comes from the loaded config serialised back to TOML, so there is no second
  list of key names to keep in step: a key no struct holds is dropped by that round trip and shows
  up as the difference. Reads the base file *and* the profile overlay, names the table and the key,
  and points at the table that does read it (`api_key` under `[web]` says `[provider]`) — the M1
  accident, answered directly. `--strict` for an exit code, `--json` for a script. Two blind spots
  are deliberate and documented: a key set to nothing at all, and `[hooks.<name>]` (which validates
  its own keys). The load is unchanged — still tolerant, because an overlay may carry a key this
  build does not know.
- ~~**Two tests flake under parallel load.**~~ **Half done, half already true.** The script test
  now retries on `Text file busy` (`call_retrying`: another thread's `fork` inherits the
  open-for-write fd, so `ETXTBSY` is the test binary racing itself, not the tool). The CLI flake was
  the *port*, and every stub in `cli.rs` already binds `127.0.0.1:0` and reads the address back —
  `serve_one_reply` does it before the stub thread starts, so the prescription here had already been
  applied. Neither reproduces in isolation (40 runs of the script test, 25 of the CLI one, 0 hits),
  which is why the retry is a hardening rather than a reproduced fix: the failure needs load from
  the rest of the suite, and it costs a re-run of a four-minute gate when it lands.

## M9 — Hook surface and per-turn request patch

**Today:** the loop in `runtime.rs` has exactly two extension points, and both are around
*tools*: plugin `before_tool`/`after_tool`, running as separate processes. Anything else —
redact a result, retry a truncated turn, steer a model choice, audit a run — is a code edit
in `runtime.rs`. Rig's lesson is that this is one trait, not one feature per policy.

**Wanted:** an in-process event surface inside the loop, plus the ability to change one
turn's request without changing the agent.

```rust
// eclipse-core/src/hooks.rs
pub enum AgentEvent2 { /* internal, distinct from the CLI-facing AgentEvent */ }

pub trait LoopHook: Send + Sync {
    async fn on_run_start(&self, ctx: &HookCtx, ev: RunStart<'_>) -> RunStartAction { .. }
    async fn on_completion_call(&self, ctx: &HookCtx, ev: CallEvent<'_>) -> CallAction { .. }
    async fn on_model_turn_finished(&self, ctx: &HookCtx, ev: Turn<'_>) -> TurnAction { .. }
    async fn on_dispatch(&self, ctx: &HookCtx, ev: Dispatch<'_>) -> DispatchAction { .. }
    async fn on_outcome(&self, ctx: &HookCtx, ev: Outcome<'_>) -> OutcomeAction { .. }
    async fn on_run_settled(&self, ctx: &HookCtx, ev: Settled<'_>) { .. }
}
```

Note the naming hazard: `AgentEvent` already means "what the CLI/TUI/dashboard renders".
The hook type must be a different name and a different module, or every reader of the
runtime will conflate progress notifications with control flow.

Design decisions to hold:

- **Actions, not booleans.** Every method returns an action enum with a `proceed` default, so
  adding an event does not break existing hooks and a hook that returns nothing never
  changes behaviour.
- **`RequestPatch` per turn:** `preamble`, `temperature`, `max_tokens`, `tool_choice`,
  `active_tools` (an allow-list of advertised tools), `extra_params` (shallow merge),
  `documents` (extra context messages), `history` (replacement). Patches are not sticky —
  the event fires on every turn, and the docs must say so loudly, because a patch that sets
  `tool_choice: required` every turn is an infinite-loop generator.
- **`on_model_turn_finished` can `repeat()` or `retry_with_feedback(text)`** — this is how
  "the model answered with an unfinished tool call" or "it ran out of output tokens" gets
  fixed without a second request from the CLI.
- **Order and composition:** hooks run in registration order; patches merge, rewrites chain,
  `stop` ends the chain. `stop` maps to `Error::Cancelled` with the history so far.
- **Hooks are awaited inline**, so they must stay cheap; a hook that shells out needs to be
  a plugin, not a hook. Document it next to the trait.
- **Plugins keep their process boundary.** M9 does not let a hook do I/O; that stays the
  plugin protocol's job. If a policy is worth sharing, it is worth a plugin.
- **Invalid tool calls:** we are already more tolerant than rig (unknown tool and malformed
  arguments become tool errors the model reads, never a failed run). Keep that, and add the
  two things we lack: `repair(name)` in a hook, and `max_consecutive_malformed_tool_calls`
  so a model stuck in a JSON loop fails loudly instead of spinning to `max_iterations`.

Done when: a hook can rewrite a tool result before the model sees it, patch the first turn's
`tool_choice` only, force a retry with feedback on a truncated turn, and stop a run — each
covered by a test named as a sentence, and `runtime.rs`'s own policy code reduced to the
hooks it ships with.

**State.** The surface is in: `hooks.rs` (trait, six points, action enums, `RequestPatch`,
ordered composition) and the loop wired to all six, with `Error::Stopped` for a hook's stop
and `chat_stream_patched` on the provider trait. The four done-when behaviours each have a
test named as the sentence they prove, plus one for ordering-and-chaining, one proving an
agent with no hooks is unchanged, one for the malformed-call guard, and one proving a
provider without patch support refuses rather than drops.

On "policy reduced to the hooks it ships with": the loop **ships no hooks**, on purpose.
What is left in `runtime.rs` — cancellation, the iteration cap, dangling-call repair, the
malformed-call guard — is guarantee, not policy, and a hook must not be able to break it.
Everything the study listed as extensible is now reachable from outside; nothing that keeps
the loop honest is.

Left for M9b, and deliberately not faked (reachability has since landed, see `## M9b state`; the other two are still blocked):
- **Reachability.** No `[hooks]` config and no CLI surface yet, so the only users are
  embedders (the dashboard, tests). A `[hooks]` table naming shipped hooks — redact-secrets
  is the obvious first one — is the next step, and it needs a settings story first.
- ~~**`documents` / `history` in `RequestPatch`.**~~ Landed since: `documents` are spliced in
  after the system block, `history` replaces the conversation after the system prompt. Both are
  this turn only.
- ~~**`repair(name, args)` on a malformed call.**~~ Landed since: `DispatchAction::Repair`
  rewrites the call before it runs — no per-run hook state needed, the rewrite is a plain swap
  in the guard loop. `max_consecutive_malformed_tool_calls` remains the safety half.

## M9b state

**Landed:** a `[hooks]` section makes the M9 surface reachable, and `redact-secrets` is the first
hook it names. `hooks::from_config(&Config)` is the one place a config becomes `LoopHooks`; every
run path (`run`, the REPL, the TUI, each dashboard path) and the `delegate` child gets the same
hooks. `docs/USER.md` (Redacting secrets), `docs/TECHNICAL.md` (Reachability), `CHANGELOG.md` and
`README.md` describe it.

**The settings story, and why.**

```toml
[hooks]
order = ["redact-secrets"]      # the composition order; [] runs no hooks

[hooks.redact-secrets]
allow = []                       # literal strings that are never redacted
```

- *`order` is a list because order is the point.* Hooks compose in registration order (patches
  merge, rewrites chain, `stop` ends the chain); a list is the one TOML shape that carries an
  order. Per-hook tables hold only settings.
- *A table cannot switch a hook on.* A `[hooks.<name>]` table whose name is not in `order` is a
  load error: it is configured and would never run, the silent-disable trap.
- *Nothing is silently ignored.* An unknown hook name in `order` (the message lists the real
  ones), a duplicate, an unknown key, a table for a hook that takes no settings, and a bad
  `allow` are errors that name the key and the file. No key exists without a consumer.
- *On by default.* An absent `[hooks]` means `order = ["redact-secrets"]`. A secret in a tool
  result is the failure worth preventing and cannot be recalled once it has reached a server and
  a transcript; `order = []` is the off switch. The counter-argument (a fixture key in a file you
  read is mangled) is in the docs, with `allow`; it is visible because the hook reports it.
- *At `on_outcome`.* It is the only point that can stop a secret before the model reads it:
  `on_completion_call` cannot rewrite the conversation in place (`RequestPatch` can add documents
  and replace the conversation, but not edit it) and `on_dispatch` can only rewrite a call as a
  whole. So **the user's prompt and the model's tool
  arguments are not scanned**, and the docs say so plainly.
- *Reported once per run on stderr* (a transcript note in the TUI; once per process in the
  dashboard). A filter that quietly rewrites what the model reads is worse than none.
- *A `delegate` child did not inherit hooks* (it was built with none); that is fixed and tested,
  since delegation would otherwise route round the filter.

**Deliberately not done.**
- **`documents` / `history` in `RequestPatch`: landed.** `documents` are extra messages spliced
  in after the system block for this turn; `history` replaces the conversation after the system
  prompt. Neither is stored, and the system prompt is kept either way.
- **`repair(name, args)`: landed.** `DispatchAction::Repair { name, arguments }` rewrites the call
  before it runs, and the event stream reports what actually ran.
- Scanning the user's prompt, the model's tool arguments, the system prompt, `MEMORY.md` and the
  `memory` tool. `RequestPatch` can carry documents and replace the conversation, and
  `on_dispatch` can rewrite a call as a whole, but neither rewrites the conversation in place.
- A regex engine or any new dependency; the scanner is hand-written.
- More hooks, per-hook `[hooks.<name>]` settings beyond `allow`, or hook-defined hooks from
  plugins: a policy worth sharing is a plugin, and nothing asks for them yet.
- Per-run notes for each `delegate` child beyond the child's own session report, and a
  per-run (rather than per-process) report in the dashboard.
- Entropy-based detection: high precision first; false alarms in a filter people cannot see
  are worse than a known shape missed.

## M10 — Provider options and an error taxonomy

**State: done.**

**Before this:** `Error::Provider(String)` — the status, the body and the request id were
formatted into one string and the structure was gone. The only retry rule was an inline
`status == 429 || status.is_server_error()`, so a connection reset or a timeout failed the
run on the spot, and a stream that broke after the first token failed it too. `[provider]`
could set `temperature` and a reply cap, and everything else — `top_p`, `seed`, `stop`,
`reasoning_effort`, `parallel_tool_calls`, a real `tool_choice` — had to go through
`extra_body` or the profile's JSON blob, where nothing validated it and nothing could
explain a 400.

**What landed:**

- `Error::Provider(ProviderFailure)` with `kind()`, `is_retryable()`, `status()`, `body()`,
  `request_id()`, `retry_after_secs()` and `hint()`. Variants `Transport`,
  `Unauthorized`, `InvalidRequest`, `Http`, `Truncated`, `Response`, all
  `#[non_exhaustive]`. `HttpFailure` keeps the server's body, the request id under any of
  the four header names servers use, the `Retry-After`, and a hint.
- **The hint is the point.** A 404 says to check `provider.base_url` and `provider.model`; a
  400/422 whose body names a field we actually sent says which config line to drop and
  names the model — *"`top_p` was sent for model `qwen3.8-27b` and this server refused it —
  remove `provider.top_p` from the config, or send it under `[provider] extra_body` if this
  backend spells it another way"*. The field is matched as a **word**, so a body that
  mentions `stop_reason` is not blamed on `provider.stop`.
- **The retry policy moved out of the request path** into `ProviderFailure::is_retryable()`:
  408/429/5xx, and every `Transport` failure, because no answer at all is the definition of
  safe to repeat. A wrong key or a refused option is never retried. A final failure says how
  many attempts were spent.
- **A cut stream is retried once, and only when nothing was shown.** `stream_with` counts the
  deltas it forwarded; text already on screen would be printed twice by a retry. One retry,
  not `max_retries`, because each attempt is a whole model call. A connection that drops
  after the headers counts as the same failure (`Truncated`).
- **Typed request options**: `top_p`, `seed`, `stop`, `reasoning_effort`,
  `parallel_tool_calls`, `tool_choice` (`auto` / `none` / `required` / a bare tool name),
  plus `extra_body` as the escape hatch. Unset means *not sent*, so a backend that rejects
  unknown fields never sees one. `top_p` outside `0..=1` is a config error at construction.
- Documented layering: basics → `temperature`/reply cap → typed options → profile `body` →
  `extra_body` → per-turn `RequestPatch`.

**The one deviation from the brief, and why:** the profile keeps its `tool_choice` boolean
rather than losing it to the config field. The two answer different questions — the profile
says *does this backend understand the field* (a dialect question; `llamacpp` says no), the
config says *what value do we want*. Unset leaves the profile's default (`auto`); an
explicit value goes out even on a profile that would not default to it, because it is the
operator's decision. Deleting the boolean would have made every `llamacpp` config start
sending a field that profile exists to suppress.

**Done when** (all four, each a test by name): a connection reset retries and succeeds
against a flaky server (`a_connection_that_drops_before_answering_is_retried_and_then_succeeds`);
a 500 surfaces status, body and request id
(`an_http_failure_keeps_the_status_the_body_and_the_request_id`); an unsupported option fails
naming the option and the model (`an_option_the_server_refuses_names_the_option_and_the_model`);
`top_p` and `seed` reach the wire in a recorded request
(`the_options_are_on_the_wire_not_just_in_the_body_builder`). Plus the rules themselves:
`a_stream_cut_before_any_text_is_retried_once_and_can_succeed`,
`a_stream_cut_after_text_is_not_retried`, and an unreadable reply that is not repeated.

**Left for later, deliberately:** resuming a cut stream instead of repeating it (needs a
provider that supports it — none of the local servers do); a per-model capability table so
an unsupported option is refused *before* the request; and mapping `HttpFailure` into the
dashboard's JSON error body rather than the rendered string it shows today.

## M11 — Per-run budget and tool concurrency

**Two hardcoded constants** in the loop:

1. `max_iterations` comes only from `[agent]` config. Rig exposes `max_turns` per run and a
   default on the builder. We want `run --max-iterations N`, `Agent::run_with(...)` and the
   dashboard's POST body to override it, with the config value as the default and the
   resolved number reported in the startup panel and `/status` (so "it stopped at 12" is
   never a mystery).
2. Tools are dispatched one at a time in a `for` loop. A model that emits `read_file`,
   `list_dir` and `fetch` in one turn pays three round trips. Add `[tools] concurrency`
   (default 1, `0` means 1) and run one turn's calls through a `tokio::Semaphore`, committing
   results to the session **in the order the model emitted them**, never in completion order
   — the transcript is read by a model next, and out-of-order tool results break pairing for
   strict backends.

Design decisions:

- `Approver` calls stay **serial** even when tools run concurrently. Two approval modals
  interleaved is a UI bug; queue them.
- A cancelled run drops the remaining futures; `shell` already kills its child on drop, so
  concurrency must not weaken cancellation. Test it.
- `before_tool`/`after_tool` plugin hooks run inside the tool's future, so with concurrency
  > 1 their output can interleave. State that in the docs and make the hook payload carry
  the tool call id.

Done when: three tool calls in one turn finish in roughly the time of the slowest, the
transcript order matches the model's order, approvals are still one at a time, and a
cancelled concurrent run writes no partial results.

**State: done.** All four done-when lines are tests named as sentences
(`three_tool_calls_in_one_turn_finish_in_roughly_the_time_of_the_slowest`,
`a_concurrent_turn_commits_its_results_in_the_order_the_model_asked`,
`concurrent_tool_calls_still_ask_for_approval_one_at_a_time`,
`a_cancelled_concurrent_run_writes_no_partial_results`).

- **Budget:** `RunOptions { max_iterations }` with `Agent::run_with` /
  `run_cancellable_with`; `Agent::with_max_iterations` / `max_iterations()`; `eclipse run
  --max-iterations N`; `max_iterations` in the dashboard's POST body; reported in the
  startup panel, `/status`, and the `session` SSE event. `0` is refused at both front-ends
  (CLI error / HTTP 400) instead of being silently read as `1`. `Error::MaxIterations`
  carries the number that applied, not the config's.
- **Gate:** `[tools] concurrency` (default 1, `0` read as 1) through a `tokio::Semaphore`,
  three phases — guards for the whole turn, then the calls, then the results committed in
  the model's order. `Approver` calls serialise on a `tokio::sync::Mutex` inside the batch,
  which is what the plan asked for and is a no-op at a gate of 1.
- **Two behaviour changes worth knowing** (both in `CHANGELOG.md`): the guards for a turn
  now all run before any of its calls, so a refusal means nothing in that turn ran; and a
  cancelled turn stores no results at all, where it used to store the ones that had
  finished. Both are what "no partial results" costs, and both are independent of the gate.
- **Plugin payload** carries `call_id` (null from a caller that is not the loop), so a
  hook can tell interleaved calls apart.

Left for later, deliberately: a per-turn timeout (the gate bounds concurrency, not time);
streaming the budget to the TUI as a live number (`/status` and the panel have it); and
`RunOptions` for anything other than the budget — temperature and the rest belong to M10's
typed provider options and M9's `RequestPatch`, not here.

## M12 — Model routes, fallback, auxiliary tasks and subagents

**Today:** one `[provider]` per process. The chain Max actually runs — local model first,
the big box second, cloud last — cannot be expressed, the agent's own housekeeping (the
trimmed-turn summary) uses the same model the user is talking to, and there is no way to hand
a job to another model.

**One idea underneath all of it: a route.** Everything else — fallback, auxiliary tasks,
subagents — is *a route by name* plus a rule about when to use which. Build the routes first
and the rest is wiring.

1. **Routes.** `[[provider.route]] name = "local" | base_url | model | api_key_env`, with the
   existing `[provider]` becoming the `default` route. Then:
   - `run --route local`, `ECLIPSE_ROUTE`, and a `[provider] fallback = ["local", "big", "cloud"]`
     order;
   - a **fallback hook** that reacts to `ProviderFailure::is_retryable()` or a timeout by
     moving to the next route, one attempt per route, and saying so in the readout
     (`route: local → big (timeout)`), never silently;
   - a `LoopHook::on_model_select` equivalent so a route can be picked per turn. That is M9's
     event, so M12 depends on it and cannot ship first.
2. **Auxiliary tasks.** Work the agent does on its own behalf, never for the user: the
   summary of trimmed turns (exists, wired to the aux slot), session titles, and whatever the
   compaction work needs later. `[provider] aux = "cheap"` names a route; unset means "the
   default route", which is what happens today.
   - The slot already exists in code: `Agent::with_aux_provider` is what `summarise()` calls,
     and it defaults to the main provider, so this slice is config plus a route lookup — not a
     refactor of the loop. Two tests already pin it (`the_summary_is_an_auxiliary_task_and_can_go_to_another_provider`). **Landed in slice 2.**
   - A role table, printed by `eclipse config show` and the TUI panel, is the contract:
     `summary → cheap`, `title → cheap`, `delegate → big`. A role with no route falls back to
     `default`, and silently using the main model is a bug worth a warning, not a guess.
   - Aux work is one request with no tools, no session and no approval — it is not a run, and
     it must never touch the transcript.
3. **Subagents (`M12b`).** `delegate` as a built-in tool: spawn a child agent from a named
   route with its own preamble and budget, return its final answer as the tool result. Keep
   it a tool, not a scheduler — no queues, no fan-out beyond a small cap, and no child
   writing to the parent's session. Reuse the `Agent` construction that exists; a child is an
   `Agent` with its own provider, prompt and `max_iterations`, and its own session id that the
   parent never sees. **Landed in slice 3.**

Decisions worth not re-litigating:

- **A route is a full provider config plus a name.** Not a delta over `[provider]`: a fallback
  chain whose entries inherit half their settings from the last one is a debugging hazard.
- **Fallback is a policy, not a hope.** One attempt per route, in order, only for failures
  `is_retryable()` calls transient, and the readout says which route answered. A run pinned
  with `--route` does not fall back: pinning means pinned.
- **Aux is not a second agent.** If a task needs tools, a transcript or approvals, it is a
  subagent (slice 3) and it belongs to the user's run, not to housekeeping.
- **The aux model is allowed to be worse.** That is the point: summaries and titles are
  throwaway work, and spending the big model on them is how a local setup becomes unusable.

Done when: with the first route's server stopped, a run completes on the second route and the
readout shows the hop; a run pinned to one route fails rather than silently falling back; the
summary request goes to the `aux` route (visible in the server's log) while the turn goes to
the default; a subagent's answer arrives as a tool result with its own usage reported
separately.

## M12 state — slice 1

Slice 1 is routes and fallback. Slices 2 and 3 have not been started and have no stubs in the
tree.

**What landed.** `[[provider.route]]` (a full `ProviderConfig` plus a `name`, no inheritance),
`[provider]` as the route `default`, `[provider] fallback = [...]`, load-time validation naming
the route or key at fault, `run --route NAME` and `ECLIPSE_ROUTE`, and `Router` (`router.rs`), a
`ChatProvider` over the chain, so `RunCtx.provider` is still one `&dyn ChatProvider` and the
loop is untouched. Readouts: `route: local → big (timeout)` after a run that hopped (stderr,
nothing when it did not), the chain and per-route models in `/status` and the TUI panel, the
last hop after a run, `config show` with the route table (keys redacted as `[provider]` is),
and `eclipse models` asking the selected route. The done-when tests are
`the_run_falls_back_to_the_next_route_when_the_first_server_is_down` and
`a_pinned_route_fails_instead_of_falling_back` (`tests/routes.rs`). 638 tests now, up from 577.

**Decisions (do not re-litigate).**

- **No inheritance between routes.** A missing `base_url` or `model` is a load error.
- **`[provider]` counts as present when it names a connection** — a `base_url`, a `model` or a
  key. A `[provider]` holding only `fallback`, `route` and tuning keys (`max_retries`,
  `temperature`, `context_budget_tokens`) is not a route: without it, `fallback` must name at
  least one route.
- **Pinning means pinned.** `--route` or `ECLIPSE_ROUTE` (flag wins) builds a one-route chain
  with no router; the failure names the route. Pinning `default` is allowed. An unknown name
  lists the routes that exist, and since the pin is read at config load it errors every command
  that loads the config, `config show` included.
- **What hops.** Only a failure `is_retryable()` calls transient (transport, timeout, 408, 429,
  5xx, a truncated reply). A 401, a refused option or any other 400 fails the run and names the
  route. One attempt per route per run, in chain order; the route that answered is reused for
  the rest of the run.
- **Each route keeps its own retries first.** A route's `max_retries` backoff runs before the
  router hops, so a dead server with the default of 3 retries costs about 14 s before the hop.
  Set `max_retries = 0` on a route you expect to be down.
- **Streaming: no hop once text has been shown.** A fallback after deltas have reached the
  caller would print the answer twice, so the turn fails (`text already shown, turn not
  replayed`) and names the route. A failure before any text hops normally. M10's rule is
  unchanged inside a route: a cut stream is retried once, in the same route, only if nothing
  was shown.
- **Hops travel on `RunResult.hops`**, not a new `AgentEvent`, to leave the exhaustive matches in
  the UIs alone. On failure the trail is part of the error text.
- **`eclipse models` unpinned asks the first route of the chain** and does not hop, so it
  cannot list a server the run will not try first. It fails if that route is down; pin another
  with `--route`.
- **`--model` and `/model` apply to the selected (first) route only.** The context budget,
  the summarise setting and the aux slot also come from it.
- **A hop to a route with a smaller context** can get a 400, which fails the run naming that
  route. Budgeting per route is not attempted.

**Not built, deliberately.**

- **A per-turn model-selection hook.** The plan's item 1 wants a `LoopHook::on_model_select`
  equivalent. `hooks.rs` has six events and none of them selects a model, and `RunCtx` holds one
  provider for the whole run. Choosing a route per turn needs the loop to re-resolve a provider
  between turns. That is a change to the loop's core, not a config key, so it is deferred
  deliberately. The done-when for this slice does not depend on it.
- **Aux tasks** (slice 2, now landed) and **subagents** (slice 3). The wart recorded for slice 2
  — the aux slot stays on the selected route with no fallback, so a dead local route spends its
  backoff before a summary request fails over to the plain trim note — is decided in
  `## M12 state — slice 2`.
- **The dashboard.** It uses the chain transparently and shows the first route's model name,
  but does not show hops or the chain. Not required in this slice.

## M12 state — slice 2

Slice 2 is the auxiliary route. (Slice 3, subagents, landed afterwards; see its section.)

**What landed.** `[provider] aux = "cheap"` names a route that does the agent's housekeeping,
never the user's work. Validated at load beside `fallback` and `route` (unknown name: an error
listing the routes that exist; empty value and `aux` inside a `[[provider.route]]`: refused).
`Config::chain()` resolves it into `Chain.aux`; `Agent::from_config_with_env` builds a provider
from that route's own settings and passes it through `with_aux_route`, which calls the existing
`with_aux_provider` slot that `summarise()` uses. The loop is untouched. `router::role_table` is
the one function that says which route each role uses, called by `Chain::roles()` (`config
show`) and `Agent::roles()` (`/status`, the panel). `config show` prints `# aux:` and
`# roles:` (`summary → cheap`, or `summary → default (no aux route set)`); `/status` and the
panel add an `aux` row only when `aux` is set. The done-when test is
`the_summary_goes_to_the_aux_route_while_the_turn_goes_to_the_default` (`tests/routes.rs`, real
sockets: the aux server sees only summary requests, with no `tools`; the default sees only
turns; the session store holds one session and the transcript none of it). 651 tests, up from 638.

**Decisions (do not re-litigate).**

- **Unset means the selected route, with no noise.** The first route of the chain, or the pinned
  one. No warning, no new row, a config without routes untouched. The plan said "silently using
  the main model is a bug worth a warning"; that was not done, because unset is a supported,
  documented choice and warning on the default would be noise on every config that predates
  `aux`. The role table does say `(no aux route set)` where the user asks to see it.
- **Only roles that exist get a row.** `summary` exists. `title` does not: nothing in the tree
  generates a session title (a title is `SessionStore::rename`, typed by the user), so a `title`
  row would be a config key with no consumer. `delegate` is slice 3. The plan's example table
  (`summary`, `title`, `delegate`) was deliberately cut to what has a consumer. A role is added
  to `ROLES` together with the code that uses it.
- **A dead aux route is left as it is, and that is the decision.** The aux slot has no router:
  the route spends its own `max_retries` (about fourteen seconds with the default 3) once, then
  the summary falls back to the plain `[trimmed ...]` note with the reason in the readout, as
  before. Reason: a summary is throwaway work; walking a fallback chain for it would spend a
  more expensive route's tokens on housekeeping and hide a dead route behind latency. At most
  one attempt per run bounds the cost. `max_retries = 0` on the aux route makes it fail fast. The
  existing "fall back to the plain note" behaviour is unchanged
  (`a_dead_aux_route_costs_the_summary_and_nothing_else`).
- **A pin moves the turns, not an explicit `aux`.** With `aux` unset, a pinned run summarises on
  the pinned route. With `aux = "cheap"` and `--route big`, the summary still goes to `cheap`.
  This follows the plan's wording ("a pinned run's aux defaults to the pinned route"): pinning is
  about where the user's work goes. The consequence, documented in USER.md: the text of older
  turns goes to the aux route even on a run pinned to a local route for privacy.
- **The aux provider is its own instance**, even when `aux` names the selected route, so an aux
  request never shares a usage slot with a turn.
- **`aux` is not part of the fallback chain** and is not required to be in it. It may name any
  declared route, `default` included when `[provider]` is a route.
- **Unchanged from slice 1:** `/model` and `--model` change the selected route's model only; the
  aux provider is built once at start and does not follow. With `aux` unset it stays on the first
  route even after a run hopped off it.

**Not built, deliberately.**

- **Session titles.** Nothing generates them; see above.
- **Aux usage in the readout.** The aux request's tokens are not added to the per-turn usage
  line or the session totals: the aux provider has its own usage slot, which nothing reads.
- **A per-role route beyond `aux`.** One `aux` key serves every aux role. A `[provider.roles]`
  table is the shape if a second role ever wants a different route; it waits for the second role.
- **The dashboard** does not show `aux`, as it does not show the chain.

**Left for slice 3.** The `delegate` tool and its role-table row. Both landed; the per-turn
model-selection hook from slice 1's "not built" list did not, and is listed as not delivered.

## M12 state — slice 3

**M12 is closed.** Slice 3 is the `delegate` tool: a child `Agent` on a named route whose answer
comes back as a tool result with its own usage. Three code commits: `feat(session)` (the origin
tag), `feat(delegate)` (the tool, the cap, the role), `feat(cli)` (the readout and USER.md). 685
tests, up from 651. The design is in `docs/TECHNICAL.md` → "Subagents (the `delegate` tool)"; the
behaviour in `docs/USER.md` → "Subagents: `delegate`".

**What landed.**

- `delegate { prompt, route?, system?, max_iterations? }` in `tools_delegate.rs`. A child is an
  `Agent::new` with its own provider (a fresh `OpenAiProvider`, so no shared usage slot), its own
  session id (never shown to the parent), a built-in subagent preamble plus `system`, and a tool
  registry built the same way as the parent's, minus `delegate`.
- `[provider] delegate = "big"` (validated beside `aux`), `Chain.delegate`, `ROLES` gained
  `delegate`, `role_table(aux, delegate, selected)`. `config show` prints `# delegate:` and the
  table; `/status` and the panel show a `roles` row (it was `aux` in slice 2; it now carries
  every role that has a route of its own).
- `[tools] delegate = "ask"` (default; in the starter config). `describe_call` names the route,
  the prompt's first line (`(+N more lines)`) and the budget.
- `Tool::call_scoped` + `RunScope`/`CallScope`/`ChildLedger`: the only change to the tool
  seam. It is additive (default → `call`), so no existing tool changed.
- Sessions: `SessionInfo.origin` (`subagent:<parent>:<route>`), `begin_subagent`; `sessions list`
  (and the TUI picker and the web list/JSON) mark a child; `--continue` skips one.
- The readout: `delegated: N subagent(s) (routes; K failed) — child usage: …` next to the usage
  line, from `RunResult.children`. The done-when test is
  `a_subagents_answer_arrives_as_a_tool_result_with_its_own_usage` (`tools_delegate.rs`), plus
  real-socket tests in `tests/routes.rs` and the CLI.

**Decisions (do not re-litigate).**

- **`[provider] delegate`, the obvious spelling.** Route precedence: the call's `route` >
  `[provider] delegate` > the selected route. An unset role uses the selected route, exactly as
  `summary` does, and says so in the role table.
- **A pin wins over every role route, including the call's own `route`.** Changed after review,
  and it overrides the note that used to sit here (a pin moves the user's turns; `aux` still went
  where the config said). `--route` / `ECLIPSE_ROUTE` is what a caller says when the text must
  not leave that server, so `Chain.aux` and `Chain.delegate` become the pinned route, the role
  table prints `(pinned)` rather than the key that was overruled, and `delegate` offers only the
  pinned route — a call naming another gets a reason, not a child, because a model that could ask
  for a subagent elsewhere would make the pin decorative. `ChildProviders::refusal` carries that
  reason so the model is not told "unknown route" about a route it can see in its own config.
- **Cap: 4 children per run; default budget 6 iterations; ceiling 20.** A spend bound, not a
  scheduler. Each iteration is a request to a possibly big model, so a delegated job is small by
  default, and a bigger one should be split by the parent. The slot is reserved atomically
  *before* the child starts, so concurrent calls in one turn cannot all pass the cap. Refused,
  declined, unknown-route and invalid calls do not consume a slot; a child that ran and failed
  does. The N+1st call is a tool error the model reads.
- **One level by construction, not by a counter.** The child registry is built *before* the
  `delegate` tool exists and is the one the tool owns. `[tools] disabled = ["delegate"]` drops
  the tool from the parent.
- **Failures are tool results.** A failed child (provider error, budget exhausted) is
  `ToolError::Failed` with the reason and its usage; the parent run carries on.
- **Approvals.** `delegate` is `ask`; the child's own `ask` tools reach the same approver with the
  summary prefixed `[subagent on <route>]`, so approving `delegate` is not approving the child's
  `shell`. `[cli] approval = "auto"` prompts nothing. A session-allow keyed by tool name applies
  to the child too. Under deny-all, the child reads the refusal.
- **Inherits / does not.** Inherits the tool registry (policies, `disabled`, plugin tools and tool
  hooks, workspace confinement), the route's context budget, malformed-call limit, concurrency and
  lock wait. Does not: the conversation, `AGENT.md`/`USER.md`/`MEMORY.md`, the skills index,
  `[agent] system_prompt`, loop hooks, the router (no hops) and the parent's cancel token (the
  parent's cancel drops the child's future).
- **The child's session is an ordinary row, tagged by `origin`.** Not hidden and not passed off as
  a normal one. It counts toward retention/prune. The id is not in the tool result.
- **Usage is never merged.** The child's `TurnStats` are summed in the tool and not forwarded to
  the parent's event stream; the result text ends with `child usage: N prompt / M completion
  tokens, K iterations` (`tokens not reported by the server` rather than `0`).
- **`--model` / `/model` follow a child on the selected route** through one shared
  `Arc<Mutex<Option<String>>>`; a child on another route uses that route's own model.

**What M12 did NOT deliver (so nobody re-opens these by mistake).**

- **The per-turn model-selection hook** (`LoopHook::on_model_select`, the plan's "a route can be
  picked per turn"). Not built in any slice; the `Router` picks by failure, never by turn. It
  needs M9's event and a use that is not already `delegate`.
- **`title` as a role.** Nothing generates session titles, so it would be a key with no consumer.
- **The dashboard** shows neither the chain, `aux`, `delegate`, the roles nor hops, and does not
  show a child's usage. (The web *session list* does mark a child.)
- **Aux usage** is not in the readout or the totals.
- **A per-role route table** beyond `aux` and `delegate`: two keys, no `[provider.roles]`.
- **Scheduling or concurrency across children, a child inheriting the conversation, memory or
  skills, a child session id in the tool result, or a grandchild.** Deliberate: a cap, not a
  scheduler.
- **A failed parent run keeps no structured `children`** (the usage is still in the tool-result
  text in the transcript), so the readout is silent for a run that errors out.
- **The default child route ignores a fallback hop.** Unset `route` and `[provider] delegate`
  means the first route of the chain, not the one the run hopped to.
- **A child has no fallback.** It uses one provider, with that route's own retries.

## M13 — Durable runs and out-of-process approvals

**Today:** the approval gate is an in-process `Approver` trait; if the CLI dies while a
`write_file` waits for `y`, the call is simply unrecorded (the transcript repairs the dangling
call on the next run, which is correct but loses the intent).

**Wanted, deliberately narrow:** not a second state machine. Persist the *pending tool calls*
of a run — session id, turn, the model's calls, and the decision when it arrives — and let a
later process pick them up. Two entry points:

- `eclipse run --approvals-out file` / the dashboard's existing modal, with the pending set
  written to the session row so a closed dashboard can be reopened and still see "3 calls
  waiting";
- `eclipse approve <session> [--all|--index N] [--deny reason]`, which resolves them and
  resumes the loop from the persisted history.

Design decisions: fail-closed (anything but an explicit approval is a denial the model reads);
resolved-but-unrun calls are answered as `not executed`; the resumed run reuses the session
lock so two processes cannot resume the same run; and `Error::Cancelled` keeps meaning
"stopped on purpose", not "waiting".

Done when: a run paused on an approval survives a process restart, `eclipse approve`
completes it, the transcript shows the denial/approval as the tool result, and a second
resume attempt is refused by the lock.

## M13 state — what shipped

**Done, and narrow on purpose.** One table (`approvals`), three answers
(`Allow`/`Deny(reason)`/`Defer`), and a resume path. The full argument is in
`docs/TECHNICAL.md` under *Approvals and the run's provider*; the user-facing contract is in
`docs/USER.md` under *When nobody can answer*.

What is actually true now, each covered by a test:

- a run whose gate nobody answers stops with `Error::AwaitingApproval`, writes one row per call it
  could not answer, and nothing runs (`a_gate_nobody_answers_stops_the_run_with_the_call_on_record_and_nothing_written`);
- the rows carry the arguments the model wrote, so a later process runs *that* call, not a
  re-serialisation of it;
- `eclipse approve <session> --all|--index N [--deny REASON]` answers them, and then resumes: the
  approved call really executes through the registry, its result joins the transcript, and the model
  continues (`a_call_answered_after_the_process_is_gone_runs_when_the_next_one_resumes`, plus the CLI
  end-to-end test that drives two separate processes);
- a denial reaches the model as the reason, and runs nothing;
- resuming with no answer stops again instead of denying on the user's behalf;
- the answer is spent: a second `approve` says `nothing was waiting` and asks the model nothing;
- a second process is refused with `session <id> is in use by pid <n>`;
- the dashboard: a lapse you let time out still declines (fail-closed, unchanged), a browser that
  vanishes leaves the call on record instead of deciding for you.

**Not in M13, deliberately:** the dashboard does not yet *show* the waiting count on the session
list — the rows are there to read, and `GET /api/sessions` is where a count would go; a resume
driven from the panel (it is the CLI command today). `repair(name, args)` was held back by M13's
per-run hook state; that state turned out to be unnecessary, and the repair landed in the M9b
surface (`DispatchAction::Repair`) once the M13/M14 blockers were closed.

**Cost of the trait change:** `Approver` gained `decide(&Pending) -> Decision` as the required
method and kept `approve(tool, summary) -> bool` as a default, so every front-end had to say what
it does when nobody answers. All of them did: the TTY prompt and the panel deny or allow as
before, a browser that goes away defers, and `--approvals-out` defers by design.

## M14 — Streaming, tracing, cassette

1. **Streaming parity.** Today `Delta(String)` is text only. Add reasoning deltas (models
   behind `chat_template_kwargs` emit thinking) and tool-call **argument** deltas (a UI can
   show a `write_file` being composed). Keep `AgentEvent` flat: `ReasoningDelta(String)`,
   `ToolCallDelta { index, json }`. Also **stop dropping `reasoning` from a parsed reply** —
   `Message` has no field for it, so a model that needs its reasoning round-tripped in the
   next request gets a 400. Add `reasoning: Option<String>` (skip when empty) and include it
   in the request body only when the profile says the backend wants it.
2. **Tracing.** `tracing` + spans only, no exporter in core: `invoke_agent` (one run),
   `chat` (one request: model, route, tokens, cache hits, finish reason), `execute_tool`
   (name, call id, outcome, duration). Content (prompts, args, results) **off by default**,
   opted in by `[agent] trace_content = true`. Attribute names follow OpenTelemetry's GenAI
   conventions so Langfuse/Phoenix read them without a mapping — that is free interop and
   the only part of rig's observability worth copying literally. `RUST_LOG` drives the
   subscriber from the CLI; the dashboard gets nothing new.
3. **Cassette.** Record one run's effects (requests, tool calls, results) to
   `<state>/cassettes/<name>.json`; replay answers from it and **fails at the first
   divergence** with the effect named. This is the tool that lets CI prove "the prompt did
   not change by accident", and it is what our `Scripted` test provider should grow into
   instead of being re-implemented per test.

Done when: a recorded llama.cpp run replays with no server running; a changed preamble makes
the replay fail naming the effect; a span tree from a two-turn tool run shows one `chat` per
request and one `execute_tool` per call; reasoning deltas render in the TUI without breaking
the transcript.

### M14 state — streaming, tracing, cassette (in flight)

**Done — streaming parity.** `Delta` is now `Text` | `Reasoning` | `ToolCallArgs { index, json }`,
threaded through the provider, the router and the CLI/TUI/web. Reasoning deltas come from
`delta.reasoning_content` (reasoning-capable backends); tool-call argument fragments are forwarded
with their call index so a UI can show a `write_file` being composed. `Message` carries
`reasoning` (skipped when empty, included in the request body only when the profile says the
backend wants it — `openai` does, `llamacpp` does not) and now `finish_reason` (skipped on
serialize; sourced from the wire, not guessed). The TUI renders reasoning as its own dim block
(`💭`), keeps a partial-args tail on the running tool block, closes the block on the next reply,
and restores reasoning blocks when replaying a session from disk. The REPL printer ignores both
fragment events — prose is the reply. The dashboard renders reasoning the same way (a dim
`💭` block closed by the next block), fills a call being composed into the block that
becomes the real call rather than duplicating it, and shows stored reasoning when a
session is reloaded; a test pins both handlers against the page, so an event cannot be
emitted into nothing again.

**Done — tracing.** `invoke_agent` (one run), `chat` (one request: model, route, finish reason,
tokens, cache hits, latency) and `execute_tool` (name, call id, outcome, duration) spans, with
OpenTelemetry GenAI-style attribute names (`gen_ai.system`, `gen_ai.request.model`,
`gen_ai.route`, `gen_ai.usage.*`, `gen_ai.tool.*`). Content is off by default; `[agent]
trace_content = true` opts in, and tool args/results are then recorded at 500-char caps.
`RUST_LOG` drives the CLI's subscriber; the dashboard installs none.

**Done — cassette.** `cassette.rs`: `RecordingProvider` (wraps any provider, records requests
and replies in order), `ReplayProvider` (answers from the recording, fails at the first
divergence naming the turn, and speaks deltas as the recorded reply did), both behind the
CLI: `eclipse run --cassette <name>` records to `<state>/cassettes/<name>.json` and saves on a
completed run — a half-recorded cassette would read as a real one, which is worse than none —
and `eclipse run --replay-cassette <name>` replays from it instead of the network, with the
cassette loaded at build time so an unreadable one is a build error. An end-to-end test
through the agent (record → save → replay → divergence fails the run) is in
`runtime::tests`. The "no server running" half is proven at the CLI:
`a_recorded_run_replays_with_no_server_running` records against a stub that speaks
llama.cpp's streaming shape, stops it, checks the port refuses connections, and replays
against that dead port — same bytes or the test fails. Narrow scope as designed: provider
traffic only; the transcript and hooks own tool side effects.

**Not done:** the aux and delegate provider paths are not covered by the cassette (by design —
they are not the loop's traffic). Everything else in this milestone's done-when line is a test
named as a sentence; M14 is closed.

## M15 state — what shipped

**Done.** `RunOptions.output_schema` puts a JSON Schema into the request as `response_format`
(OpenAI's `json_schema`, `strict: true`), riding in `RequestPatch::extra_params` so the provider
trait gained nothing. `run_typed::<T>` sends a schema and parses the reply into `T`, returning
`Typed { value, session_id, reply }`; `Agent::run_checked` is the one loop every entry point shares,
taking an optional `&Validator` (`Fn(&str) -> Result<(), String>`) so the parse belongs to whoever
promised the shape. `eclipse run --schema <file|json>` plus `[agent] output_schema` are the CLI
side: the schema shapes the request, "is this JSON" judges the reply, a bad path fails before any
request goes out, and a second failure exits **4** with the parse error and what the model said.

**The retry is exactly one**, and it carries the serde error as a user message — the failed reply
stays in the transcript, so nothing is swapped out behind the model's back. `SchemaRejected` is
reported on every surface (CLI readout, TUI note, dashboard `schema_rejected` event) so a run that
took two turns says why. A backend that ignores `response_format` degrades to "parse anyway, report
the failure": the tests pin prose-twice → `Error::Unparsed` with the reply attached.

**Not done, deliberately:** no JSON Schema *validation* (no dialect support, no `jsonschema` dep —
the caller's parser is the authority); no `schemars` derive in core (a caller can derive its own
schema in its own crate and pass the JSON); no schema on the REPL or the dashboard (a chat pane has
no type to parse into), so `[agent] output_schema` means "the default for `eclipse run`". ~~no
per-run schema on `cron` jobs~~ — **since done**: `cron add --schema`, `schema =` in a `[[job]]`
block, and a `schema` argument on the `cronjob_manage` tool; a job's schema wins over
`[agent] output_schema`, and a reply that is not JSON fails the job and the tick's exit status.

**Cost:** `RunOptions` and `AgentEvent` each gained a field/variant, so every constructor and every
event match had to say something. That is the price of a flat event enum, and it is why the schema
check lives in one place (`run_checked`) rather than in each front end.

## M22 — Compaction: compile the handoff, then one bounded question

**Today:** when `context_budget_tokens` is exceeded, `context::plan_trim` drops the oldest
turns and keeps the latest one; with the old summary path on (deleted since — see #12), one provider request per run
writes a ≤2 000-char paraphrase of the first 20 000 characters of what was dropped. Nothing
protects a head, nothing protects a recent tail beyond the last turn, the note is written by a
model so it can invent, and the budget is only there if somebody set it — the advertised
window is display-only (`resolved_budget_tokens` feeds the banner, never `with_context_budget`).

**Wanted:** the design Max already runs on Hermes as `nox-compact` — reference
implementation `~/.hermes/plugins/nox-compact/` (`compiler.py`, `harvest.py`, `polish.py`,
`README.md` with the measurements). A conversation is *compiled* from typed facts in
milliseconds, then one small model is asked one small question — the only thing rules cannot
extract, **why** — and its answer is thrown away unless it can be grounded.

The split is the point: the compute half is deterministic and exact, the model half is
bounded and optional. Either half alone is worse than both.

Design:

1. **Threshold from the real window, not a config orphan.** `[context] compact_at = 0.85`
   (share of the advertised window), `context_budget_tokens` still winning when set, plus
   `window_tokens` as the fallback for an endpoint that advertises nothing. Probe once per
   run with `Agent::advertised_context_window`, cache by model + endpoint, never invent a
   window. The probe that landed for the readout is the input; today it has no consumer.
2. **Three windows, not one.** Head (system + the first turns, verbatim), a protected tail
   (`protect_last_n`, default 20 turns, verbatim), and a middle that gets compiled. Today's
   `plan_trim` becomes the degenerate case of this — no compile, drop — so nothing else in
   the loop has to know both shapes.
3. **Compile, don't paraphrase (compute half).** Port `compiler.py`: classify each middle
   message, read what is typed, render sections — Original Request, Constraints (the user's
   own words, verbatim), Decisions, Commands Run (failures reserve budget first, then
   recency), Files Touched, Error Names Seen, Open Threads, Session Log with `[#N]` refs —
   then fit a hard budget: drop oldest log lines, shorten the ledgers alternately, hard-cut on
   a word boundary and say how much was omitted. Nothing is paraphrased, so nothing can be
   invented, and the same input twice produces the same bytes.
4. **Harvest at birth, not before a stub — the one thing that gets easier in Rust.** The
   plugin digests each tool result just before the host replaces it with a stub, keyed by
   `tool_call_id` *and* `id(content)`. Eclipse builds its own result strings, so the digest is
   produced where the result is produced (`exit_code`, files touched, error text, line count,
   truncation) and stored with the record. No interception, no identity-matching, no
   stale-digest hijack class of bug.
5. **Judgement pass (model half).** One call, `aux` route through the existing `summarise()`
   seam, no tools, not streamed, `polish_timeout`, `polish_max_tokens`, reading a digest of
   about 7 000 characters (the real user asks plus the assistant lines that already carry
   decision language) — not the transcript. Accepted only if it survives a repetition-loop
   guard, a per-line identifier grounding check against the digest, and a line/length cap.
   Timeout, loop or rejection → the deterministic body ships, reason visible in the readout.
   `Do not repeat` is compiled from the user's own imperative quotes and never written by the
   model; a direction the digest does not support is demoted to `UNVERIFIED claim` under Open
   Threads rather than shipped as a decision.
6. **The handoff has to be reusable.** `session::Memory` becomes `Compaction { sections,
   covered_seq, digest_ledger, judgement }` with a schema bump and a migration: reused while
   it still covers what is being dropped, replaced when stale or corrupt, never taken from
   another session.
7. **`[#N]` refs need somewhere to land.** They cite `messages.seq`, which `Record` currently
   drops, and no *tool* can read the archive — `eclipse sessions search|show` exist, so the
   agent could shell out, but `show` prints a whole transcript and there is no "read around
   seq N". So: carry `seq` through the loaded history and add a `session_search` tool (plus a
   bounded range read) over the FTS5 index that already exists (`SessionStore::search`).
   Without it the claim "anything omitted is one search away" is a shell-out and a dead end.
8. **Redaction before the digest leaves.** `redact.rs` already has the filter the host applies
   per message; the digest goes through it, so a key in a tool result does not travel to the
   aux model because it was being summarised instead of sent.

Slices, in order — each one ships something real on its own:

- **22a — the window model.** Head/tail/middle, `compact_at` from the advertised window,
  `ContextCompacted` event, `eclipse context` showing what *would* be compiled and which turns
  are protected. Deterministic, no model call. Replaces drop-the-oldest at the seam.
- **22b — the compiler.** The port of `compiler.py` plus digest-at-birth harvest, `Compaction`
  schema v2, and its tests: two runs byte-identical on a 1000-message transcript, hard budget
  at any size, empty transcript, digest-over-stub, section forgery (`safe_path`), merge without
  duplication, word-boundary cuts.
- **22c — the judgement pass.** The bounded call, the validator, `/status` and `/context`
  reporting, and the failure path.
- **22d — the harness.** `eclipse compact verify --session <id> --determinism` (two fresh
  compiles must be byte-identical) and `eclipse compact compare --session <id>` against the
  current summary path: wall clock, handoff size, and mechanical fact retention (files
  written, error names, commands with outcome). Faithfulness = every alphanumeric run of every
  Session Log line re-read from its `[#N]` row, including the pre-prune original of anything
  the loop stubbed.

**Done when:** on a real 500+ message session the compile finishes in milliseconds with no
provider request and the same input twice is byte-identical; the judgement pass either lands
grounded bullets in a few seconds or leaves the deterministic body untouched; a path, port or
dotted name that is not in the digest never reaches the handoff; the budget is hard at any
transcript size; a failure leaves the session unchanged and says why; and the old
whole-window summary is either retired or behind a flag, with the comparison numbers in
`CHANGELOG.md`.

**Sizing.** 22a is S, 22b is the bulk (L — `compiler.py` is 1 300 lines of judgement calls
about classification), 22c M, 22d S–M. Not in it: a real tokenizer (chars/4 stays and is
documented as a rail), cross-session memory (that is `MEMORY.md`), and any "restart the
session" flow — compaction rewrites the middle of a session, it does not end it.

### M22 state — 22a done (the window model and the threshold)

**Done.** `context::plan_windows` replaces `plan_trim`: a request is the head (the first turn,
verbatim), the tail (at most `protect_last_n` turns, verbatim) and a middle that does not fit.
`assemble` takes the window struct, so nothing can build a request that begins or resumes
mid-turn. `trim_to_budget` is a thin wrapper over the same planner.

**The threshold is real, and it comes from the model.** `[context]` now exists —
`compact_at` (default 0.85), `protect_last_n` (20), `window_tokens` (0 = assume nothing) — and
`Agent::context_budget()` returns the rail: an explicit `provider.context_budget_tokens` if one
was written, else `compact_at × window`, else 0. The window is what the endpoint advertises
(`Agent::set_advertised_window`, written by the startup probe and again after a `/model`
switch), else `[context] window_tokens`. A window nobody stated is never guessed, and
`compact_at = 0` turns the rail off. The probe is skipped entirely when it cannot change
anything (an explicit budget or a configured window) — a pointless request at every startup is
a tax on the server. `compact_at = 0` does *not* skip it: the threshold being off does not make
the window unknown, and the bar needs a window to be a bar (see the next paragraph).

**The readout shows both numbers, and the bar is drawn against the window.** `context  budget
279K of 328K window · compacts at 85% · keeps last 20 turns verbatim` (one
`status::budget_line`, used by the panel, `/status` and the readout), so a rail is never mistaken
for the model's capacity. The bar's denominator is the window, never the rail: a gauge that
filled at 85% claimed a 327K model was a 279K one and rendered the last 49K invisible, which is
exactly what a person reads off the screen. The threshold is a mark on the bar instead —
`12.3K/328K ██░░░░░░│░ 4%`, `│` in red, drawn from the empty bar so it can be predicted before
it trips, with the fill turning to `▓` once the prompt reaches it and no marker at all when
`compact_at = 0`. `Status::denominator()`/`marker_share()` are the single place that decides
both, and `status::bar_marked` is the only bar with a tripwire. `eclipse context show` prints
the policy — window, share, rail, `protect_last_n` — and, with `-s <id>`, what the next request
for that session would keep and drop, using the same planner and the same tool-definition charge
(`Agent::tool_spec_tokens`, which the loop now also uses) so the printed numbers match what a
run does.

Behaviour change, deliberate and in `CHANGELOG.md`: past the rail the *middle* goes, not the
oldest prefix, and with a probe-capable endpoint that rail now exists by default.
the old summary path covered the dropped middle; everything else about it was unchanged. (That path is
now deleted — see *Decisions already made* #12.)

Tests: five on the planner (the middle is dropped and named; the ask is kept when the tail
leaves room; the tail is at most `protect_last_n` turns; the ask gives way rather than a turn
being split; calls stay paired at every budget), two on the rail (share of the window, explicit
budget wins, off means off; and the derived rail is the one the loop trims to, with the stored
session left whole), two on the policy (defaults and `budget_for`, and a `compact_at` outside
0..1 naming its key), and three CLI tests for `eclipse context show`. Verified live against a
llama.cpp-shaped stub advertising `n_ctx = 327680`: the panel read
`budget 279K of 328K window` and the `run` bar filled to `46/279K`.

**22b — the compiler core is in.** `crates/eclipse-core/src/compact.rs` is the port of
`compiler.py`: classify every middle message, read what is typed (`files_modified`,
`exit_code`, `*Error`/errno names, safe paths out of call arguments, shell commands with their
outcomes), then render under a hard budget — Original Request, Constraints (the user's own
words), Blocked, Errors & Fixes, Error Names Seen, Files Touched, Commands Run (failures reserve
their place, then recency), Open Threads, and a Session Log of one line per message with `[#N]`
refs. Nothing is paraphrased, so nothing can be invented, and the same input twice is
byte-identical (tested on 1 000 messages).

Untrusted text is handled as untrusted: ANSI and control characters go, `<|…|>`/`</s>`/`<think`
markers become `[marker]`, `##` cannot open a heading, and `safe_path` refuses a path with a
newline in it — a tool result cannot forge a section. Fitting goes oldest-log-lines → ledgers
alternately → whole droppable sections → a tight one-line log header → a word-boundary cut, and
every removal is counted in the text.

**It is wired in and it is what a long session gets.** `Agent::compiled_note` compiles the
dropped middle on every request that needs one (no provider call, no token spent), bounded by
`[context] handoff_chars` (default 6000) *and* by a quarter of the request's own rail — a handoff
that competes with the protected tail would be a second context problem. The `[summarised …]`
path is untouched; a failed or disabled summary now falls back to the handoff instead of a bare
"trimmed" note. `eclipse context handoff -s <id>` prints exactly what a compaction would inject
(`--chars`, `--json`), and `messages.seq` now travels with a loaded message so a `[#N]` ref lands
on a real row.

Verified live: a session grown against a llama.cpp-shaped stub to 32 messages with
`context_budget_tokens = 1200` produced a handoff in the request body — `## Blocked` naming the
failed `read_file`, `- /etc/eclipse/config.toml — read failed`, and a log of `[#0]…[#31]` rows —
at 1 168 chars inside a 1 200-char budget, with the protected tail still verbatim.

**The refs are followable.** `session_search` is the third tool that reads something the agent
was already given: `around_message_id` reads the window a `[#N]` names (the shape the handoff
tells the model to use), `query` is FTS over the archive with a row ref on every match, and with
neither it reads the newest rows. `allow`, because reading the session it is already in writes
nothing and reveals nothing — and `CallScope` gives it the current session, so a ref needs no
session id typed. The handoff's marker now says `session_search(session='…', around_message_id=N)`,
matching the parameter the tool actually has; it used to name `session_id`, which was the same
class of lie as citing a row nobody could read. Verified live: the model called the tool and got
`[#0] user: read the config and check the port` back into the transcript.

**Still open in 22b:** digest-at-birth (Eclipse builds its own result strings, so the digest
belongs where the result is produced, not intercepted later) — **deferred, with the reason on
record**: nothing in Eclipse prunes or stubs a tool result today, so a digest stored beside one
would have no consumer and no failure it could prevent. It becomes real the moment something
replaces old results (the plugin's `stub` mechanism), and that is when it should be built, not
before. `session::Memory` → `Compaction` schema v2 **landed** (next paragraph). 22c (the bounded
judgement pass) and 22d (the verify/compare harness) after that.

**The handoff is stored, not recomputed — schema v2.** `session::Memory` now carries `version`
(absent = v1) and `handoff: Option<Handoff>` beside the model summary: `Handoff { text, version,
covered_turns, covered_messages, generated_at_ms }`. The two halves have their own writers,
`save_summary` and `save_handoff`, and each preserves the other; `save_memory` stays the raw
whole-record setter. A handoff is reused only when `Handoff::covers(trimmed, span)` holds — same turn
and message counts, same `compact::VERSION`, same `covered_from`/`covered_to` message numbers —
because a handoff for a larger range is a *re-render*, not a prefix: reusing it would describe
messages that are still verbatim, and the counts alone cannot tell two windows of the same size
apart. Anything
else recompiles, and the fresh document replaces the stale one. A record whose `version` is newer
than this build is refused (`usable_*` return `None`) and replaced on the next write rather than
half-read. A v1 file loads as v1, keeps its summary, and becomes v2 the first time either half is
written. `eclipse sessions show` prints both halves with what each covers and which compiler
built the handoff. Verified live against the stub: four turns into a 900-token rail, the record
was `compiled handoff … stands in for 3 turn(s), 6 message(s); built by compact 2.0.0` and held the
document `sessions show` then printed.

Tests: four on the schema (a v1 file loads, keeps its summary and gains a handoff; the two halves
are validated and replaced apart; a newer schema is refused and then replaced; `covers` is exact
on range and on compiler version) and one end-to-end (a handoff seeded for the 1-turn drop is used
verbatim on the first request, the 2-turn drop after it is recompiled, and the wider document is
what the store then holds).

**22c landed — the judgement pass.** `[context] judge` (off) + `judge_timeout_secs` (20). One
`ChatProvider::chat` call per dropped range, on `provider.aux`, over a 7 000-char
`compile_digest` of the dropped turns (redacted before it leaves, never the transcript), asking
the one fixed question that survives the harness: *why* the work went the way it did. The answer
is the only model-written bytes in the document, and only after `compact::clean_judgement` passes
it: bullets only, 8 × 300 chars, exact-duplicate collapse, a per-bullet 5-word shingle count for
loops, and grounding — every path, `:port`, ≥3-digit number, dotted name, version, hex id and
`ENV_NAME` must appear in the digest. What survived goes into `compact::Options::judgement`, i.e.
`## Decisions & Rationale` under the compiled body, and `Handoff::judgement { text, model,
generated_at_ms }` records it, so reuse reports the bullets without parsing the text.

`AgentEvent::ContextTrimmed` gained `judgement: JudgementStatus { Off, Used{bullets},
Rejected(why), Failed(why) }` — `Rejected` means the model answered and the validator refused it,
`Failed` means no answer arrived; the panel (`; judgement: 1 grounded bullet added by the aux
route`), the SSE event (`judgement` / `judgement_bullets` / `judgement_error`) and
`eclipse context show` (`# judgement: off …`) all say it. Failure never blocks: the deterministic
handoff ships, unchanged, and the note names the reason.

**Decision, with the reason on record:** there is no `judge_max_tokens`. `ChatProvider::chat` has
no per-call cap, so a config key for one would be a dead knob — the validator's 8 × 300 is the
bound, and it is enforced where the bytes are accepted rather than where they are requested. If a
cap is ever wanted, it belongs on the trait, not in `[context]`.

**Decision:** a bare number of three digits or more counts as a fact, so an invented port (`port
9999`) is rejected like an invented path. Two digits is prose ("20 turns"); three is a claim.

Verified live against the stub, both paths: the accepted answer produced
`## Decisions & Rationale` in the stored document plus `judgement: 1 grounded bullet added by the
aux route` on stderr; an answer naming `/etc/kubernetes/admin.conf` produced
`judgement rejected (1 bullet(s) named something the digest does not contain)` and a document with
no `Decisions` section at all (`grep -c` = 0); with the pass off the aux recorder is empty — off is
no request, not an ignored request.

Tests: five on the validator (grounded bullets survive framing, an ungrounded name kills only its
own bullet, nothing grounded is a rejection with the count in the reason, an exact repeat is
collapsed and a shingle loop refused, length and count are capped, ANSI and `…` reasoning
stripped) and three end-to-end (grounded bullets land in the handoff and in `Handoff::judgement`
with `Used{1}` twice for two ranges; an ungrounded answer leaves no section, no stored judgement
and a `Rejected` event; pass off makes no request). Workspace at 994 tests.

### M22 state — 22d done (the harness)

**Done, and it is the slice that makes the rest checkable.** `crates/eclipse-core/src/compact/verify.rs`
measures a compiled handoff; `crates/eclipse-cli/src/compact_cli.rs` prints it twice, as text and
as JSON.

```sh
eclipse compact verify  -s <id> [--determinism] [--chars N] [--json]
eclipse compact compare -s <id> [--chars N] [--json]
```

- **The window is planned the same way a run plans it.** `compact_cli::window` is now the one
  place that resolves config → store → `Agent::from_config` → plugins/context files → the system
  prompt → `plan_windows` → handoff budget, and `eclipse context handoff` calls it too. The
  command therefore measures the document the loop would inject, not a document built by the
  harness for the occasion. `--chars` pins the budget so a number is repeatable.
- **`verify` compiles twice and compares bytes.** Two passes, a *fresh* `Options` each time, so
  nothing carried over from the first compile can be what makes the second agree. One pass is the
  default (the flag is the claim being checked, not the default workload).
- **The Session Log is re-read row by row — this is the real content of the slice.** For every
  `[#N]` line: a `user:`/`assistant:` line's alphanumeric fragments (≥3 chars, `clean`ed on both
  sides so quotation and whitespace cannot look like invention) must appear in that row's own
  content; a `→ tool: target` line must match a call the row actually carries, compared with
  `compact::call_summary`, which is the renderer's own reading of the call — the check cannot
  disagree with what was written, because it uses the same reader; a `← tool status: excerpt`
  line's excerpt fragments must appear in that row, and its tool *name* — which is never on a
  result row — is resolved through `tool_call_id` to the call it answers. A row that is JSON is
  also searched through its decoded string values, or an escaped `\n` in a tool result would read
  as a fabricated sentence. Anything not found is a `Violation` and `verify` exits non-zero.
  `[tN]` refs (an in-memory transcript) are counted as `unreferenced`, not blamed.
- **`compare` measures cost and retention against the transcript.** Compile wall clock,
  `middle_chars` (content plus tool-call arguments) versus the document, and its `share()` of the
  middle; then four tallies — files (paths), commands, error names, blocked entries — from
  `compact::facts`, which is `project()`'s own ledgers uncapped, not a second extractor. A
  missing fact is *reported* and does not fail: retention below 100% is the budget working, and
  it is the number `handoff_chars` has been waiting on since #13. Up to eight misses are named per
  ledger; a 1 000-fact ledger would otherwise print a second transcript.
- **What it does not do.** No provider call, no judgement pass, no write to the session, no
  attempt to compare against the old summary (there is none — #12 deleted it), and no opinion on
  whether a *good* handoff is good: it checks what the document says against what the transcript
  says, which is the part that can be mechanical.

Verified live on the lab install (mmNUC, `eclipse` 0.1.0 built from `7ff0fb9`, then upgraded to the
commit that added this): `verify --determinism` on a real stored session reported `2 passes:
byte-identical` and `40 fragment(s) re-read from their row, 0 violation(s)` in 0.39 ms; `compare`
reported `337 chars → 1164 chars (345% of the middle)` for a 6-message session — the document has
a floor, and the number said so instead of hiding it. The negative path is covered by tests, not
by hope: a fabricated word, a ref moved to the wrong row, a call line naming a tool that was never
called, and a result line naming the wrong tool each produce their own violation (`11` tests in
`compact::verify::tests`), and a JSON-encoded tool result is checked without a single false alarm.

**At scale, first numbers (504-row fixture session, 84 turns of file+shell work, seeded through
`SessionStore::append` so `seq` and the FTS index are the real thing).** The middle is 378
messages / 33 102 chars. *Before* the fitting-order decision below, and after it:

| budget | document | compile | log rows before → after | retention before → after |
|---|---|---|---|---|
| 4 000 | 3 790 (11% of the middle) | 27 ms | 1 → 8 | 52/189 → 35/189 |
| 6 000 (default) | 5 783 (17%) | 16 ms | 3 → 15 | 98/189 → 56/189 |
| 8 000 | 7 690 (23%) | 28 ms | 19 → 21 | 98/189 → 89/189 |

Byte-identical on two passes; zero log violations at every budget (128/240/336 fragments re-read
from their rows). The compile is no longer free in the "sub-millisecond" sense — it is 16–28 ms for
a 378-message middle, because the fitting loop re-renders the document once per entry it gives up —
but it is still no provider request and no token, and a stored handoff is reused rather than
recompiled.

**Read the retention column carefully: it went down, and that is not the same thing as the document
getting worse.** The metric counts identifiers found in the text, and this fixture's identifiers are
nearly interchangeable (63 files, 63 commands that differ only by a number). Enumerating 45 of them
scores well and helps a reader barely at all; 15 indexed rows tell a model *where* it can look for
everything. A single number cannot settle index-versus-enumeration, which is why the order was
decided by precedent (below) and the numbers are reported together rather than cherry-picked.

One caveat, on record: the two things `--determinism` exists to catch — a compiler that drifts
between runs, and a log line that cites a row it does not match — cannot be produced by this
build, so the CLI's non-zero exit paths are exercised by the unit tests' tampered documents rather
than by a live failing run. That is the honest description of the coverage.

**Not delivered, and why.** The comparison numbers against the *old* summary path are not
produced, because that path no longer exists; #12 replaced the A/B with "against the transcript".
Nothing in 22d changes the defaults (#13): the numbers needed to argue for a different
`handoff_chars` now exist to be collected on Eclipse's own long sessions, which is a usage
question, not a code one.

**Decisions this needed from Max before 22c (answered then, superseded by #12):** `context_summarize` is kept, default
off, as the A/B reference; the defaults stay `compact_at 0.85`, `protect_last_n 20`, handoff budget
`0.06 × window` clamped 1 500–8 000 tokens until 22d has numbers on Eclipse's own sessions.

## M15 — Structured output

**Wanted:** `agent.prompt_typed::<T>(p)` equivalent: send `response_format: {"type":
"json_schema", ...}` built from `schemars` (or from a JSON file, so plugin tools can reuse the
same schema), parse the reply, and on a parse failure retry once with the serde error as
feedback. Config: `[agent] output_schema = "schemas/plan.json"` for a default, and a per-run
override.

This is what makes a `memory` tool (M2) and a planning step trustworthy: a tool that
receives `{"entries": [...]}` does not need to parse prose. Backends that ignore
`response_format` must degrade to "parse anyway, report the failure" — never to a silent
empty value.

Done when: a typed prompt round-trips a struct against llama.cpp; a backend that ignores the
schema still yields a parsed value or a clear error; one retry with the serde error happens
exactly once and is visible in the readout.

## M21 — `execute_code` and the tool bridge — DONE

**The gap.** A script the agent writes could read files and run programs, and that was all. Every
*decision* it wanted to make with a tool — patch this, search that — had to come back to the model
as a round trip that re-sent the conversation. Twenty files meant twenty turns and twenty full
prompts.

**The shape.** `tools_bridge.rs` listens on a Unix socket in a per-run 0700 directory, exports
`ECLIPSE_TOOL_SOCKET`, and answers one JSON line per connection. `eclipse tool <name> '{json}'` is
the client, so any language can reach it. `execute_code` is the tool that writes the program: a
temporary file in the scripts directory, run from the **workspace**, deleted afterwards — `script`
is for a program that earns a name, and this is for the other half.

**The rule that keeps it honest.** A call through the bridge calls `dispatch_scoped`, so the tool
named faces `disabled`, its policy, the hooks, the approval prompt on its own `describe_call`, and
the output cap. The bridge is a transport; the only thing it adds is that the caller is a program.
That is also why there is no separate "trusted script" mode to get wrong later.

**Why the wait is a `select!`.** `wait_serving` awaits `accept()` and `child.wait()` together and
serves requests inline, so the registry and the run scope stay *borrowed* — no `Arc` back into the
registry, no cycle. `tools::spawn` is the split of `run_to_completion` into start-and-wait, so the
one place that decides a child gets no stdin, its own process group and `kill_on_drop` still does,
whichever way it is waited for.

**Two things a real model found that a test would not have.** First, `eclipse` was not on the
child's `PATH` — the binary was being run from `target/debug`, so `eclipse tool` was "command not
found" and the model fell back to one call per file, exactly the thing this was built to avoid.
`path_with` now puts the running binary's own directory on `PATH`. Second, `execute_code` ran in
the scripts directory, so a program that wrote `notes.txt` put it somewhere no user would look.
It runs in the workspace now.

**Deliberately not done:** `shell` has no bridge (a shell command is a shell command; giving it
one would make `shell` the way around `script`'s approval). No streaming of a program's stdout
to the user mid-run. No bridge for plugin tool processes — a plugin's subprocess could have one,
but nothing has asked for it.

## M20 — Deferred tools — DONE

**The problem, in one number.** Every tool in the request is described on every turn. Ten
built-ins is a few hundred tokens; an MCP server that registers forty is a few thousand, paid
whether or not the model calls anything, and the model's attention on the one tool it wants is
diluted by the thirty-nine it does not. M7 is next, and M7's whole point is other people's tool
sets.

**The shape.** `[tools] deferred` marks a tool deferred: still registered, still callable, not
described. `tool_search` finds one by keyword, `tool_describe` gives its arguments, `tool_call`
runs it. `ToolRegistry::defer` runs where `disable` does — after everything is registered,
because a plugin tool's name is not known until plugins load — and registers the three **only if
something was actually deferred**, so a configuration that defers nothing carries no extra tools.

**Why `tool_call` is a router and not a second door.** It dispatches through
`ToolRegistry::dispatch_scoped`, so the named tool faces `[tools] disabled`, the policy, the
`before_tool` hooks, the approval prompt on its *own* `describe_call`, and the output cap — the
same funnel the loop uses. It gets the registry from `CallScope`, filled in with `&self` by
`dispatch_scoped`; a tool holding an `Arc` back to the registry that owns it would be a reference
cycle in the one place a leak keeps every plugin alive. It refuses itself as a target, the single
name that would nest without bound.

**Why all three default to `allow`.** None has a side effect of its own, and the thing being
approved is the tool on the other side of the call. Asking twice for one side effect trains the
user to hold down Enter, which is how an approval prompt stops being read.

**The search, and the failure that shaped it.** Four tiers: the whole query in the name; every
word in the name; every word in the description; *some* words, ranked by how many. The last tier
exists because of what a real model did: asked to edit a file with no edit tool in its list, it
searched for "edit file", no tool's description contained both words, and it got nothing back —
so it concluded there was nothing. Ranked partial matches beat a clean empty result, because the
model can always narrow a list and cannot widen a void.

**Deliberately not done:** no wildcard beyond a trailing `*`; no per-turn cache of what the model
has already described (it re-reads a schema when it forgets, which is cheap and needs no state);
no dashboard view of deferred tools; `tool_search` does not consider a tool's parameter
descriptions, only its name and description.

## M19 — Slash-command completion — DONE

Max's request, kept as written: typing `/` opens the list of commands, the arrow keys move through
it, Enter takes the highlighted one and Tab fills it in; `/ne` then Tab completes to the single
match when there is exactly one and shows the still-matching commands when there are several.
Before it, the set was discoverable only through `/help`, and the command set lived in three
places that had already drifted (the REPL's help named four commands, the interface's seven).

Design, as built:

1. **One table** (`crates/eclipse-core/src/commands.rs`): `COMMANDS` with name, aliases, argument
   hint, help line and which front end has it. `lookup`, `matching`, `complete`, `parse` and
   `help` are derived from it; the REPL's and the interface's `/help` are generated.
2. **Plain REPL:** Tab completes the command word through a `rustyline` `Completer`; several
   candidates are listed. Nothing outside the command word is completed.
3. **TUI:** `/` opens a menu above the line; `↑↓` (`k j`, `⇧Tab`) move, Tab fills, Enter runs,
   Esc closes, a typed character re-filters; Tab on `/prefix` fills a unique match or opens the
   menu on several. An approval, then the session picker, then the menu own the keyboard in that
   order.
4. **Drift is a test, not a convention:** every command the table gives a front end must be
   handled there, and each front end must refuse near-misses the table does not list.

## M19 state

Landed: the table, the REPL completer, the TUI menu, generated `/help`, and the two drift tests.
Behaviour in `docs/USER.md` → "The REPL" and the interface's *Commands*; design in
`docs/TECHNICAL.md` → "One command table".

**Not delivered — and why.**

- **`/clear`, `/resume` and `/model` in the plain REPL.** The table marks them `Front::Tui`: the
  REPL has no screen to clear and no picker to open, and guessing at plain-text versions here
  would leave half a feature. The REPL now says "only in the full-screen interface" instead of
  "unknown command". Giving it versions is a separate change; flipping each row to `Both` and
  adding the REPL arm is all the table needs, and the drift test fails until it is done.
- **Argument completion** (`/model <name>`, a session id). The candidates need the endpoint or
  the store, which a key handler must not call, and `complete` returning `None` after the command
  word is the deliberate edge. It is where completion stops being cheap, as the request said.
- **A menu in the plain REPL.** `rustyline` lists candidates and nothing more without custom
  drawing; that is the "propose" half and it is all that was asked of it.
- **The menu was covered by tests before it was looked at.** It has key-map tests, a `TestBackend`
  draw at several sizes down to 3×3, and row/width tests; it has since been driven by hand in a
  pty at 100×30 — `/` drew the bordered *commands* list with all eight rows, two `↓` moved the
  mark to `/model`, `Tab` filled it in without running it, and `Enter` ran it.

**Decisions to keep.**

- **Dispatch stays a `match`** on the canonical name, behind `commands::parse`, with the drift
  tests holding it to the table; a table of closures needs one context type for two front ends
  that need different things from it. A dead arm for a word not in the table cannot run, and the
  tests cannot see it.
- **An alias completes to the alias** (`/qu` → `/quit`), and a command with an argument gets a
  trailing space when it is filled in.
- **`k` and `j` move the highlight** while the menu is open, as specified, so a future command
  starting with either cannot be filtered into by typing it; `esc` and retype works. Revisit if
  one is added.
- **Any key the menu does not use closes it and does its usual job**, so it never traps a key.
- **A paste never opens it**: `Paste` goes through `insert_str`. A terminal without bracketed
  paste delivers a pasted `/` as a key, which is indistinguishable from typing it.
- **The picker and the approval order was swapped** in `act` (approval first) to match the
  stated ordering; the two cannot both be up in practice, so no behaviour changes.
- **In the REPL, Tab with nothing to complete rings the bell** (`rustyline`'s behaviour once a
  completer is installed); before, it was silent. Text is not touched either way.

## M23 — Sessions you can manage

**Where this stands:** half of it exists. The CLI has `sessions list`, `show`, `search`, `delete`,
`rename`, `prune` and `export`. The dashboard has `GET /api/sessions`, `/api/sessions/:id` and
`/api/search` and nothing else — so the one place a person actually reads sessions is the one place
they cannot tidy them. **Pinning exists nowhere.**

What it needs:

- **`pinned` as a field on the session**, not a title prefix and not a separate file. Pinned
  sessions sort first in `sessions list`, in the `/resume` picker and in the dashboard, and survive
  `prune` (a prune says how many it kept out of reach because they were pinned).
- **The four actions in the web**: rename, pin/unpin, delete, copy id. Each is a `POST` on the
  existing guard — the same `X-Eclipse-CSRF` header `/api/model` already sends — and each calls the
  same store function the CLI calls, so a rename in the browser is a rename in the terminal and
  there is no second write path to drift.
- **Delete is the whole session**: transcript, title and memory, exactly what `sessions delete`
  does today. No trash can: a soft delete means every query needs to remember to exclude it.
- **Not in scope:** editing a transcript, merging sessions, folders or tags. Pin is the whole
  ordering story.

**Done when:** a session renamed in the dashboard shows its new title in `sessions list` and in
`/resume`; a pinned one is first in all three surfaces and untouched by a `prune` that would
otherwise take it; delete removes all three records; and every one of those writes is refused
without the CSRF token, pinned by a test. Size **S–M**.

### M23 state — what landed

**Done.** Pinning exists in one column and one ordering rule; the three writes are in the
dashboard on the guard that already protects `/api/model`, and each calls the store function the
terminal calls.

- **`pinned` is a column on `sessions`** (`INTEGER NOT NULL DEFAULT 0`), not a title prefix and not
  a sidecar. `SessionInfo.pinned`, `SessionStore::set_pinned(id, bool)`. `list()` orders
  `pinned DESC, updated_ms DESC, id DESC` — and because `sessions list`, the `/resume` picker and
  the dashboard all list through `list()`, that is one rule in one place. `-c` sorts by
  `updated_ms` on purpose: "the most recently used", not "the top of the row".
- **The migration.** `Db::open` adds the column with a `PRAGMA table_info`-guarded `ALTER TABLE`.
  `CREATE TABLE IF NOT EXISTS` says nothing about a table that already exists, so a database from
  0.4.1 would have kept opening and failed later with "no such column" on somebody's real state
  directory. `a_database_from_before_pinning_gains_the_column_in_place` writes the release schema
  by hand and then pins the row it finds.
- **A pin outranks retention, and a prune says so.** `prune_candidates` returns a `PrunePlan`
  (`candidates`, `pinned_kept`); `AutoPrune::Pruned` carries `pinned_kept` too. `sessions prune`
  prints `N pinned session(s) were out of reach`, auto-prune appends `; N pinned kept`. The pin
  sits *inside* the ageing ranking rather than being lifted out of it, which is what `-s` and
  `auto_prune`'s `protect` have always done: `keep-count 1` with two sessions keeps one session,
  and if that one is pinned the prune removes nothing rather than removing two.
- **CLI:** `sessions pin <id>` / `sessions unpin <id>`, and `sessions list` marks a pinned row
  `★`. **TUI:** the `/resume` detail line says `pinned` after the message count, so an old
  session above a newer one is explained rather than looking like a bug.
- **Web:** `POST /api/sessions/:id/rename|pin|delete`, each 404 on an unknown id and 400 with the
  store's own wording for a title it refuses. The page shows the actions on hover (pin/unpin,
  rename, copy id, delete), the row carries `★`, and the list is rebuilt from `GET /api/sessions`
  after every write and at the end of every run — built with `createElement`/`textContent`, so a
  title a person typed is never markup. `rename` uses the browser's own prompt; `delete` asks
  first; `copy id` uses the clipboard and needs no token because it changes nothing.
- **Tests:** the store (`a_pinned_session_sorts_first_and_is_never_a_prune_candidate`, the
  migration test), the CLI end to end (`sessions_pin_puts_a_session_first_and_out_of_a_prune_s_reach`
  — pin, prune, unpin, prune), and the dashboard (`a_rename_in_the_dashboard_is_the_rename_the_terminal_reads`,
  `a_pin_in_the_dashboard_puts_a_session_first_and_keeps_a_prune_off_it`,
  `deleting_from_the_dashboard_takes_the_transcript_title_and_memory`,
  `every_session_write_is_refused_without_the_csrf_token`,
  `a_session_write_names_an_unknown_session_rather_than_creating_one`).

**Deliberately not done.** No export from the web (a binary download is a different job), no
multi-select or bulk delete, no tags or folders. `rename` and `delete` are not keyboard shortcuts;
they are buttons on a row that already does one thing on click. There is no undo: delete is the
whole session, because a soft delete is a query every later reader has to remember to exclude.
**The "archived" flag that used to be ruled out here on that principle exists now (`#240`), and the
reason it is not the same thing is the reason the objection was worth answering**: an archived
session keeps every message and stays in `sessions search` — the only query that has to know is the
list, and the one filter that asks for it — where a soft delete would have made `search`, the
recall block, `show`, `export` and every future reader remember a flag. A web title is not marked as web-written, and
nothing records which surface last touched a session.

## M24 — Settings in both surfaces, and `eclipse doctor`

**Where this stands:** `eclipse config` can `init` a starter file, print its `path`, `show` the
effective result (API key redacted) and `check` the keys nothing reads. It cannot **change one
key**. Every setting is a file edit, which is why the answer to "how do I change X" is a document
rather than a keystroke — and why a typo is found by a command nobody runs.

What it needs:

- **One `config set key = value` (and `--unset`)**, validated by the *same* schema `config check`
  already derives by serialising the loaded config back to TOML — the setter and the checker cannot
  disagree, because there is still only one list of key names. An unknown key is refused by name and
  points at the table that does read it, which is what `check` already prints for `api_key` under
  `[web]`.
- **A settings pane in the TUI** over the keys this build knows: current value, whether it is the
  default, and whether changing it needs a restart. A setting that only takes effect on restart says
  so at the moment it is saved instead of leaving someone to wonder.
- **A settings page in the web**, the same table over the same API. Secrets are never rendered —
  `set` or `unset`, never the value — and the page is behind the same token and CSRF guard.
- **`eclipse doctor`**: reach for each thing that can be wrong, and one line per finding with the
  command that fixes it. The model endpoint answers? `bwrap` present when the isolate mode needs it?
  the scripts directory writable? every plugin, skill and profile manifest loadable? the session
  database sound? `--fix` applies the safe repairs (create a missing directory, restore a permission,
  rewrite a malformed state file from its backup, clear a stale lock).
- **A broken thing gets disabled, not re-reported.** A plugin, skill or profile that fails to load is
  turned off in the config with the reason recorded, so the next run starts clean and says what it
  skipped; `doctor --enable <name>` puts it back. That is Max's rule — "broke one, it can
  automatically disable" — and it is the difference between a service that limps and one that works.

**Done when:** every key in the sample config can be read and written from the TUI and the web, and
  a value the loader would reject cannot be saved; a deliberately broken plugin is found by
  `doctor`, disabled by `doctor --fix`, and the following run starts without it and names it; and
  `doctor` on a healthy install prints one line and exits 0. Size **L**.

### M24 state — what landed

**Done, on `feat/m24-settings-and-doctor`, five commits.**

- **24a — one catalogue, and `config set`.** `Config::settings()` derives the list of keys, their
  values, their defaults and whether a key holds a secret from the config itself, so `config keys`,
  `config set key value`, `config unset key`, `/settings`, `/set`, the dashboard's `/api/settings`
  and `doctor` all read one list. A write is **proved before it lands**: the edited text is parsed
  again and refused if the loader would reject it, and the key is refused by name with a
  did-you-mean list when nothing reads it. Comments in the file survive, because the write edits text
  rather than re-serialising the document. `unset` comments the line out, so the default comes back
  and the value is still there to read.
- **24a, the bug it found:** `is_secret_key` matched any key containing `token`, so
  `context.window_tokens` — a count — was redacted. A secret is a credential, not a word.
- **24b — `eclipse doctor`.** Probes: config loads, provider answers (`--offline` skips it), layout,
  permissions, the session database and full-text search, stale locks, plugins, skills, and whether
  the shell isolation the config asks for is available on this machine. Every finding carries the
  command that fixes it; `--fix` applies the repairs that need no judgement (create a directory,
  restore `0600`, clear a lock whose holder is gone, disable a plugin whose directory is missing) and
  then re-reads, so the summary describes the state it leaves. `--strict` exits 1 on warnings,
  `--json` is one object, `--enable NAME` puts a plugin back. A config that does not load is the first
  finding rather than a refusal to run — a doctor that will not diagnose the thing it exists for is
  useless. A broken *skill* is named and left alone: there is no `[skills] disabled` list, and
  inventing one would be a key with one reader. `session::stale_locks` is the counterpart of
  `held_locks`: a lock file whose flock is free is one whose holder died.
- **24c — two terminal bugs, one class.** `ratatui::init()` does not enable mouse capture or
  bracketed paste, and both omissions were visible bugs. Without capture the wheel arrives as an
  arrow key, and ↑/↓ walk the prompt history — so the wheel scrolled the command line instead of the
  transcript. Without bracketed paste every newline in a paste arrives as `Enter`, and `Enter`
  submits — so pasting a prompt with a blank line in it produced a dozen "a run is in flight"
  refusals. Both modes are on now, unset before `restore()`; the wheel scrolls three lines a notch
  and stops following the tail; a short single-line paste goes into the line and anything longer or
  multi-line becomes `[Pasted #1: 4 line(s), 96 chars]`, kept aside, put back on submit, and deleted
  whole by backspace.
- **24d — `/settings` and `/set` in both interfaces.** One module (`settings_cli`) so the full-screen
  interface and the plain REPL answer with the same words. A secret shows as `(set)`/`(not set)`.
- **24e — the dashboard.** `GET`/`POST /api/settings` behind the login and CSRF guard, reading and
  writing the file on every request (the file is what the next run loads), with a panel that filters
  and edits one key at a time; rows are built as text, never as markup, and a secret's value is
  `null` in the answer.

**Not done, on purpose:** a broken plugin is disabled by `doctor --fix`, but a *malformed state file*
is not rewritten from a backup, and there is no `--repair-json`-style recovery — the finding says the
transcripts are still on disk and stops. Restart notices are per-key text (`setting.applies`), not a
prompt.

**Done when (from the plan), checked:** every key in the sample config is readable from `/settings`,
`config keys` and `/api/settings` (63 keys), and writable from all three; a value the loader would
reject cannot be saved (the write re-parses before it lands); a deliberately broken plugin is found,
disabled by `--fix`, and the next run starts without it; `doctor --offline` on a healthy install is
quiet and exits 0.


## M25 — The gateway: one process that stays up

**Decided (19 below): one process, one systemd user unit, `eclipse-gateway.service`, and the same pid
serves the OpenAI-compatible API and the web UI — the shape Hermes proved, verified on this machine:
one `hermes` pid holding both `:8642` and `:9121`.**

**State (2026-11-30): partly landed.** The endpoint and the scheduled check are in the
process; the systemd unit is in the CLI; the health readout is extended; the cron timer keeps
its own unit. Deliberately not in this slice: channels as plugins (M25's last bullet) and a
`--repair` path for a stopped model endpoint — both keep the shape, deferred to a later slice.

What landed, in one commit set:

- **`POST /v1/chat/completions`** in the same router as the dashboard: bearer-only (the same
  `web.auth_token`), fresh session per call, `DenyAll` approvals, streaming refused (`stream:true`
  → 400), `model`/`max_completion_tokens`/`max_tokens` accepted and ignored rather than mis-mapped
  onto the iteration budget. The conversation is flattened into one prompt with roles told to the
  model; the system message becomes its prefix.
- **`eclipse gateway` in the CLI**: `run` (execs the sibling `eclipse-web`), `install` (writes the
  user unit, `Restart=always`, `RestartSec=5`, enables it, prints how to read its log), `stop`
  (disable + `--now` — a deliberate stop stays stopped), `uninstall`, `status`.
- **`[gateway] check_interval_hours`** (default 6, `0` = off): the dashboard runs
  `eclipse upgrade --check` on a schedule and logs the verdict. Never installs — a version
  change is a decision, and the gateway is not the place to make it. In-process, so a wedged tick
  cannot take the dashboard down with it.
- **Health in one place**: `/healthz` reports the cached model probe (`model_reachable`, null until
  the first probe, refreshed every 60 s so the endpoint is a read) and `cron` (failed jobs, last
  tick). Cron keeps its own unit.
- The config catalogue gained one key: `gateway.check_interval_hours`.

What it needs:

- **One binary that stays up** and serves both surfaces from one pid: the existing dashboard router
  plus an OpenAI-compatible endpoint, so an external client (Open WebUI, a script, another agent)
  talks to the same runtime the CLI does instead of to a second copy of it.
- **`eclipse gateway install`** writes `eclipse-gateway.service` (a **user** unit, `Restart=always`,
  and the exit status that means "do not restart me" so a deliberate stop stays stopped), enables
  it and prints how to read its log. The cron timer keeps its own unit: a wedged tick must not take
  the dashboard with it.
- **The upgrade check on a schedule**, reporting the commit or tag it found and never installing
  silently — a version change is a decision, and the gateway is not the place to make it.
- **Health in one place**: model reachable, dashboard up, last tick recent, jobs that failed since
  the last check. That is what `doctor` (M24) reads when it runs, and what the dashboard shows as one
  line.
- **Channels later, as plugins.** Telegram first, WhatsApp after; each is a long-running plugin
  speaking the M7 process protocol into the same runtime — a way in, not a second brain.

**Done when:** `eclipse gateway install` leaves a service that survives a reboot and a crash;
`systemctl --user status eclipse-gateway` shows one pid serving the dashboard and the API; a stopped
model endpoint is reported by health and by `doctor` rather than by a timeout in the middle of a
conversation; and a scheduled upgrade check logs what it found without changing anything. Size **L**.

## M26 — Cross-session recall: the archive as memory

**Why it exists.** Max, 2026-11-29: *"cross sessions should feel like memory the way Hermes does
it. computational search cross sessions."* He was right that it was not there, and the reason is
worth keeping: `session_search` already searched every session, but only when the model chose to
ask, and its `query` shape without a session answered from the *current* session — so "3 other
sessions had matches" named none of them and the pointer was a dead end. The mechanism existed;
the reach did not.

**What it is.** Two halves, both computed, neither one a model call:

1. **`recall-sessions`, an `on_completion_call` hook, on by default.** Before the first model
   request of each prompt it searches this profile's archive for the prompt's content words and
   injects the closest earlier sessions as a labelled document ahead of the conversation. One
   row per session, scored by how many of the prompt's terms the row holds, capped by
   `results` and `budget_chars`, silent when there is nothing. The gate is that the newest
   message is the user's: once per prompt, never again for that prompt's tool round-trips.
2. **`session_search` with an archive shape.** A `query` with no `session` searches every session
   and answers with the sessions that matched — id, title, age, row — so the model can follow a
   pointer instead of being told one exists. Naming a session narrows it, and a miss still lists
   which other sessions matched.

**Done when:** a fact that exists only in an earlier session's transcript is in the first request
of a new session, with the session named and the way to read around it; the hook fires once per
prompt; a prompt with no match, or one shorter than `min_query_chars`, changes nothing; the
injected text never exceeds `budget_chars` with its pointer included; the archive search names
every session it matched; and a run with the hook off cannot answer from an earlier session when
the lookup tools are disabled too. Size **M**.

### M26 state — what landed

**Done, and verified twice: by test and by hand against the local model.**

- `hooks::RecallSessions` with `RecallSettings { results, budget_chars, min_query_chars,
  include_this_session }`, `SHIPPED` carrying it, `describe()` naming both hooks in `config show`,
  and the starter config documenting the knobs. It is **not** in `DEFAULT_ORDER`: the section above
  was written when it was, and a new session carrying the previous topic turned out to be the
  wrong trade — see "Why recall is not a default" in `docs/TECHNICAL.md`. `hooks::from_config`
  now takes `&SessionStore` — the one builder, so a hook cannot invent its own state directory.
- `recall_terms` (content words, stopwords, dedupe, ten max) is a public function with its own
  test: it is the part that decides what the archive is asked, and it must be the same answer
  twice for the same sentence.
- A shared `session::ago_words` renders "3d ago" for both the hook and the tool, so the two
  surfaces cannot spell an age differently.
- `session_search`: `query` without `session` is archive-wide (at most three rows per session, so
  one chatty conversation cannot fill the list), names each session with its title and age,
  marks a hit in the running session `this session`, and closes with the way to read around a
  row. A named session that misses lists the sessions that matched instead of counting them.
- **Tests.** Hook: injects an earlier session and not the current one; `include_this_session`
  brings it back; a short prompt and a tool round-trip both proceed untouched; no match is
  silent; a budget that cannot fit the heading and the pointer injects nothing, one that can
  never exceeds it; a setting out of range is refused with its bounds. Tool: archive-wide search
  names every session it found; a narrowed search still names the others. End to end
  (`tests/hooks_wiring.rs`): a real `Agent` from a real config puts an earlier session in the
  **first** request and injects it exactly once.
- **By hand, on the local model** (`inkling-2-mini` on `:18045`, two scratch profiles): with
  `shell`, `memory`, `session_search`, `script`, `fetch` and `execute_code` all disabled, a
  prompt asking for a code that only exists in an earlier transcript is answered correctly, and
  stderr carries `note: recall-sessions added 2 excerpts from 2 earlier session(s)`. The same
  blind setup with `order = ["redact-secrets"]` answers *"I don't have a vault or its unlock
  code"* — which is what makes the first run mean something.

**Deliberately not done.** The rest of Hermes' shape set: lineage dedup (two compressions of the
same conversation are not two conversations), demotion of automation sources so a busy `cron`
job cannot crowd out the user's own sessions, adaptive hydration (only the top hit carrying a
full bookend window), and a browse-recents shape. Also not done: recalling memories *written* by
the `memory` tool rather than rows of transcripts (different store, different budget), and any
ranking by embeddings — FTS plus term overlap is what fits inside a hook that runs on every
prompt. `recall-sessions` has no per-turn "why" in the transcript: its note is on stderr, and the
injected block itself says which session and row each line came from.

## M27 — The mouse owns what capture took

**Why this exists.** `EnableMouseCapture` bought the wheel and silently took two other things:
selection and the right-click menu. The user's report was exactly that — *"mouse copy and paste is
super weird"*, with the terminal's own paste (`shift+insert`) the only route that worked.

**Done.** Drag-select over the drawn lines, with edge scrolling; a button-2 menu (Copy / Paste /
Clear selection) placed at the click and clamped inside the frame; `shift+ctrl+c` to copy and
`ctrl+v`/`shift+ctrl+v` to paste; `tui/clipboard.rs` reading and writing through `wl-copy`/`wl-paste`,
`xclip`, then `xsel`, and falling back to OSC 52 with a note that says which route ran. A drag no
longer copies on mouse-up: the selection stays lit until something is done with it. `shift+drag` and
`shift+insert` are untouched, so the terminal's own selection and paste still work.

**Verified by hand, in a pty** (`xterm-256color`, 100×30, fake provider): a drag over the echoed line
selected 14 characters, button 2 drew the box, a click on Copy emitted
`ESC ]52;c;ICAgICAg4paE4paE4paE4paE4paE4paEICA= BEL` and noted *"copied 14 character(s) to the
terminal's clipboard (osc 52; the terminal may refuse it); no clipboard tool worked (xclip: exited
with exit status: 1)"* — which is the shape of the bug it replaces: on a headless box `xclip` exists
and has no X server, and a terminal that refuses OSC 52 does so in silence.

**Deliberately not done.** No app-side scrollback of the selection beyond the screen; no clipboard
history; no middle-click paste (that is the terminal's, and it stays the terminal's); plain `ctrl+c`
is not a copy — a terminal that folds `shift+ctrl+c` into `ctrl+c` cancels rather than copies, which
is why the menu is the route that always works. `ctrl+v` is bound as well as `shift+ctrl+v` because
the legacy keyboard protocol encodes them identically.

## Later — asked for, not scheduled

Not milestones. Nothing here has a design yet, none of it blocks the order above, and all of it
is a request rather than a plan: kept so it is not lost in a chat log.

- **The auxiliaries: browser, audio — and a setup wizard that walks through them.**
  (Sight is done: `[vision]`, `#346`. Search is done: `[search]` plus `web_search` in `#644`,
  offered by `eclipse setup` behind a real probe and re-probed by `doctor`. Audio — transcribing
  a file and speaking the answer — is `#648`; the browser is still nothing.)
  After `eclipse` is installed it must be usable, which today still means things it cannot do:
  drive a page (no clicking, no logging in), and take a sound file as input or give one back.
  Each of those is a *client* for something a self-hoster already runs — a browser container, a
  TTS/STT endpoint — so the shape is a tool plus a connection, not a new dependency.
  **Max, 2026-11-29: the first-run setup — `config init` — must become a wizard that walks
  through every piece that is supposed to be connected or configured, and offers the local one
  first**, not a file with commented keys and a hope. So the milestone has two halves that ship
  together: the connections (search, vision, browser), and the walk-through that finds, tests
  and records each one, with the probe result written down so `config check` can report drift
  later. A connection that cannot be reached is said out loud at setup time, not discovered
  mid-task. Order: search first (shipped), then vision, then the browser (heaviest, and the one
  that needs a container). Not scheduled.

- **The rest of `session_search`, Hermes-shaped.** M26 closed the two halves that mattered —
  the injected recall and archive-wide discovery. What remains of Hermes' shape set is lineage
  dedup (a session compressed twice is one conversation, not two), demotion so an automation
  source cannot starve the user's own sessions, adaptive hydration (only the top hit carrying a
  full bookend window), and a browse-recents shape. Each is a ranking refinement on a mechanism
  that now exists; none is scheduled.

- **Eclipse knows how to use and extend Eclipse.** The user should be able to ask the agent
  how to use or extend Eclipse — its features, configuration and plugins — and get a real
  answer, not a hallucination. Hermes does this with its skills (a `SKILL.md` per tool/topic,
  loaded by name, injected as an index) plus a docs-adjacent tool and guidance sentence.
  Eclipse already has the skills mechanism and a docs tree; what it lacks is an in-repo
  entry point a model can use: a `docs` tool (or a skills index over the docs tree) that
  answers "how does X work here" against the shipped tree — features (`eclipse tools list`,
  `eclipse context show`, `eclipse scripts`), configuration reference, the MCP and plugin
  kinds, hook authors' guide. The docs must also be **checked against the tree** rather than
  trusted: an answer that says `eclipse setup` writes files it does not write is worse than
  silence. Not scheduled; needs a shape decision (tool vs skill index) first.
  Max, 2026-11-29.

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
8. **No `rig-core` dependency.** Its concepts, not its code: we keep our own loop, our own
   tool registry and our OpenAI-compatible wire with pluggable profiles. The study and the
   reasons live in [RIG-STUDY.md](RIG-STUDY.md).
9. **No vector store, no embeddings, no RAG in core.** Retrieval is FTS5 and grep. If semantic
   recall is ever wanted it arrives as a plugin, not a crate.
10. **Hooks are policy, not authorization.** A guard makes a bad call hard; the tool, the plugin
    process or an OS sandbox is what makes it impossible. Never describe a hook as a sandbox.
11. **Loop behaviour is data, not an edit.** After M9, a new policy is a hook or a config key.
    A change to `runtime.rs` that hardcodes a rule is the thing this list exists to prevent.
12. **One compaction: compute plus model, and nothing else.** Max, 2026-11-29 (supersedes the
    earlier "summary is opt-in" decision of the same day): there is exactly one way a trimmed
    middle is described. `provider.context_summarize` is **deleted** — key, code, schema field and
    wire field — not kept behind a flag, because a second description of the same middle is a
    second chance to disagree with the transcript and a second thing to maintain. The compile
    half is deterministic and cannot invent; the model half is the judgement pass, **on by
    default** (`[context] judge`), one bounded call per dropped range. Compaction is **automatic**
    (at `compact_at`) and **manual** (`/compress`, alias `/compact`). 22d's `compare` therefore
    has no A/B reference left: it measures wall clock, size and fact retention against the
    transcript, which is the honest baseline.
13. **Compaction defaults are 0.85 / 6 turns / 6000 chars.** The 20-turn tail was Max's 2026-11-29
    decision, held open until 22d had numbers from Eclipse's own sessions. It has them (2026-12-09):
    session `1796819126949-1689556-0` reached 286K of a 328K window at 87% with nothing compacted,
    and after a manual `/compress` — 12 turns and 222 messages replaced by a 5 933-char handoff —
    it was still 234K, because the twenty newest turns were 175 519 estimated tokens on their own
    (turn 27 alone: 74 552, from twelve tool calls). That session's last six turns are 34 558. The
    rail and `handoff_chars` stay: 0.85 is where a person notices, and 6 000 chars of handoff
    compiles to ~1.5K tokens against a 34K tail.
14. **The Session Log outranks the ledgers, and gets 40% of the budget.** Decided 2026-11-29 on
    precedent plus a number, not taste. In the old order the log was the first thing the budget
    ate (378 dropped messages → 3 rows at the 6 000 default) while `## Blocked` kept 1.5 K chars.
    Now: the prose shrinks to `budget − 40%` (three entries per ledger kept, then one, then the
    droppable sections and the verbatim block), the log's marker paragraph under pressure becomes
    one line, and **only then** are log rows given up. The prose is never given less than half the
    document either, so the split cannot run away in the other direction.
    - **Hermes, read from its source** (`agent/context_compressor.py`): `## Detailed Session Log`
      carries its own ~4 000-token output budget ("this section is the detailed record; the
      sections above stay concise"), `## Anchor Index` is a mechanically extracted, LLM-free
      identifier list with its own 7 000-character budget ("exact needle facts cannot be
      paraphrased away… also a session_search map"), and a comment records recall collapsing to
      ~33% when that detail shrank to make room for prose. Its anchors are capped per category at
      80 files / 40 errors — generous caps, not a starvation diet.
    - **Rig** has no equivalent index: `CompactingMemory` puts a compressed view where the evicted
      turns were, and `TemplateCompactor` is the no-model-call version of the same idea. Silent on
      ordering, consistent with `compile` replacing the middle in place.
    - **What it cost, measured**: log rows at the 6 000 default went 3 → 15 on the 504-row fixture;
      the identifier-retention tally fell 98/189 → 56/189 because 45 near-identical command lines
      stopped being enumerated. Both numbers are in `## M22 state — 22d`; the second one is a
      metric that rewards enumeration, not a document that got worse.
    - **Not done**: shrinking `## Blocked` entries' length (each carries up to 240 chars of excerpt)
      or splitting the log into a fixed per-category cap like Hermes' anchor index. Both are
      follow-ups with numbers now.

15. **`shell` isolation is bubblewrap for namespaces and cgroups v2 for resource bounds: both
    probed, never bundled, never silent.** `process` by default — a private PID namespace
    (bubblewrap) plus a per-call cgroup v2 (`memory.max` via `[tools] shell_memory_max_mb`,
    `pids.max` via `[tools] shell_pids_max`, and `cgroup.kill` on exit, timeout and cancel), so
    memory and process count are bounded and nothing a command starts — including a double-forked
    daemon reparented to init — outlives the call, even if `bwrap` is absent. `fs` is opt-in:
    read-only `/`, the workspace and scripts directory writable, the hide list emptied, network
    optional, plus the same per-call cgroup ceilings. `off` is what came before (plain process,
    no bubblewrap, no cgroup). What happens without a mechanism is decided per promise: `fs`
    **refuses** without `bwrap`, because it promised a read-only machine and running anyway is the
    one outcome it exists to prevent; `process` without `bwrap` and either mode without a writable
    cgroup v2 hierarchy run with what is available and append one sentence to the result naming
    the missing mechanism, because a default that broke every command on a fresh machine would be
    an outage wearing safety's clothes. Shipping a static bwrap is a separate decision; a distro
    package that receives CVE fixes is the right first answer. Max, 2026-11-29; amended for
    cgroups v2 (`#242`), 2026-12-04.
16. **The dashboard stays loopback-only: one token, no TLS, no multi-user.** A LAN name or a
    proxy in front would need all three, so it is refused by design and an SSH tunnel is the way
    in from another machine. 0.3.1 hardened the request guard — writes carry a session CSRF token
    and a browser reporting `Origin: null` is no longer locked out of its own dashboard.
    Max, 2026-11-29.
17. **Providers are OpenAI-compatible only.** A native Anthropic or Gemini API is a
    provider-trait extension, not a patch in the request body. M8 stance, kept.
18. **Channels are the CLI and the web; plugins are command-only** — no WASM, no embedded
    scripting, no signing registry. A chat adapter, when it arrives, is a long-running plugin
    under M25, not a second runtime. M8 stance, kept.
19. **The gateway is one process in one systemd user unit** (`eclipse-gateway.service`), and the
    same pid serves the OpenAI-compatible API and the web UI — the shape Hermes proved. Cron keeps
    its own timer rather than moving inside, so a wedged tick cannot take the dashboard with it.
    Max, 2026-11-29.

## If this session is dead

```sh
cd /mnt/sandbox/projects/rust-agent
git pull --ff-only                    # repo: github.com/mmhorda/eclipse, branch develop
CARGO_NET_OFFLINE=1 ./verify.sh      # 2 003 tests, fmt + clippy, must be green
gh issue list --label audit --state open   # the queue, not a milestone list
```

Then read "Now" first: it says which release is in hand and which cluster is next, and *The audit
backlog* says what the queue is. Pick the first major in the next cluster and take it as one
branch, one pull request, one issue. Conventions to keep: `fmt` + `clippy -D warnings` clean,
every new behaviour with a test named as a sentence, docs updated in the same commit
(`docs/USER.md` for behaviour, `docs/TECHNICAL.md` for internals, this file for plan),
conventional commit messages, push to GitHub so nothing lives only in a session.

**Cutting a release** (the whole of it, in this order — a step skipped is a version that lies):
bump the workspace version in `Cargo.toml`, `Cargo.lock` and add the dated `CHANGELOG.md`
section; pull request `develop` → `main` (the branch policy refuses anything but `develop` or
`hotfix/*`), squash-merge on green; tag that merge commit `vX.Y.Z` and push the tag; wait for
`release.yml` to attach the tarball and `SHA256SUMS`; then `cargo publish` in dependency order —
**`eclipse-core`, `eclipse-web`, `eclipse-gateway`, `eclipse-cli`** — and read the four versions
back off crates.io. `eclipse upgrade` follows `origin/main`, so a tag anywhere else is artefacts
without an upgrade, which is what the workflow's ancestor check exists to refuse.

**Where a commit goes.** `develop` is the integration branch and `main` is what is released;
neither takes a direct push. A change is a short-lived branch (`feat/…`, `fix/…`, `docs/…`,
`chore/…`) with one topic, a pull request into `develop`, and a merge once `verify` is green.
`main` moves only by a pull request from `develop`, and the tag is cut on `main` after the
release workflow has attached the artefacts. Both branches are protected: a pull request is
required, `verify` must pass, force pushes and deletions are refused.


## Verification (`#1229`)

- Part A — the command: `eclipse verify` with a recipe at `.eclipse/environment.json`, the three
  verdicts, `--detect-only` / `--save` / `--json` / `--phase` / `--timeout`, and exit codes
  `0`/`1`/`2`/`4`. Engine in `eclipse-core/src/verify.rs`, door in `eclipse-cli/src/verify_cli.rs`.
- Part B — the gate (**shipped**): after a run writes files (`write_file`, `patch`), `verify` runs
  against the workspace it wrote into. A shell heredoc write is invisible to it, which is stated in
  `docs/TECHNICAL.md` rather than guessed at. `fail` means the run is not finished and the failing phase's
  output goes back to the model; `unverified` is stated in the report and never blocks. New config
  key `[agent] verify_gate = off|warn|block`, default `warn` — a wrong recipe on someone's tree must
  never brick daily work. A config key is a shape change: bump `CONFIG_VERSION` and write the next
  `tests/fixtures/starter-v<N>.keys` in the same commit.
- Not in either part: the `start` phase and its readiness poll, which a recipe may declare and
  which reports `unverified` until it is written.
