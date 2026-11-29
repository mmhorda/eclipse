<p align="center">
  <img src="assets/logo/eclipse-mark-256.png" width="128" height="128" alt="Eclipse">
</p>

# Eclipse

A self-hosted, sovereign personal AI assistant, written in Rust. It talks to **any
OpenAI-compatible chat-completions endpoint you configure** (a local server or a hosted
one), keeps your conversations as plain JSONL files on your machine, and gates every
dangerous tool behind an explicit policy. Inspired by multi-channel assistants such as
Hermes, but with no proprietary SaaS runtime, no telemetry, and no baked-in endpoints
or keys. The one request it makes that is not a model call or yours is a daily update check
(a `GET` for the latest commit, off with `[update] check = "off"`; see
[docs/USER.md](docs/USER.md#the-update-notice)).

> **Status: early / alpha.** The core loop, CLI and local web dashboard work end to
> end. Many planned features (see [TODO](#todo)) do not exist yet.

- **Sovereign:** you choose the model endpoint; everything — config, sessions, memory, skills,
  plugins, workspace — lives in one directory you own (`~/.eclipse`).
- **Asking is a menu, not a quiz:** an `ask` tool raises an arrow-key menu — allow once, allow
  this tool for the session, deny — with the cursor resting on deny; a pipe gets the `[y/s/N]`
  line so scripts keep working.
- **Safe by default:** file reads are confined to a workspace; writes, shell and network
  fetches require approval unless you set their policy to `allow`.
- **Stoppable:** Ctrl-C (CLI) or Stop (dashboard) ends a run at its next boundary and
  keeps your prompt; one session is never run by two processes at once.
- **Extensible without a fork:** a plugin is a directory with a `plugin.toml` — it can add
  tools, append prompt fragments, declare a provider wire profile, or guard tool calls with
  hooks. No ABI, no interpreter, no rebuild (`examples/plugins/`).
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
- **Sessions you can find again:** transcripts live in SQLite with full-text search over
  what was said *and* what tools were asked to do, so `eclipse sessions search nginx` finds
  the session that ran it. Titles, previews and retention are queries, not directory walks.
- **Small and auditable:** three crates (`eclipse-core` library, `eclipse` CLI,
  `eclipse-web` loopback-only dashboard), few dependencies, no external binaries, no
  JS build step.

<p align="center">
  <img src="docs/img/tui-splash.png" alt="The Eclipse full-screen interface" width="900">
</p>

## Install

Needs Rust 1.75 or newer (`curl https://sh.rustup.rs -sSf | sh`).

```sh
git clone https://github.com/mmhorda/eclipse && cd eclipse
./install.sh                 # builds release, installs into ~/.eclipse, writes a starter config
eclipse --version
```

Everything goes in `~/.eclipse`: `bin/`, `config.toml`, `.env`, `memory/`, `skills/`,
`plugins/`, `profiles/`, `workspace/`, `state/`. The binaries are symlinked into
`~/.local/bin`, and that is the only thing outside the directory.

`./install.sh --prefix /usr/local`, `--debug`, `--no-build`, `--dry-run`,
`./install.sh --uninstall` (keeps config and sessions) and `--uninstall --purge` (removes
them). Nothing needs root unless the prefix does. `--upgrade` is what `eclipse upgrade` calls:
build, then install, and never touch `config.toml` or the sessions.

`install.sh` records the install in `~/.eclipse/state/install.json`, which is what makes
`eclipse upgrade` (pull, rebuild, reinstall; `--check` for cron) work without cloning again.
Config and sessions are never touched by it. See [Upgrading](docs/USER.md#upgrading).

## Documentation

- **[docs/TODO.md](docs/TODO.md)**: the plan and the handoff — what exists, what is next,
  the design decisions already made, and how to resume cold.
- **[docs/USER.md](docs/USER.md)**: user/operator guide: building, quickstart,
  configuration, `run`, the REPL, sessions, the dashboard, and honest caveats.
- **[docs/TECHNICAL.md](docs/TECHNICAL.md)**: architecture: crate/module layout, data
  flow, config resolution, storage layout, the security model in detail, limitations,
  test coverage map and dependencies.
- **[docs/RIG-STUDY.md](docs/RIG-STUDY.md)**: what the rig.rs documentation has that this
  agent does not, what we deliberately skip, and the milestones (M9–M15) that came out of it.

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

**Nothing is published.** No crate from this workspace is on crates.io or any other
registry, and no release binaries are built or distributed. What exists is packaging
that has been checked to work locally:

- The manifests carry no `repository`/`homepage`/`documentation` URL (an invented one
  was removed; cargo warns about the missing metadata until a real URL is added).
- `eclipse-cli` and `eclipse-web` depend on `eclipse-core` with both a path and
  `version = "0.1.0"`, which is what a packaged manifest needs. Bump the three versions
  together (`[workspace.package] version`) and that `version` requirement with them.
- Each crate lists a sensible file set with `cargo package --list -p <crate>`
  (sources, `Cargo.toml`, `Cargo.lock`; `eclipse-cli` also ships `tests/cli.rs`).
- `cargo package --workspace --allow-dirty` was run offline earlier and succeeded for
  all three crates, including cargo's verification build of each unpacked tarball
  (`--no-verify` skips that build). **Re-check (confirmed):** re-running it on the current
  tree packages all three crates fine and `eclipse-core`'s verification build passes, but
  the verification build of `eclipse-cli` (and, in the same way, `eclipse-web`) fails. The
  cause: a packaged binary crate verifies against the `eclipse-core` from a **registry**,
  not the sibling in the workspace — and no `eclipse-core` is published, so cargo falls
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

Known gaps before a real release: the licence text (`LICENSE`) lives at the repository root
and is not inside the crate tarballs, the crates have no
per-crate README, and the MSRV (`rust-version = 1.75`) is declared but not checked in CI.
`cargo publish` would need a registry, credentials and a decision on crate names, and it
has **not** been run; publishing stays open (see [TODO](#todo)).

## Testing

`./verify.sh` is the check: format, clippy (warnings are errors), build, then the whole test
suite — in the order CI runs them, because CI runs this script. `cargo test --workspace` on its
own runs the unit and integration tests of all three crates; what they cover (and what they do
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
- [x] Context-window management by trimming oldest turns to
      `provider.context_budget_tokens` (heuristic chars/4).
- [x] Compiling trimmed turns into a deterministic handoff (no provider call), stored with the
      session and reused while it still covers the drop; an optional model-written summary on
      top (`provider.context_summarize`, off by default) kept as the A/B reference.
- [x] An optional **judgement pass** (`[context] judge`, off by default): one bounded call about
      *why* the dropped work went the way it did, whose bullets are kept only where every path,
      port, number and dotted name in them appears in the digest the model read. It may explain a
      decision; it may not invent one.
- [x] Long-term memory, scoped to **per-session** memory: the summary of trimmed turns is
      stored in `<id>.memory.json`, reused without a provider request while it still covers
      the dropped turns, and removed with the session. It is approximate, never shared
      across sessions, and not a substitute for the transcript.
- [x] Approximate markdown rendering in the CLI on a terminal (plain text otherwise).
- [x] Cancelling a run: Ctrl-C in the CLI (a second Ctrl-C exits at once) and a Stop
      button / closed connection in the dashboard (`POST /api/runs/<id>/cancel`). The run
      stops at its next boundary, the prompt is kept and no reply is written for it.
- [x] One run per session across processes: an advisory `flock` on `<id>.lock`, waiting up
      to `sessions.lock_wait_secs` (default 30) before failing with the holder's pid. The
      kernel releases it when a process dies.
- [x] Plugins: a directory with a `plugin.toml` adds tools (a JSON Schema plus a command),
      prompt fragments, provider wire profiles and `before_tool`/`after_tool` hooks.
      Allowlist-gated, reduced environment, explicit `override = true` to replace a
      built-in, problems reported instead of fatal. Examples in `examples/plugins/`.
- [x] Profiles: `--profile` / `ECLIPSE_PROFILE` selecting a config overlay, its own
      sessions, history and plugins; `eclipse profiles list`, `plugins list`.
- [x] Release packaging prep: fabricated repository URL removed, `eclipse-core` version
      requirement added, packaging verified locally where it can be: `eclipse-core`
      verifies green; binary crates package via `--no-verify` but cannot be verified
      offline (see [Release packaging](#release-packaging)). Nothing published.

Honest list of what is **not** implemented:

- [ ] Multi-channel gateways (chat bots, email, messaging apps) — currently only CLI and web.
- [ ] Native (non-OpenAI-compatible) provider APIs.
- [ ] MCP support: a `kind = "mcp"` plugin (stdio JSON-RPC) is parsed and reported as
      unsupported. Any other plugin runtime (WASM, embedded scripting) is also absent.
- [ ] Published crates / releases: nothing is published to crates.io or any registry
      (`cargo publish` needs a registry and credentials and has not been run); no
      release binaries or release automation.
- [ ] Real sandboxing for `shell` (timeout + output cap + process-group kill + optional
      allowlist only; no filesystem or network isolation, and a child that leaves its
      process group escapes the kill).
- [ ] A cancellation that reaches further than the run: a `shell` child that escapes its
      process group, or a provider that ignores a dropped connection, keeps working after
      the run has stopped.
- [ ] TLS / multi-user auth, which binding the dashboard beyond loopback would need
      (it stays loopback-only).

## License

Licensed under the [Apache License, Version 2.0](LICENSE). Contributions are accepted under
the same license (inbound = outbound); no CLA.
