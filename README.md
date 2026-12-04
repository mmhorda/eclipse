<p align="center">
  <img src="assets/logo/eclipse-mark-256.png" width="128" height="128" alt="Eclipse">
</p>

# Eclipse

A self-hosted, sovereign personal AI assistant, written in Rust. It talks to **any
OpenAI-compatible chat-completions endpoint you configure** (a local server or a hosted
one), keeps your conversations in a single SQLite file on your machine, and gates every
dangerous tool behind an explicit policy. Inspired by multi-channel assistants such as
Hermes, but with no proprietary SaaS runtime, no telemetry, and no baked-in endpoints
or keys. The one request it makes that is not a model call or yours is a daily update check
(a `GET` for the latest commit, off with `[update] check = "off"`; see
[docs/USER.md](docs/USER.md#the-update-notice)).

> **Status: alpha.** The core loop, CLI, dashboard and every milestone in the plan work end to
> end; what is still missing is a specific, listed set — sandboxing for `shell`, published crates,
> multi-channel gateways, native provider APIs — see the honest list under [TODO](#todo).

- **Sovereign:** you choose the model endpoint; everything — config, sessions, memory, skills,
  plugins, workspace — lives in one directory you own (`~/.eclipse`).
- **Asking is a menu, not a quiz:** an `ask` tool raises an arrow-key menu — allow once, allow
  this tool for the session, deny — with the cursor resting on deny; a pipe gets the `[y/s/N]`
  line so scripts keep working.
- **Safe by default:** file reads are confined to a workspace and writes to the workspace and the
  scripts directory, with a path outside them refused by name; shell, `execute_code`, `script` and
  network fetches require approval unless you set their policy to `allow`. File writes are already
  `allow` inside those two directories — the confinement is what makes that safe.
- **Stoppable:** Ctrl-C (CLI) or Stop (dashboard) ends a run and keeps your prompt — the model
  request is dropped, a running command and everything it started is killed, and a subagent stops
  with its parent; one session is never run by two processes at once.
- **Extensible without a fork:** a plugin is a directory with a `plugin.toml` — it can add
  tools, append prompt fragments, declare a provider wire profile, or guard tool calls with
  hooks. No ABI, no interpreter, no rebuild (`examples/plugins/`).
- **Tools from a protocol:** an MCP server is a plugin kind of its own — `kind = "mcp"` starts it
  over stdio and its tools land in the registry like any other, so a filesystem or a GitHub MCP
  server works without writing Rust. `[tools] deferred` keeps a big registry cheap.
- **Procedures, not code:** `SKILL.md` files in the Hermes/Pi format are found and offered to the
  model by name; `scripts/` lets it keep a workflow it wrote and run it again without a model turn.
- **Redacts secrets from tool output, on by default:** an in-process `redact-secrets` hook
  replaces API keys, tokens, private keys and `password=…`-style values in what tools return
  with `[redacted:…]` before the model reads it or the transcript is stored, and says so once per
  run. `[hooks] order = []` turns it off. It does not scan your own prompt or the model's tool
  arguments ([docs/USER.md](docs/USER.md#redacting-secrets)).
- **Profilable and told who it is talking to:** a repo's `AGENT.md`, your `USER.md` and the
  agent's own `MEMORY.md` are layered onto the system prompt, each labelled with the path it
  came from; `eclipse context show` prints exactly what goes in and what was cut.
- **Profiles:** one install, several setups — each with its own config overlay, sessions,
  history and plugins (`--profile work`).
- **A real full-screen interface:** transcript, composer and a live readout (context fill,
  time to first token, tokens/s, cache hits, session totals) with tool calls shown as they
  run and approvals in a modal. `--plain`, or a pipe, gives the line-based REPL instead.
- **Tools you can inspect:** every tool the model is offered is one description, printed by
  `eclipse tools list` with its policy and where it came from, and emitted by
  `eclipse tools schema` as a single JSON Schema document an external client can validate
  arguments against. `[tools] disabled` removes a tool outright.
- **Tells you what it is doing:** the CLI opens with a panel (model, endpoint, profile,
  every tool and plugin with what it contributes, context budget, workspace, session) and
  reports each request under the prompt — context used against the budget with a bar,
  time to first token, wall time, decode tokens/s, and how much of the prompt came from the
  server's cache. `/status` has the full breakdown. A server that reports nothing shows `--`.
- **A memory of its own work:** before it answers, Eclipse searches this profile's archive for
  what your prompt is about and puts the closest earlier sessions in front of the model — the
  store it already writes, read back as context, with no model call in the loop and the session,
  its age and the row named so the citation can be followed. Cross-session search stays as the
  escape hatch (`session_search`), and both are local.
- **Settings you can change without an editor:** one catalogue of keys behind `eclipse config
  keys` / `config set` / `config unset`, `/settings` and `/set` in the interface, and a panel in the
  dashboard. A write is proved before it lands — a value the loader would reject cannot be saved —
  comments survive, and a secret shows as `(set)` rather than being printed.
- **`eclipse doctor`:** reaches for each thing that can be wrong (config, endpoint, layout,
  permissions, the session database, stale locks, plugins, skills, shell isolation) and prints one
  line per finding with the command that fixes it. `--fix` applies the repairs that need no
  judgement and then re-reads, so the summary describes the state it leaves.
- **Sessions you can find again, and tidy:** transcripts live in SQLite with full-text search over
  what was said *and* what tools were asked to do, so `eclipse sessions search nginx` finds
  the session that ran it. Titles, previews and retention are queries, not directory walks, and a
  session can be pinned — first in every list, out of reach of every prune — renamed, filed away
  (out of the list, still in the search) or deleted from the terminal or from the dashboard.
- **Small and auditable:** four crates (`eclipse-core` library, `eclipse` CLI,
  `eclipse-web` loopback-only dashboard, `eclipse-gateway` the one long-lived process),
  few dependencies, no external binaries, no JS build step.

```

█████  ▄███▄  █      █████  ████   ▄███▄  █████
█      █      █        █    █   █  █      █
████   █      █        █    ████   ▀███▄  ████
█      █      █        █    █          █  █
█████  ▀███▀  █████  █████  █      ▀███▀  █████


version    0.12.3
model      <the model in use>
endpoint   <the endpoint it will talk to>
workspace  <the directory it may touch>
session    new

tools  <how many> offered
  builtin: …
  plugin:<name>: …
skills <how many> available
  shared: …
  workspace: …

/ commands   ·   !command runs a shell command   ·   ^D quits
```

## Where it stands

**2026-12-02 · `v0.12.3` · 1672 tests green, `./verify.sh` green.** Since `v0.9.0` the agent can
see: a picture rides a turn and the provider is sent either the picture itself or a description of
it, with the choice made per backend and a refusal that says which one applies. Everything lives
under one root — `~/.eclipse`, or `$ECLIPSE_HOME` — so a backup, a move or a delete is one
directory, and `eclipse config migrate` brings an older install forward without touching a value
you chose. `eclipse-gateway` is the one long-lived process and serves the API and the dashboard on
one pid; the dashboard's composer speaks the terminal's command table, a tool result lands on the
call it answers instead of beside it, and `/yolo` works there. Backends are described by manifests
in `plugins/provider-profile-*` rather than in the binary, with a measured reasoning ladder per
family. Two skills ship with the install, and `0.12.3` is twelve core fixes from the release audit
— the ones worth naming are that a quoted or keyword-prefixed `rm` no longer hides from the
approval prompt, and that a FIFO can no longer hang a `read_file` turn. What is left is the
`Later` list — requests that need a design pass before they are work, not a queue of features. The line to read if you are tracking progress is this one — it is updated with
the code, and `docs/TODO.md` is the long form with each milestone's acceptance criteria and its own
"what it did not deliver" section.

| | Milestone | State |
|---|---|---|
| M1 | `.env`, precedence, redaction, `[user]` | done |
| M2 | Context files: `AGENT.md`, `USER.md`, `MEMORY.md` | done |
| M3 · M3b | Tools schema from one descriptor · approvals and model selection | done |
| M4 | Skills (`SKILL.md`, Hermes/Pi format) | done |
| M5 · M5.4 | `scripts/`, `script` tool · sessions in SQLite | done |
| M5.5 | Dashboard prints the CLI's numbers: context, cache, first token, t/s | done |
| M5.6 | Dashboard picks a model, the way `/model` does | done |
| M6 | `install.sh`, versions, `v0.1.0` and `v0.2.0` released with binaries | done |
| M7 | MCP servers as a plugin kind (stdio JSON-RPC) | done |
| M8 | Hardening leftovers: `config check`, retries, cancellation reach | done |
| M9 · M9b | Hook surface and per-turn request patch, made reachable | done |
| M10 | Provider options and an error taxonomy | done |
| M11 | Per-run budget and tool concurrency | done |
| M12 | Model routes, fallback, `aux` tasks, `delegate` subagents | done |
| M13 | Durable runs and out-of-process approvals | done |
| M14 | Streaming, tracing, cassette replay | done |
| M15 | Structured output (`run --schema`, `run_typed`) | done |
| M16 | First run: `eclipse setup` | done |
| M17 | Resume and switch sessions | done |
| M18 | Update check and `eclipse upgrade` (source and release channels) | done |
| M19 | Slash-command completion | done |
| M20 | Deferred tools (`tool_search` / `tool_describe` / `tool_call`) | done |
| M21 | `execute_code` and the tool bridge | done |
| M22 | Compaction: compiled handoff plus one bounded judgement pass | done |
| M23 | Pinned sessions, tidy, rename, delete — in the CLI and the dashboard | done |
| M24 | One catalogue of settings (`config set`, `/set`, dashboard), `eclipse doctor` | done |
| M25 | The gateway: one process, one unit, the API and the web on one pid | done |
| M26 | Cross-session recall: the archive injected as memory, out of the default order | done |

**Known work that is not a milestone** (each is written up in the section that names it): the gaps
in the honest list below, of which sandboxing `shell` is the largest. The rest of the old list —
dashboard model picker and session search (M5.4), `cron` accepting a schema (M15), `--no-mcp` /
`[plugins] mcp_timeout` (M7), the release channel's download-and-swap path (M18) — is shipped.

## Install

Needs Rust 1.95 or newer (`curl https://sh.rustup.rs -sSf | sh`).

```sh
git clone https://github.com/mmhorda/eclipse && cd eclipse
./install.sh                 # builds release, installs into ~/.eclipse, writes a starter config
eclipse --version
```

Everything goes in `~/.eclipse`: `bin/`, `config.toml`, `.env`, `memory/`, `skills/`,
`plugins/`, `profiles/`, `workspace/`, `state/`. The binaries are symlinked into
`~/.local/bin`, and that is the only thing outside the directory.

`./install.sh --prefix /srv/eclipse`, `--debug`, `--no-build`, `--dry-run`,
`./install.sh --uninstall` (keeps config and sessions) and `--uninstall --purge` (removes
them). Nothing needs root unless the prefix does. `--upgrade` is what `eclipse upgrade` calls:
build, then install, and never touch `config.toml` or the sessions. Pick a prefix that belongs
to the install rather than to the system: `--purge` refuses `/usr`, `/usr/local`, `/opt`, `/etc`,
`/var`, `/home` and `/root`, because deleting one of those on request is not something a script
should be able to do (`install.sh:280`).

Or skip the toolchain: download a release's `eclipse-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz`,
unpack it, and run `./install.sh` from inside — it installs the binaries the tarball ships and
records a `release` install, which `eclipse upgrade` then follows to later tags.

`install.sh` records the install in `~/.eclipse/state/install.json` — the channel, the checkout
and commit (or, for a release, the version) — which is what makes `eclipse upgrade` work without
cloning: a checkout is pulled and rebuilt, a release is downloaded, checksum-verified and swapped
in (`--check` for cron). Config and sessions are never touched by it.
See [Upgrading](docs/USER.md#upgrading).

## Documentation

- **[docs/TODO.md](docs/TODO.md)**: the plan and the handoff — what exists, what is next,
  the design decisions already made, and how to resume cold.
- **[docs/USER.md](docs/USER.md)**: user/operator guide: building, quickstart,
  configuration, `run`, the REPL, sessions, the dashboard, and honest caveats.
- **[docs/TECHNICAL.md](docs/TECHNICAL.md)**: architecture: crate/module layout, data
  flow, config resolution, storage layout, the security model in detail, limitations,
  test coverage map and dependencies.
- **[docs/RIG-STUDY.md](docs/RIG-STUDY.md)**: what the rig.rs documentation has that this
  agent does not, what we deliberately skip, and the milestones that came out of it.

Quick start from a checkout (details in the user guide):

```sh
cargo build --workspace
./target/debug/eclipse setup            # server, model, key, tools, dashboard (asks)
./target/debug/eclipse                  # full-screen interface
./target/debug/eclipse run "summarise README.md"
```

The documentation describes the code as it is. Where this README and the code ever
disagree, the code wins; please fix the README.

## Release packaging

**All four crates are published.** `eclipse-core`, `eclipse-web`, `eclipse-cli` and
`eclipse-gateway` are on crates.io at **0.13.2**, published 2026-12-03 from a clean worktree on
the `v0.13.2` tag (`732d3df`). `eclipse-core` 0.13.1 went up alone before `eclipse-web` failed its
verification, so the first version of the full set is 0.13.2.
Release **binaries** were already a different story and were already done: `.github/workflows/release.yml`
builds `eclipse-v<version>-x86_64-unknown-linux-gnu.tar.gz` plus `SHA256SUMS` on a tag, and every
tag from `v0.1.0` (2026-11-28) onward carries both. What follows is the *crate packaging* that had
to be true first, and the reason the binary crates could not be verified until `eclipse-core` was
in a registry:

- The manifests carry `repository = "https://github.com/mmhorda/eclipse"` (workspace-wide) and a
  per-crate `readme`; there is no `homepage`/`documentation` URL, and cargo no longer warns about
  the missing metadata.
- The internal dependencies are path-only (`eclipse-cli`, `eclipse-web` and
  `eclipse-gateway` on `eclipse-core`; the gateway on `eclipse-web` as well). A packaged
  manifest needs a `version` beside each path, so publishing means adding one requirement per
  path and bumping `[workspace.package] version` with them.
- Each crate lists a sensible file set with `cargo package --list -p <crate>`
  (sources, `Cargo.toml`, `Cargo.lock`; `eclipse-cli` also ships `tests/cli.rs`).
- `cargo package --workspace --allow-dirty` stops at `eclipse-cli`: `eclipse-core` packages
  fine (75 files), and then cargo refuses the next manifest with *"all dependencies must have
  a version requirement specified when packaging — dependency `eclipse-core` does not specify a
  version"*. That is the path-only dependency above, seen from the other side, and it fails
  before any verification build. The cause of the verification failure behind it: a packaged
  binary crate verifies against the `eclipse-core` from a **registry**, not the sibling in the
  workspace — and no `eclipse-core` is published, so cargo falls
  back to a stale extract of an old `eclipse-core 0.1.0` in the cargo registry cache
  (which predates the per-session memory API). This is inherent to packaging
  unpublished workspace members on a machine with no `eclipse-core` in a registry;
  deleting the stale cache would only turn it into a hard "not found" failure.
  `cargo package --workspace --allow-dirty --no-verify` (tarball creation only) works;
  `cargo package -p eclipse-core` verifies green. Packaging the binary crates can only be
  verified once `eclipse-core` is published to a registry (or with an `--offline` local
  registry of the workspace tarballs).

```sh
cargo package --list -p eclipse-core            # also eclipse-cli, eclipse-web
cargo package --workspace --allow-dirty        # drop --allow-dirty on a clean tree
```

The four gaps that kept a published crate from being a good one are closed (#241):

- **The licence text is in the tarball.** `LICENSE` lives once, at the root; each crate carries a
  symlink to it, so `cargo package --list -p <crate>` shows `LICENSE` and the packed file is
  byte-identical to the root one. No `license-file` claim sits beside the SPDX id — that would be
  two answers to one question, and cargo says so.
- **Each crate has its own `README.md`** — what it is, how to run it, and what it is not — and every
  manifest points at it, so a crates.io page renders something true instead of nothing.
- **The MSRV is checked, and it is `1.95`.** `ci.yml` has an `msrv` job that builds and tests the
  workspace on exactly the toolchain `rust-version` names. Its first run found the real floor:
  `rusqlite` declares 1.89, but `rustyline` 19 uses `cfg_select!`, which is only stable in 1.95 — so
  the declared number is now 1.95 and the job keeps it true. The previous `1.75` was a claim nothing
  checked and nothing could have built with.
- **The assets `eclipse-web` embeds are in its tarball.** `app.rs` read the mark and the favicon
  through `../../../assets/logo/…`, which resolves inside the workspace and nowhere else — the
  tarball carried neither, and verification died on `couldn't read …` before an upload byte left
  the machine. The two files now sit in `crates/eclipse-web/static/` as symlinks to the single root
  copies, the rule `LICENSE` already follows. Nothing caught it earlier because the strict publish
  order could not run a packaging pass on `eclipse-web` until `eclipse-core` was live: the first
  real publish is what found it, and it cost `eclipse-core` a 0.13.1 that stands alone.

**The names were free on 2026-12-01 and are now claimed.** `eclipse-core`, `eclipse-cli`,
`eclipse-web` and `eclipse-gateway` all answered 404 on the crates.io API that day; all four
resolve now. The published set is all four — the binary crates are useful only as
`cargo install eclipse-cli` / `cargo install eclipse-gateway` — and each internal dependency
carries a `version` beside its `path`: `eclipse-cli` and `eclipse-web` on `eclipse-core 0.13.2`,
`eclipse-gateway` on `eclipse-core` and `eclipse-web` at the same version. A stale pin is what
`crates/eclipse-cli/tests/packaging.rs` exists to catch.

`cargo publish` ran on 2026-12-03 from a clean worktree on the `v0.13.2` tag, in dependency order,
with each crate waited on until it resolved from the registry before the next one started. The
order is not a preference: a dependent's verification build resolves its dependency from the
**registry**, not from the sibling in the workspace, so publishing `eclipse-web` before
`eclipse-core` exists fails with `no matching package named eclipse-core`.

## Working on it

Two long-lived branches, and nothing else:

- **`main`** is what is released. It only ever moves by a pull request from `develop`, and the
  tag is cut on `main` once the release workflow has built and attached the artefacts.
- **`develop`** is where work lands. Every change is a short-lived branch — `feat/…`, `fix/…`,
  `docs/…`, `chore/…` — pulled into `develop` through a pull request. Small, reviewable, one
  topic each.

Both are protected: a pull request is required, `verify` has to be green, force pushes and
deletions are refused. A pull request into `main` must also come from `develop` or from a
`hotfix/` branch — the `from-develop` job fails anything else, which is the difference between a
rule and a habit. The one exception is the repository owner, who can still push in an
emergency — an unmergeable `main` during a broken CI run is its own outage. Never do that for a
feature; do it only to restore the gate.

A feature branch is deleted when it merges. `eclipse upgrade` follows a **track**, not whatever the
checkout's upstream happens to be: `[update] track = "release"` (the default) follows `main`,
`"develop"` follows `develop`, and a checkout sitting on any other branch is refused rather than
pulled — so a lab checkout on `develop` needs no special handling, and a checkout on a forgotten
feature branch cannot become an update channel by accident.

### Releasing

The version is one line — `[workspace.package] version` in `Cargo.toml`; every crate reads
`version.workspace = true` — and the tag is checked against it, so a release is a short sequence
with nothing to remember by heart:

1. Pull request into `develop`: `chore(release): X.Y.Z`, touching `Cargo.toml` and turning the
   CHANGELOG's `## [Unreleased]` into `## [X.Y.Z] — <date>`. That section becomes the release
   notes, so it says what a person upgrading would notice.
2. Pull request `develop` → `main`, merged with a **merge commit** (`gh pr merge --merge`) rather
   than a squash: the two branches have to share history, or the next release re-offers the
   previous one in `main..develop`.
3. Tag the merge commit on `main`: `git tag vX.Y.Z && git push origin vX.Y.Z`. `release.yml`
   builds the binaries and refuses a tag whose commit is not on `main`.
4. Nothing is merged back. `develop`'s tip is an ancestor of the merge commit, so `main..develop`
   is empty the moment the release lands, and the next pull request into `develop` starts the next
   release's list. (A `git push` to `develop` would be refused anyway — both long-lived branches
   only move through pull requests, which is the point.)

### Hotfixing

The only branch that does not come from `develop`, for when a release is broken and `develop` is
holding work that is not ready.

1. `hotfix/X.Y.Z` from `main`: the fix and the patch bump in one pull request into `main`.
   `branch-policy` allows the name for exactly this.
2. Squash-merge, tag, let the workflow build.
3. **Merge `main` back into `develop` immediately**, as a pull request — `develop` only moves that
   way. Nothing automates this, and skipping it means the next release, built from `develop`,
   silently reverts the fix.

## Testing

`./verify.sh` is the check: format, clippy (warnings are errors), build, then the whole test
suite — in the order CI runs them, because CI runs this script. `cargo test --workspace` on its
own runs the unit and integration tests of all four crates; what they cover (and what they do
not) is mapped in [docs/TECHNICAL.md](docs/TECHNICAL.md#test-coverage-map). CI clones the tree
and runs the same script, so a green tick means what a green local run means.

## TODO

The plan for what comes next, milestone by milestone with acceptance criteria, is
[docs/TODO.md](docs/TODO.md). This section is the summary.

Done (see the documentation above):

- [x] SSRF protection for `fetch`.
- [x] Shell process-group kill on timeout (Unix).
- [x] Tolerate a truncated trailing line in a session file.
- [x] Token-level streaming (provider SSE, CLI, dashboard `delta` events).
- [x] Interactive approval for `ask` tools in the dashboard.
- [x] Dashboard authentication (generated token, login cookie).
- [x] Session delete / rename / export.
- [x] Disk retention for sessions: explicit `sessions prune` (by age and/or count,
      `--force` above 10), plus an opt-in `[sessions] auto_prune` (default off) applied by
      the CLI at startup, which refuses to delete more than 10 sessions.
- [x] Retries with exponential backoff for provider 429/5xx.
- [x] HTML-to-text for `fetch` (approximate; raw HTML on request).
- [x] REPL line editing and persistent history.
- [x] Context-window management: a request that would not fit keeps the head, a verbatim tail and
      a compiled handoff for everything between (`provider.context_budget_tokens` still caps the
      whole request; the estimate is chars/4). The old drop-the-oldest-turns trimming is gone.
- [x] Compaction that is **compute plus model**, and nothing else: trimmed turns are compiled
      into a deterministic handoff (no provider call), and one bounded **judgement pass**
      (`[context] judge`, on by default) adds *why* the dropped work went the way it did. Its
      bullets are kept only where every path, port, number and dotted name in them appears in the
      digest the model read: it may explain a decision, it may not invent one.
- [x] Compaction is **automatic** (it happens when a request would not fit) and **manual**
      (`/compress`, alias `/compact`). The handoff is stored as the session's `memory` row in the
      database and reused without a provider request while it still covers the drop; it is removed
      with the session, never shared across sessions, and never a substitute for the transcript.
- [x] Approximate markdown rendering in the CLI on a terminal (plain text otherwise).
- [x] Cancelling a run: Ctrl-C in the CLI (a second Ctrl-C exits at once) and a Stop
      button / closed connection in the dashboard (`POST /api/runs/<id>/cancel`). The prompt is
      kept and no reply is written for it, and the *work* stops too: the model request is dropped
      and its socket closed, a running `shell` and everything it started is signalled, a
      `delegate` child stops at its own next checkpoint, and an MCP call stops waiting and stops
      its server. What no client can do — a backend that ignores a hang-up, a daemon reparented to
      init — is in the list below.
- [x] One run per session across processes: an advisory `flock` on `<id>.lock`, waiting up
      to `sessions.lock_wait_secs` (default 30) before failing with the holder's pid. The
      kernel releases it when a process dies.
- [x] Skills: `SKILL.md` files (the Hermes/Pi format, loadable unmodified) are found in
      `~/.eclipse/skills`, the profile's `skills/`, `<workspace>/.eclipse/skills` and each
      plugin's `skills/`; listed in the startup panel and offered to the model by name and
      description — a procedure the agent reads, not code it runs.
- [x] `scripts/`: a workflow the agent writes becomes a file it can run again — the `script`
      tool, `eclipse scripts` to list and run them, and scripts *last* on `shell`'s `PATH` — a real
      command wins over a script of the same name (`#427`).
- [x] MCP: a `kind = "mcp"` plugin starts a stdio JSON-RPC server, follows `tools/list` (cursor
      included) and exposes every tool it lists as `plugin:mcp:<name>`, one process per server,
      with the same `policy`/`override`/`disabled` keys as any other tool. A server that dies is
      reported and started again by the next call; a cancelled run stops waiting for it.
- [x] Deferred tools: with `[tools] deferred`, `tool_search` / `tool_describe` / `tool_call` are
      registered instead of every descriptor, so a large registry costs a few hundred tokens
      rather than a few thousand — and `tool_call` routes through the same funnel as a direct call.
- [x] `execute_code` and the tool bridge: a program the agent writes calls its own tools through a
      Unix socket, so a loop over files costs one model turn instead of thirty.
- [x] Subagents: the `delegate` tool hands one self-contained job to a child agent on a route you
      name (or the default), returns its final text with its own usage line, and inherits the
      parent's cancellation.
- [x] Flares: the `flares` tool runs N sibling agents on one task — each one a session
      (`origin = "flare:<run>:<n>"`) on its own route, **read-only** (its registry holds six
      readers and nothing else — an allowlist, not a denylist), under a per-server cap
      (`max_parallel`/`group` on a route, `[flares]` for the run), with a run budget, a queue,
      cancellation that reaches queued children, and a run ledger (`flare_runs`/`flare_jobs`) that
      outlives the process.
      `eclipse flares run -n / --dry-run / list / show / cancel` reads and drives it, and the
      dashboard's **Flares** tab reads the same ledger — the runs, each one expanding to its
      children, each child opening in the ordinary transcript view.
- [x] Bots: `[bots.<name>]` declares an identity — its own instructions, its own skills, its own
      memory file — and one long-lived conversation stored as a session with `origin = "bot:<name>"`.
      The dashboard grows a **Bots** tab that lists, opens, renames, clears and shows each bot's
      prompt; the session's own `origin` decides which agent answers, so the web and an adapter
      would be the same run. Bot conversations stay out of the human's session list and out of
      `session_search` unless it asks for them.
- [x] Durable approvals: `run --approvals-out` exits `3` with the pending call, `eclipse approve`
      answers it and resumes the run — an `ask` survives the process that asked.
- [x] Structured output: `run --schema` (or `[agent] output_schema`) demands a shape, validates it
      and retries once carrying the parse error; `run_typed::<T>` is the library form. Scheduled
      jobs do not take a schema yet — that is one of the follow-ups the M15 state section names.
- [x] Resume and switch: `-c`/`--continue`, `/resume`, `/new`, `eclipse sessions`, with a session
      claiming an advisory lock so two processes cannot write the same transcript.
- [x] Self-update: `eclipse upgrade` rebuilds from source and keeps the version you can go back
      to; `upgrade --check` is quiet unless there is something new, so cron can run it.
- [x] Plugins: a directory with a `plugin.toml` adds tools (a JSON Schema plus a command),
      prompt fragments, provider wire profiles and `before_tool`/`after_tool` hooks.
      Allowlist-gated, reduced environment, explicit `override = true` to replace a
      built-in, problems reported instead of fatal. Examples in `examples/plugins/`.
- [x] Profiles: `--profile` / `ECLIPSE_PROFILE` selecting a config overlay, its own
      sessions, history and plugins; `eclipse profiles list`, `plugins list`.
- [x] Release packaging: fabricated repository URL removed, `eclipse-core` version requirement
      added, packaging verified locally where it can be (`eclipse-core` verifies green; the binary
      crates package via `--no-verify` but cannot be verified offline — see
      [Release packaging](#release-packaging)). `v0.12.3` is the current tag, public, with an
      `x86_64-unknown-linux-gnu` tarball plus `SHA256SUMS`; no crate is published to a registry.

Honest list of what is **not** implemented:

- [ ] Multi-channel gateways (email, messaging apps) — currently the CLI, the dashboard and the
      gateway's OpenAI-compatible API. A [bot](#bots-a-named-identity) is a declared identity with
      its own conversation, memory and skills, but no adapter drives a lane: `adapter = "telegram"`
      is read and shown, and nothing speaks Telegram yet.
- [ ] Native (non-OpenAI-compatible) provider APIs. The wire profile can reshape a request, not
      speak Anthropic's or Gemini's own protocol.
- [ ] Any plugin runtime other than a command: no WASM, no embedded scripting, no plugin
      signing or registry. MCP servers are the one exception, and only over stdio — the HTTP/SSE
      transport, MCP resources, prompts, sampling and roots are all absent.
- [x] Published crates: all four are on crates.io at 0.13.2, published 2026-12-03 from the
      `v0.13.2` tag (#241). The packaging gaps are closed — the licence text is in every tarball,
      each crate has its own README, the assets `eclipse-web` embeds ship with it, and CI builds on
      the declared MSRV of 1.95. `eclipse-core` 0.13.1 went up alone before `eclipse-web` failed
      verification, so the first complete set is 0.13.2. Release **binaries** were a different
      story and were already done: `.github/workflows/release.yml` builds a tarball and
      `SHA256SUMS` on a tag, and the tags from `v0.1.0` through `v0.13.2` are public with both
      attached.
- [ ] Real sandboxing for `shell`: `[tools] shell_isolate` ships with its own namespaces —
      `process` (default) isolates the process view, `fs` adds a read-only root, a hidden-path list
      and an optional network switch, both under bubblewrap. Still not a complete sandbox: no
      resource limits, and a daemon that double-forks and is reparented to init survives the
      timeout and the cancel, because finding it needs cgroups.
- [ ] A cancellation that reaches past the client: the request is dropped and its socket closed,
      but a provider that ignores a hang-up keeps generating, and nothing here can stop it.
- [ ] TLS / multi-user auth, which binding the dashboard beyond loopback would need
      (it stays loopback-only).

## License

Licensed under the [Apache License, Version 2.0](LICENSE). Contributions are accepted under
the same license (inbound = outbound); no CLA.
