<p align="center">
  <img src="assets/logo/eclipse-mark-256.png" width="120" height="120" alt="Eclipse">
</p>

# Eclipse

**A personal AI agent that runs on your machine and answers to you.** One Rust binary — a
full-screen terminal interface, a loopback dashboard, and a gateway that keeps both up. It talks to
any OpenAI-compatible endpoint, a local server or one you pay for, and keeps the sessions, the
memory, the skills and the files it works on in a single directory you own.

No account, no service in the middle, no telemetry, and no endpoints or keys baked into the binary.
The one request it makes that is neither a model call nor yours is a daily update check, and
`[update] check = "off"` turns that off too.

> **Status: beta.** The shape is settled and everything below is covered by a suite that gates every
> change — format, `clippy` with warnings as errors, and the whole test set on stable, plus a build of
> the workspace with the test and example targets included on the declared minimum Rust 1.95. Beta
> means the gaps are written down (see [what it does not
> do](#what-it-does-not-do)) rather than that they are gone, and that before 1.0 a minor version may
> still break something. The code and the documentation are the same commit; where this page and the
> code disagree, the code wins.

- **Sovereign by construction.** One directory — `~/.eclipse`, or `$ECLIPSE_HOME` — holds config,
  sessions, memory, skills, plugins, profiles and the workspace. A backup is one directory, a move is
  one directory, and the only thing written outside it is the three symlinks in `~/.local/bin` —
  `eclipse`, `eclipse-web` and `eclipse-gateway`.
- **Three front ends over one command table.** A line-based REPL, a full-screen TUI, and the
  dashboard: the same `/` commands, the same approvals, the same sessions. The dashboard also has a
  terminal of its own — the `>_` button in its header — and that one is *your* shell, not the agent's.
- **Approvals that rest on "no".** An `ask` tool raises a card — allow once, allow this tool for the
  session, deny — with the cursor on deny; a pipe gets a `[y/s/N]` line so scripts keep working;
  `approval = "smart"` puts the call to a cheap aux model and says why; `run --approvals-out` lets a
  card be answered by a process that outlives the run.
- **A shell that is contained.** `[tools] shell_isolate`: `process` (the default) gives each command
  its own process view, `fs` adds a read-only root, a hidden-path list and an optional network
  switch, both under bubblewrap. A timeout or a cancel signals the whole process group, not the
  parent alone.
- **Sessions are a database, not a directory walk.** SQLite with full-text search over what was said
  *and* what tools were asked to do; pin, rename, archive, delete, prune. A request that will not fit
  keeps the head, a verbatim tail and a compiled handoff of the middle — with one bounded judgement
  pass that may explain a dropped decision but may not invent one.
- **Memory at three depths.** `MEMORY.md` as the identity layer, cross-session recall the agent
  writes its own query for, and `[memory] backend = "hindsight"` for an external bank behind the same
  tool.
- **Extensible without a fork.** A plugin is a directory with a `plugin.toml` — tools, prompt
  fragments, provider wire profiles, `before_tool`/`after_tool` hooks. An MCP server is a plugin kind
  of its own, over stdio or Streamable HTTP with OAuth. What a manifest is allowed to do unasked
  (`policy = "allow"`, `override`) is `[plugins] trust` in *your* config, not the plugin's word.
- **Skills and scripts.** `SKILL.md` files in the Hermes/Pi format are found and offered to the model
  by name, unmodified; `scripts/` is a workflow the agent writes once and runs again without a model
  turn.
- **More than one agent when one is not enough.** `delegate` hands a self-contained job to a child on
  a route you name and inherits your cancel; `flares` runs N read-only siblings on one task under a
  cap, a queue and a ledger that outlives the process; `cron` runs prompts on a timer.
- **Providers are routes.** Fallback chains, an `aux` route for housekeeping, per-route tuning and
  limits, wire profiles as manifests rather than code, and a measured reasoning ladder per family.
  The gateway serves `POST /v1/chat/completions` back out, so other tools can drive the same agent.
- **Bots.** `[bots.<name>]` is an identity with its own instructions, skills and memory file: a
  conversation in the dashboard, and — with `adapter = "telegram"` — a lane in Telegram, one poller
  per token, silent unless addressed when a lane carries several bots.
- **Inspectable.** `eclipse tools list` and `tools schema` print exactly what the model is offered;
  `eclipse context show` prints what goes into the prompt and what was cut; `eclipse doctor` reaches
  for each thing that can be wrong and names the command that fixes it; `eclipse checkpoints` snaps
  the files the agent edits so a bad edit is one command to undo.
- **Small enough to read.** Four crates (`eclipse-core`, `eclipse-cli`, `eclipse-web`,
  `eclipse-gateway`), no JS build step, no external binaries to install.

## What it looks like

The TUI is one screen: what this install is, what the model was offered, and where to type.

<p align="center">
  <img src="docs/img/tui-welcome.png" width="900" alt="The Eclipse TUI on start-up: version, endpoint, workspace, the 28 tools and 16 skills offered to the model, and the composer">
</p>

The dashboard is the same conversation with the things a terminal cannot draw well. Below, a
`write_file` call is open: the row carries the file it wrote, the lines it added, the count that came
from the change itself rather than from optimism, and the deliverable you can open, preview or
download underneath.

<p align="center">
  <img src="docs/img/dashboard.png" width="900" alt="The Eclipse dashboard mid-run: the session list, the prompt, a thinking fold, a write_file call expanded to the 394 lines it added, and the written file as a deliverable">
</p>

## Install

Needs Rust 1.95 or newer. From a checkout:

```sh
git clone https://github.com/mmhorda/eclipse && cd eclipse
./install.sh          # release build into ~/.eclipse, starter config written
eclipse setup         # server, model, key, tools and dashboard, asked one at a time
eclipse               # the interface
```

Or skip the toolchain: download `eclipse-v<version>-x86_64-unknown-linux-gnu.tar.gz` from
[Releases](https://github.com/mmhorda/eclipse/releases), unpack it, and run `./install.sh` from
inside — it installs the binaries the tarball carries and records a *release* install, which
`eclipse upgrade` then follows. All four crates are also on
[crates.io](https://crates.io/crates/eclipse-cli), so `cargo install eclipse-cli` works.

Everything goes in `~/.eclipse`. `install.sh` takes `--prefix`, `--debug`, `--dry-run`,
`--uninstall` (keeps your config and sessions) and `--uninstall --purge` (removes them); it needs
root only if the prefix does.

Upgrades are `eclipse upgrade`: a release install downloads the newest tag and checks its digest
before swapping the binaries, a checkout is pulled and rebuilt, the previous binary is kept as
`.old`, and `config.toml` and the sessions are never touched. `eclipse upgrade --check` is quiet
unless there is something new, which is what it is for in cron.

## What it does not do

- **No native provider protocol.** Anthropic and Gemini are reached through their OpenAI-compatible
  endpoints or a wire profile that reshapes the request — not their own APIs.
- **No plugin runtime beyond "run this command".** No WASM, no embedded scripting, no plugin signing
  or registry. MCP servers are the one exception, and they are external processes by definition.
- **The sandbox is namespaces and cgroups, not a security boundary.** Where a writable cgroup v2
  hierarchy exists, `shell_memory_max_mb` and `shell_pids_max` bound a call's memory and pids, and
  `cgroup.kill` on exit stops every process it started — including a daemon that double-forked and
  was reparented to init, which is the case a timeout or a cancel would otherwise miss. Without such
  a hierarchy, or on a non-Linux host, neither applies; there is no seccomp filter and no CPU quota
  either way.
- **The dashboard is loopback-only, on purpose.** No TLS, no multi-user, no LAN binding. Reach it
  over an SSH tunnel or not at all.
- **Cancellation stops what is in front of it.** The model request is dropped and its socket closed,
  but a server that ignores a hang-up keeps generating, and nothing here can recall that.
- **Linux x86_64 is what is built and tested.** The release tarball targets
  `x86_64-unknown-linux-gnu`; there is no Windows/ConPTY path.

The honest, longer version of this list is in [docs/USER.md](docs/USER.md) under *Caveats*, and
[docs/TECHNICAL.md](docs/TECHNICAL.md) for why each one is shaped that way.

## Documentation

| | |
|---|---|
| [docs/USER.md](docs/USER.md) | how it behaves: setup, configuration, `run`, the REPL, sessions, the dashboard, caveats |
| [docs/TECHNICAL.md](docs/TECHNICAL.md) | how it is built: crate layout, data flow, config resolution, storage, the security model, the test map |
| [docs/TODO.md](docs/TODO.md) | the live plan and the handoff: where the tree stands, what is next, which decisions are already made |
| [docs/HISTORY.md](docs/HISTORY.md) | the record: every milestone M1–M27 with its design and its deliberate gaps, the audit sweep, `eclipse verify` |
| [docs/RIG-STUDY.md](docs/RIG-STUDY.md) | the gap analysis against rig.rs that some of the milestones came from |

## Working on it

`main` is the one long-lived branch: every topic branch (`feat/`, `fix/`, `docs/`, `chore/`) is cut
from it and merged back into it by a pull request, so `main` is bleeding edge rather than a release
line. If you want a build that only moves when a release is cut, install the release tarball or
`cargo install eclipse-cli` — that is the stable path, and neither follows `main`. The branch is
protected — a pull request, a green `verify`, no force pushes.

`./verify.sh` is the gate: format, `clippy` with warnings as errors, build, then the whole test
suite, in the order CI runs them, because CI runs this script. A release is a `chore(release): X.Y.Z`
pull request and a tag on the merge commit; the workflow refuses a tag that is not on `main` or
whose version disagrees with `Cargo.toml`. The long form is in
[docs/TODO.md](docs/TODO.md#cutting-a-release).

## License

[Apache-2.0](LICENSE). Contributions are accepted under the same license (inbound = outbound); no
CLA.
