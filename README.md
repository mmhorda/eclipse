# rust-agent

A self-hosted, sovereign personal AI assistant, written in Rust. It talks to **any
OpenAI-compatible chat-completions endpoint you configure** (a local server or a hosted
one), keeps your conversations as plain JSONL files on your machine, and gates every
dangerous tool behind an explicit policy. Inspired by multi-channel assistants such as
Hermes, but with no proprietary SaaS runtime, no telemetry, and no baked-in endpoints
or keys.

> **Status: early / alpha.** The core loop, CLI and local web dashboard work end to
> end. Many planned features (see [TODO](#todo)) do not exist yet.

- **Sovereign:** you choose the model endpoint; state lives under XDG directories you own.
- **Safe by default:** file reads are confined to a workspace; writes, shell and network
  fetches require approval unless you set their policy to `allow`.
- **Small and auditable:** three crates (`agent-core` library, `rust-agent` CLI,
  `rust-agent-web` loopback-only dashboard), few dependencies, no external binaries, no
  JS build step.

## Documentation

- **[docs/USER.md](docs/USER.md)**: user/operator guide: building, quickstart,
  configuration, `run`, the REPL, sessions, the dashboard, and honest caveats.
- **[docs/TECHNICAL.md](docs/TECHNICAL.md)**: architecture: crate/module layout, data
  flow, config resolution, storage layout, the security model in detail, limitations,
  test coverage map and dependencies.

Quick start (details in the user guide):

```sh
cargo build --workspace
./target/debug/rust-agent config init      # then set provider.base_url and provider.model
./target/debug/rust-agent run "summarise README.md"
```

The documentation describes the code as it is. Where this README and the code ever
disagree, the code wins; please fix the README.

## Release packaging

**Nothing is published.** No crate from this workspace is on crates.io or any other
registry, and no release binaries are built or distributed. What exists is packaging
that has been checked to work locally:

- The manifests carry no `repository`/`homepage`/`documentation` URL (an invented one
  was removed; cargo warns about the missing metadata until a real URL is added).
- `agent-cli` and `agent-web` depend on `agent-core` with both a path and
  `version = "0.1.0"`, which is what a packaged manifest needs. Bump the three versions
  together (`[workspace.package] version`) and that `version` requirement with them.
- Each crate lists a sensible file set with `cargo package --list -p <crate>`
  (sources, `Cargo.toml`, `Cargo.lock`; `agent-cli` also ships `tests/cli.rs`).
- `cargo package --workspace --allow-dirty` was run offline earlier and succeeded for
  all three crates, including cargo's verification build of each unpacked tarball
  (`--no-verify` skips that build). **Re-check:** when it was re-run on the current tree
  while writing the documentation, the packaging step worked for all three crates but the
  verification build of `agent-cli` failed (it compiled against an `agent-core` without
  the per-session memory API, so probably a stale cached `agent-core 0.1.0` in cargo's
  registry cache; the cause was not confirmed). Treat packaging as unverified until that
  is resolved. Packaging a binary crate on its own (`cargo package -p agent-cli`) fails
  while `agent-core` is not in a registry; the `--workspace` form resolves it from the
  other workspace members and needs cargo with workspace packaging (the version used
  here is 1.100; older cargo may not support it).

```sh
cargo package --list -p agent-core            # also agent-cli, agent-web
cargo package --workspace --allow-dirty        # drop --allow-dirty on a clean tree
```

Known gaps before a real release: the licence texts (`LICENSE-APACHE`, `LICENSE-MIT`)
live at the repository root and are not inside the crate tarballs, the crates have no
per-crate README, and the MSRV (`rust-version = 1.75`) is declared but not checked in CI.
`cargo publish` would need a registry, credentials and a decision on crate names, and it
has **not** been run; publishing stays open (see [TODO](#todo)).

## Testing

`cargo test --workspace` runs the unit and integration tests of all three crates; what
they cover (and what they do not) is mapped in
[docs/TECHNICAL.md](docs/TECHNICAL.md#test-coverage-map). CI
(`.github/workflows/ci.yml`) runs `fmt`, `clippy -D warnings` and `build`/`test --locked`.

## TODO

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
- [x] Summarising trimmed turns: one extra provider request per run when trimming applies
      (`provider.context_summarize`), falling back visibly to the plain trim note.
- [x] Long-term memory, scoped to **per-session** memory: the summary of trimmed turns is
      stored in `<id>.memory.json`, reused without a provider request while it still covers
      the dropped turns, and removed with the session. It is approximate, never shared
      across sessions, and not a substitute for the transcript.
- [x] Approximate markdown rendering in the CLI on a terminal (plain text otherwise).
- [x] Release packaging prep: fabricated repository URL removed, `agent-core` version
      requirement added, `cargo package --workspace` verified locally earlier (nothing
      published; see the re-check note under [Release packaging](#release-packaging)).

Honest list of what is **not** implemented:

- [ ] Multi-channel gateways (chat bots, email, messaging apps) — currently only CLI and web.
- [ ] Native (non-OpenAI-compatible) provider APIs.
- [ ] Plugin/tool extension mechanism beyond the Rust `Tool` trait; MCP support.
- [ ] Published crates / releases: nothing is published to crates.io or any registry
      (`cargo publish` needs a registry and credentials and has not been run); no
      release binaries or release automation.
- [ ] Real sandboxing for `shell` (timeout + output cap + process-group kill + optional
      allowlist only; no filesystem or network isolation, and a child that leaves its
      process group escapes the kill).
- [ ] TLS / multi-user auth, which binding the dashboard beyond loopback would need
      (it stays loopback-only).

## License

Dual-licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
