# eclipse technical documentation

How the workspace is organised, how a request flows through it, where state lives, and
exactly what each safety mechanism does **and does not** do. For operating it, see
[USER.md](USER.md). Statements here were checked against the source; items that could
not be verified are marked **(unverified)** and collected under
[Limitations](#limitations).

- [Workspace and crate layout](#workspace-and-crate-layout)
- [Data flow](#data-flow)
- [Configuration resolution](#configuration-resolution)
- [Provider: requests, retry/backoff, SSE streaming](#provider-requests-retrybackoff-sse-streaming)
- [Runtime loop](#runtime-loop)
- [Context management](#context-management)
- [Storage layout](#storage-layout)
- [One command table](#one-command-table)
- [The interface (`tui/`)](#the-interface-tui)
- [Usage, timing and what the CLI shows](#usage-timing-and-what-the-cli-shows)
- [Plugins](#plugins)
- [Profiles](#profiles)
- [Skills: parsing, discovery and the index](#skills-parsing-discovery-and-the-index)
- [Security model](#security-model)
- [Web dashboard internals](#web-dashboard-internals)
- [Limitations](#limitations)
- [Test coverage map](#test-coverage-map)
- [Dependencies](#dependencies)

## Workspace and crate layout

Cargo workspace, version `0.42.14`, edition 2021, `rust-version = 1.95`, licence `Apache-2.0`. The
number is `Cargo.toml`'s `[workspace.package] version`, which every crate inherits; this sentence is
a copy of it (#2044), so when the two are read together, the manifest is the one that is right.
The floor is checked: `ci.yml`'s `msrv` job builds every target, the tests included, on exactly
that toolchain, and 1.95 is the number that job found rather than the 1.75 the manifests used to
claim (#241). It compiles and does not run the suite: `verify` is the one home for that, so a
wall-clock test that flakes on a shared runner cannot block a release (#1134).

```
eclipse-cli      → eclipse-core
eclipse-web      → eclipse-core
eclipse-gateway  → eclipse-web, eclipse-core
```

Three binaries over one library: `eclipse` (the CLI and the TUI), `eclipse-web` (the dashboard
alone) and `eclipse-gateway` (the dashboard and the `/v1` API in one process).

| Crate | Kind | Responsibility |
|-------|------|----------------|
| `eclipse-core` | library | Everything that is not UI: config, wire types, provider client, tool registry and built-in tools, SSRF classification, HTML conversion, context management, the agent loop, the session store. |
| `eclipse-cli` | binary `eclipse` | `clap` front-end: `setup`, `run`, `approve`, `tool`, the REPL and TUI, `gateway`, `config`, `doctor`, `sessions`, `checkpoints`, `plugins`, `mcp`, `profiles`, `context`, `compact`, `memory`, `skills`, `scripts`, `models`, `tools`, `cron`, `flares`, `generation`, `verify`, `web`, `upgrade`, `migrate`. Terminal approval prompt, ANSI styling, markdown rendering, line editing/history. |
| `eclipse-web` | binary `eclipse-web` | `axum` loopback-only dashboard: login, session API, SSE chat, browser approvals. |
| `eclipse-gateway` | binary `eclipse-gateway` | One process for the dashboard, the OpenAI-compatible `/v1/chat/completions` endpoint, the scheduled upgrade check and one-line health. |

### `eclipse-core` modules

`lib.rs` declares the modules below and re-exports `Error`, `Result`, `Agent`, `AgentEvent`,
`JudgementStatus`, `MemoryStatus`, `RunEnd`, `RunResult`, `Typed`, `Validator`, `budget_fallback`,
`BUDGET_SUMMARY_NUDGE` and `BUDGET_CONTINUE_PROMPT`. Every `pub mod` in `lib.rs`
has a row here (#2044): a module that is not in this table is one a contributor reading the guide
never learns exists.

| Module | Purpose |
|--------|---------|
| `config` | `Config` and its sections (`ProviderConfig`, `AgentConfig`, `ToolsConfig`, `SessionsConfig`, `WebConfig`), `Policy` (`deny`/`ask`/`allow`), `FetchHtml` (`text`/`raw`), the single-root path layout, env overrides, starter-file writer, redacted TOML output. |
| `message` | OpenAI-compatible chat types: `Role`, `Message` (`content` optional, `tool_calls`, `tool_call_id`), `ToolCall`, `FunctionCall` (arguments kept as the model's raw JSON string). |
| `runtime` | `Agent`: the model ⇄ tool loop, persistence as it goes, the in-process session mutex plus the cross-process `flock`, cancellation check points, events (`AgentEvent`), memory status (`MemoryStatus`), and the auxiliary-provider slot (`aux`, defaulting to the selected route's provider; `[provider] aux` fills it from a route by name) that the judgement pass goes through. |
| `router` | Model routes as a provider: a `ChatProvider` that tries a chain in order, so the loop still holds one `&dyn ChatProvider` per run and the policy for moving between servers stays out of `provider`. |
| `route_health` | `#2608`: the breaker's memory, which outlives a run. One row per route name — fails, trips, `open_until_ms`, terminal, last error — the cooling-off ladder (60/300/1800 s by trip count) and `soft_trip_after`, the hard-versus-soft trip, the per-reason TTL (a transient blip ≈1 min, billing/revoked an hour, chain exhaustion seconds), `Retry-After` beating the ladder, and the failure taxonomy (`verdict_for`, `after_failure`, `cooling_reason`). A terminal bench is a state apart from a temporary one. |
| `usage` | What one provider call cost and what the session has cost so far: the two dialects that report it (OpenAI's `usage` with its cached-prefix split, llama.cpp's `timings`), and the arithmetic the status lines print. A server that reports nothing shows `--` rather than an invented number. |
| `reasoning` | How much a model thinks and where the number goes: one ladder for what a person asks (`none` < `minimal` < `low` < `medium` < `high` < `xhigh` < `max`) and the per-backend translation for what a server accepts (`reasoning_effort`, a chat-template kwarg, a body field, or nothing). |
| `judge` | `#340`: the third approval mode — the aux route answers allow / deny / escalate, consulted only for a call the registry already marked `ask` and whose tool says it needs approval. A `deny` policy never reaches it. |
| `approvals` | Durable approvals: the pending tool calls of a run kept where an answer can still arrive after the process that asked is gone, and the transcript repaired on the next start instead of left half-written. |
| `yolo` | `/yolo`: approvals off for this session as a visible process setting — it starts where `--yes` or `[cli] approval` left it, and it can be turned back on without starting another session. |
| `steer` | `#646`: a bounded queue of the messages typed while a run is working, drained at the run's own iteration boundary and appended as ordinary `user` turns. |
| `tasks` | `#225`: `/bg` runs a prompt in a detached process with its own session id and returns to the composer; `/tasks` reads the registry, and `doctor` reports the entries whose process is gone. |
| `hooks` | The in-process `LoopHook` surface (seven points, action enums, `RequestPatch`, ordered `LoopHooks`) and, since M9b, what makes it reachable: the shipped-hook table (`SHIPPED`, `HookInfo`), `validate` for the `[hooks]` section, `from_config` / `from_config_reporting` (the one place a config becomes hooks), `describe` for `config show`, `Reporting` (where the once-per-run note goes) and the `RedactSecrets` hook. |
| `redact` | The secret scanner `redact-secrets` calls: `redact(&str, allow) -> Redacted` over hand-written matchers, no regex engine. Pure and allocation-light; knows nothing about hooks or config. |
| `cancel` | `Cancel`: a cloneable cancellation token (`AtomicBool` + `Notify`) with `cancel`, `is_cancelled` and an awaitable `cancelled`. |
| `plugins` | `load` / `Plugins`: discover and parse `plugin.toml` manifests, build `CommandTool`s and `Hook`s, collect `ProviderProfile`s and prompt fragments. `Hooks::before` / `Hooks::after` run the hook processes. Nothing here links to plugin code. |
| `plugin_index` | `#2713`: one JSON file at a URL naming installable plugins and their versions, so a plugin can be found without already knowing its repository. `Index::parse` checks the format and none of the claims; `Entry::recommended`/`pinned` resolve a bare name or a pin; `version_gt`/`satisfies` compare dotted versions and an `eclipse` range; `Sources` is the URL list plus each document as it last answered (`state/plugin-indexes.json`); `fetch` is the one HTTP call, `Reach::Anywhere` because the operator wrote the URL. |
| `provider` | `ChatProvider` trait (`chat`, `chat_stream`; the default `chat_stream` just calls `chat`) and `OpenAiProvider` (`reqwest`): request building and typed `RequestOptions`, wire profiles, the retry policy, SSE streaming and the one-retry rule for a cut stream. |
| `stream` | Pure, I/O-free streaming helpers: `SseParser` (bytes → SSE events) and `StreamAccumulator` (chunks → a complete `Message`). |
| `cassette` | One run's provider traffic, recorded and replayed: `--cassette` writes it under `<state>/cassettes/`, `--replay-cassette` reads it, and the first divergence — in the messages, the tools offered, the request settings (model, temperature, cap, whether the backend takes tools and which `tool_choice` it would send) or the turn count — fails the run with the effect named. A cassette written before the settings field existed replays on messages and tools alone (`#2334`). A recording also refuses a request patch (`#2191`): a cassette has no slot for one, so a patched turn would replay as an unpatched request and answer with a reply only the patch produced. |
| `channel` | `#3066`: a chat lane as a plugin manifest, not a spawn in the gateway. A `[[channel]]` entry names a process that speaks the M6 plugin envelope (`event = "message"` on stdin, one JSON object on stdout); `lane_turn` asks that process, runs the turn in a session keyed by the lane's own name, and hands back the text. Telegram keeps its native adapter, so a second lane costs no change to `eclipse-gateway`. |
| `mcp` | MCP: model tools from a server that speaks JSON-RPC, over a pipe or over Streamable HTTP. Three messages do the work — `initialize`, `tools/list`, `tools/call` — and the rest of the protocol (resources, prompts, sampling, roots) is deliberately absent. |
| `mcp_oauth` | `#803`: OAuth for `[[mcp]]` HTTP entries — discovery, dynamic registration, the PKCE loopback flow `eclipse mcp auth <name>` runs, the `0600` token file it writes, and the refresh the request path performs on a `401`. |
| `tools` | `Tool` and `Approver` traits, `ToolRegistry` (policy gating, dispatch, output cap), `ReadFile`, `WriteFile`, `Shell`, `Fetch`, workspace confinement. |
| `tools_allowlist` | `#2609`: programs an allow rule may never name. `[tools] shell_allowlist` is a promise about which programs run, so an entry naming an interpreter (`python3`), a launcher (`env`, `xargs`, `find`, `sudo`), a package manager (`npm`, `cargo`), a hook runner (`git`, `cmake`) or a destructive tool is refused at load — `check_list` in `Config::validate`, `check_config_text` for `doctor` and `config check` over a file that now refuses to open. Names normalise by basename, lowercased, version-suffixed stripped. Arguments are deliberately not inspected: that is a shell parser, and `risk.rs` says why this tree does not write one. |
| `argtypes` | `#1461`: one schema-guided pass over a tool call's arguments, so `"true"` for a boolean or `"42"` for an integer is read as written rather than through an `as_bool()` that answers `None` and a tool that then runs the opposite of what was asked. |
| `risk` | Which commands are dangerous enough to stop and ask about, and which are not: the default is inverted from a prompt before every `ls`, so a command runs unless it can destroy something. |
| `sandbox` | What a `shell` command can reach once it runs — the machine's files, its network, the daemons it leaves behind — as bubblewrap namespaces: read-only `/`, hidden paths, optional network. |
| `cgroup` | `#242`: per-call cgroup v2 containment for `shell`, `script` and `execute_code` (`memory.max`, `pids.max`, and `cgroup.kill` on the exit path, which reaches a daemon that double-forked without walking `/proc`). |
| `childenv` | The environment a child process gets: an allow-list rather than the parent's whole environment, so one approved `shell` call cannot print the provider key with `printenv`. |
| `loginpath` | The `PATH` the person has rather than the one a systemd unit starts with — `~/.local/bin`, `~/.cargo/bin` and the rest — discovered once and handed to every child. |
| `checkpoints` | The bytes an edit replaced, kept so the edit can be undone: `replace_file` renames over the target, so this is the only copy of a config, a skill or an uncommitted workspace write. `eclipse checkpoints` lists, diffs and rolls back. |
| `changes` | `#2709`: what one tool call changed, computed when the call happens and kept beside the verdict (`tool_changes`) instead of re-derived on every read. The old derivation asked the checkpoint store at read time — a whole snapshot's `git diff` per stored `write_file` row, and an answer about the file as it is *now* rather than as the call left it. |
| `atomic` | A file written without ever being half-written — temp file, `fsync`, rename — because a truncating write has a window where a reader opens a zero-byte `config.toml`. A symlinked target is written **through**, not replaced: the chain is resolved first, because `rename(2)` does not follow the destination's last symlink component and would destroy the link and leave the real file stale (`#2419`). |
| `format` | `#1619`: what formats a project's files, and what the formatter did. `Mode` (`auto`/`off`, the `[tools] format` key), `candidates` / `resolve` (the project's own `format` argv first, then the built-in extension table, each built-in gated by a *requirement* the project has to show), `run` (spawn, 10 s bound, restore-on-failure) and `Step`, the formatter as `write_file` and `patch` hold it, with the `Ledger` that stands in for the runtime's `wrote`. |
| `diagnostics` | `#1620`: what the project's own `build` command says about the files this run wrote. `parse` (rustc's long form and the short form gcc/`--message-format=short`/tsc print, from **both** streams, locations only), `sanitize` (collapse, drop control characters, escape `<`/`>`/`&`, cap — shared with `#1621`), `only_written` (canonical or component-suffix match against the run's ledger), `render` (errors first, 20 per file, a 12 KB block, `…and N more`) and `check`, which runs `verify::run` with `only: Some(vec![Build])`. Public also as the `diagnostics` tool. |
| `verify` | `eclipse verify`: does the artifact in this tree do what it claims? The recipe the project declares is run — bootstrap, build, test, start, each with its own deadline — rather than a model asked to be careful, and `.eclipse/environment.json` keeps a saved recipe. |
| `verify_gate` | `#1229` B: the half that makes `verify` unavoidable — a run that wrote files is not finished until that recipe has run, written as three small pieces so each can be judged on its own. |
| `verdict` | `#2701`: how one turn ended, in a word every front draws the same way. `TurnVerdict::of(ended, at_ms, tail, note)` combines the run's own ending (`Ended`) with the transcript's newest row, so a Stop pressed between two steps and a turn that died holding an unanswered tool call are told apart — `answered`, `budget`, `stopped`, `interrupted`, `failed` — plus `is_news()` (whether a row should mark it at all) and the sentence behind the word. Free of the store, so the rule is tested without one. |
| `notice` | `#2701` follow-on: the one feed where this install tells you something went wrong, or finished, without being asked. A `Notice` is a `severity` (`info`/`warn`/`bad`), a `source` (`cron`, `turn`, a plugin), a `title`, a `body` and a `Link` (session, cron job, path) — stored in the `notices` table, read by the dashboard, `eclipse notices` and the terminal's read-out. Two rules keep it readable: a notice is **deduplicated by its id** (`absorb` raises a `count` and moves `at_ms` rather than adding a row), and **read state is the row's** (`ack_ms`, no per-client watermark to disagree with). `from_verdict` turns a non-`answered` turn into one; `is_news()` keeps an answered turn and a finished job out of the default feed. Free of the store, like `verdict`. |
| `lsp` | `#1621`: a language server's opinion of an edit, off by default. `framing` (`Content-Length` over any byte stream: a byte count, a read is not a frame, a header with no length skipped never guessed), `client` (one child: handshake, full-text document sync, `publishDiagnostics` routed per URI, server→client requests answered, bounded stderr tail, `kill_on_drop`), `registry` (`(server, root)` → one client, multi-root attach through `didChangeWorkspaceFolders`, the broken set with its one timeout, idle reap floored at 30 s, `lock_path` for per-document serialisation) and `LspConfig` (the `[lsp]` table, shape v23). |
| `http` | The one place a plain `GET` is made: `get(url, timeout, Reach, headers)` checks the scheme, vets the host through `netguard` and pins the addresses when the reach is `Public`, never follows a redirect, and returns the response. `fetch` and the update check both go through it. |
| `update` | The install marker (`InstallMarker`, `<state>/install.json`), the update cache (`UpdateCache`, `<state>/update.json`), `Check` (the once-per-period notice) and `Watch` (the badge: the same comparison, read again by whoever has a line to keep it on). |
| `setup_record` | `#1726`: what the wizard's probes were told, kept where `config check` and `doctor` can read it. `Probe` (`connection`, `url`, `model`, `answered`, `detail`, `at_ms`) and `SetupRecord` (`read` / `merge` / `write` / the locked `merge_and_write` over `<state>/setup.json`, one entry per connection), `drift` / `drift_for` (the three disagreements, and the one case that is a `warn`), `Severity`, `Drift`. Records setup time and never re-probes. See *The setup record*. |
| `doctor` | `eclipse doctor`: reach for each thing that can be wrong, and print the command that fixes it. Every finding carries a repair, and the repairs safe to make unattended are made under `--fix` (create a directory, restore a permission, clear a lock whose holder is gone, drop a plugin that will not load). `--repair <file>` is the one recovery for a malformed machine-written state file (`cron.json`, `install.json`, `setup.json`, `picture-tokens.json`): it moves it aside to `<name>.bad-<ms>` and writes a fresh one, and `--fix` never does — a guessed fix to somebody's file is worse than a refusal (`#3019`). The one value is also read as a doctor **area** — `AREA` is the bare word a row prints, `STATE_FILES` the dotted filenames, and the two sets are disjoint, so `--repair provider` re-runs that area's own probe (the same `probe_provider`/`probe_search`/`probe_audio` the report calls, `--offline` ignored) and writes nothing: a row still refusing prints its `fix` sentence and the exit code stays 0 (`#3006`). |
| `migrate` | Moving an install that predates the one-directory layout — binaries under `--prefix`, config in `$XDG_CONFIG_HOME`, state in `$XDG_STATE_HOME` — into `~/.eclipse`, once, printing what it moves. |
| `dotenv` | Strict, dependency-free `.env` parser: `KEY=VALUE`, `#` comments, optional quotes, and deliberately no interpolation or command substitution, because a `.env` holds secrets and is read before `config.toml`. |
| `interpolate` | `${VAR}` substitution for config values, so a config checked into a repository names an environment variable instead of carrying one. |
| `netguard` | SSRF classification: which hosts and IP addresses `fetch` may contact; DNS resolution with a timeout. |
| `palette` | The brand and semantic colours as `(u8, u8, u8)` triples, and the two functions that measure them: WCAG relative luminance and contrast. The single definition both surfaces read — the interface converts a triple to a terminal `Color`, the dashboard is handed them as CSS custom properties. Also the page's surfaces and its own two greys, because a grey chosen against *our* background is a different problem from a grey chosen against the user's terminal. |
| `html` | Dependency-free approximate HTML → plain-text converter used by `fetch`. |
| `context` | Token estimation, trimming plan, and the plain trim note. (Per-session, for trimmed turns — a different mechanism from the working files below.) |
| `context_files` | The layered context: discovery of `AGENT.md` (workspace up to the repository root, never above `$HOME`), reading `USER.md` / `MEMORY.md`, per-file truncation and the total budget's drop order, and assembly into the labelled system prompt. Pure apart from reading. |
| `compact` | Compaction's compute half: a conversation compiled into a handoff with no model in the loop, so the same transcript twice produces the same bytes and a fact that is not in it cannot appear. `eclipse compact verify` compiles twice and re-reads every `[#N]` from its row. |
| `memory` | `MEMORY.md` itself: `§`-separated entries, the character budget, an advisory `flock` and an atomic replace, and the `Outcome` a mutation reports. |
| `memory_bank` | `#802`: the external memory bank behind `[memory] backend = "hindsight"` — an archive on a server that is searched on demand through a tool the model chooses to call, never injected on its own. `MEMORY.md` stays the identity layer. |
| `prune` | `#2683`: the deterministic prune stage between "the history fits" and "compile the whole middle away". Four passes over `&[Message]` — dedup byte-identical tool results, cut oversized `tool_calls[].function.arguments`, stub an over-floor tool result, retire older picture payloads — returning a fresh `Vec<Message>` plus what it did. Pure, no I/O: the caller owns the spill and the digests, and a stub that cannot name a file or a row leaves that message whole. `#3005`: pass 3 replaces a shortened result with the **digest** stored with it (`tool_digests`, built by `present::digest`) rather than a head-and-tail cut of a text nobody can read any more; a result with no digest — a session written before this build — is stubbed exactly as before. |
| `prompt_blocks` | `#244`: the standing instruction blocks that ride after the configured system prompt — how to behave with tools, which is a property of a model family rather than of the project, so it lives in a small library instead of in the user's own words. |
| `contextbar` | The context bar: how much of the model's window the last prompt took, in one arithmetic shared by the composer's line, the full-screen read-out and the dashboard's stats row (they had three, and the dashboard's denominator was the compaction rail). |
| `panel` | `#723`, `#1166`: the region above the composer as one stack of five sections — the plan, the background runs, the flare runs, the words typed while it works, the children it delegated — in the one order every surface draws them. |
| `paste` | Big pastes: the text is held aside and the line carries a chip (`[Pasted #1: 12 line(s), 4210 chars]`), put back in on submit. The model never sees a chip. |
| `present` | `#1174`: how a tool call and its verdict read in a chat — the sentence beside `tools::icon`, one line saying how the call went, shared by the terminal, the dashboard and the chat. `#3005`: `digest` is the same two classifiers condensed into the one bounded line stored beside a tool result (`tool_digests`), so a pruned result can be replaced by what ran and how it went. |
| `deliver` | `MEDIA:` delivery: `MEDIA:/absolute/path` alone on its line is the marker every surface that can draw a file looks for, and the extension list decides what may be handed over at all. `#2602`: the store records every path a stored reply delivered in `<sessions>/delivered.txt` beside `sessions.db`, and the dashboard's read routes serve those paths in addition to the four read roots — the marker is the permission for that one file, never a fifth root, and the write routes stay on the workspace. |
| `vision` | `#346`: what a turn does with a picture — `native` (the turn's own model, refused before the turn starts when it cannot see), `text` (a describe route) and `auto` — and the cloud gate the describe route keeps. |
| `tools_memory` | The `memory` tool over that file: `add` / `patch` / `remove` / `list`, `ask` by default (prompting on tainted writes). |
| `tools_delegate` | The `delegate` tool: a child `Agent` on a named route, its `ChildLedger` (the per-run cap), `ConfigRoutes` (the production route lookup), `ChildApprover`, `flare_registry` / `flare_write_registry`, and `describe_children` for the readout. |
| `tools_patch` | `patch` — an edit rather than a rewrite: single-hunk (`old_string`/`new_string`) or atomic multi-hunk (`edits: [...]`), so changing one or several regions of a large file stays bounded and formats once. |
| `tools_search` | `search_files` and `find_files` in one tool, because they answer the same question — where is this? — and a model made to choose between them chooses wrong at least once a session. |
| `tools_exec` | `execute_code`: code the model writes for one job and does not keep, leaving nothing behind — the other half of `script`, which is for a program that earns a name. |
| `tools_compose` | `#1639`: the licence one `execute_code` execution holds. A scripted call has nowhere to pause, so before this an `ask` tool reached from inside a script was refused; now the licence the run granted is what the script spends. |
| `tools_bridge` | The tool bridge: a program the agent wrote, calling the agent's own tools — `eclipse tool <name> '<json>'` — instead of twenty round trips through the model. Outside a run there is no bridge and the command exits 2. |
| `tools_image` | `#1190`: `view_image`, so an agent that produced a screenshot, a render or a chart can see its own output; the bytes are checked to be a picture and returned as part of the tool result. |
| `tools_cron` | `cronjob_manage`: the agent scheduling work for later, through the same `cron/jobs.toml` functions the CLI writes, so a job the model creates is one you can read and delete by hand. |
| `tools_defer` | `tool_search`, `tool_describe` and `tool_call`: reaching a tool the model was not given, so an MCP server that registers forty tools does not cost forty descriptions in every turn's input. |
| `tools_view` | `#2997`: the tools view — one walk over the registry's descriptors, drawn by `eclipse tools list --json` and by the dashboard's tools pane (`GET /api/tools`), so the two cannot answer differently. A row carries the descriptor plus what its schema costs (`schema_bytes` on the wire, `schema_chars` doctor's figure) and why it is hidden (`offered`, `deferred`, `disabled`, `denied`); `source_split` is the per-source arithmetic `doctor` prints, written once here. |
| `tools_session` | `session_search`: read the archive a compiled handoff cites, around the `[#N]` row it cites — the citation is only worth printing if a ref can be followed. |
| `worker` | `#1188`: `[[worker]]` hands one job to a program that is not this one — Pi, Copilot, Antigravity, anything speaking the Agent Client Protocol — with the one-JSON-object-per-line protocol this module defines. |
| `flares` | `#171`: `FlareTool`, the per-group/per-route slot scheduler (`slots`, `RouteSlot`, and `pool` — the `#800` narrowing of the slot table by `[flares] routes` and a pin), the allowlists (`READ_TOOLS`, `WRITE_TOOLS`), `NoChildApprovals` (keeps child flares off the lead's approval gate), `CloseOnDrop` ledger guard, and the write-capable worktree orchestration + merge reporting. |
| `worktree` | `#171` slice 3: `WorktreeRun`, `FlareWorktree`, `FlareChanges`, `MergeSummary`, `FileCollision` and `WorktreeError`. Creates one git worktree + branch per flare against an explicit repo path, detects cross-flare file collisions, merges disjoint branches back in one `--no-ff` git merge operation, and cleans up on finish or `Drop`. |
| `tools_script` | The `script` tool: `list` (no approval) and run-by-name over `<config dir>/scripts/`, with the refusal table, the process environment and `run_to_completion` shared with `shell`. The description is built once, when the registry is, from the names it could see. |
| `tools_skills` | `skill_view` (`allow`) and `skill_manage` (`ask`): reading a skill or a file it links, and creating, patching or adding a supporting file to one, every path confined to the skill's own directory. |
| `tools_web_search` | `web_search` (`ask`): one `GET <url>/search?format=json` to the SearXNG in `[search]`, rows out (title, URL, snippet, published when given). Registered only when `[search] url` is non-empty; `probe` is the same request `setup` and `doctor` make. See *`web_search`*. |
| `tools_docs` | `#1729`: the `docs` tool over the prose and the source — `search` (every query term required, the ranking done before the page is cut), `check` (each citation resolved against the cited lines) and `index` (the two halves and where they are). Registered unconditionally with no `Policy` key. See *The program's own documentation, as a tool*. |
| `tools_browser` | `#1725`, `#1749`: the five `browser_*` tools — `navigate`, `click`, `type`, `read`, `screenshot` — against the container in `[browser]`, over Chrome's DevTools protocol **or** a camoufox container's HTTP API, discovered by probing `/json/version` then `/health`. Registered only when `[browser] url` is non-empty, all five under one `[tools] browser` policy. One connection per call, the configured host wins over the one the browser prints, and a screenshot is kept through `attachments::Store` like every other picture. `probe` is the dial `config check` makes, and it names the backend; `doctor` only names the address. See *The browser*. |
| `audio` | `#648`: OpenAI-compatible audio client (`transcribe_bytes` via hand-built RFC 7578 multipart POST to `/audio/transcriptions`, `speak_bytes` via JSON POST to `/audio/speech`), zero-dep container duration inspection (WAV, M4A/MP4 `moov`/`mvhd`, FLAC, OGG, MP3), pre-upload byte/duration caps, 1-second silent WAV probe (`probe_transcribe`), secret redaction + output capping (`sanitize_transcript`), labelled transcript block (`transcript_block`), and chat-endpoint route diagnostics (`check_routes`). |
| `tools_audio` | `#648`: `transcribe {path, language?}` and `speak {text, path?, voice?, format?}` tools, registered conditionally when `[audio] transcribe` / `[audio] speak` name routes. `transcribe` reads through `tools::confine_read` over the run's read roots; `speak` writes through `tools::confine` against the one write root. |
| `comfy` | `#1850`: the ComfyUI client and the workflow-template engine. `Template::{load,parse,fill,bucket}` read a template file (`<template_dir>/<lane>/<model>.json`, ComfyUI **API format** plus a `_meta` block declaring slots, buckets and the optional upscale tail), substitute `{{name}}` by whole value (typed) or as text, drop the tail and rewire the save node when `upscale = false`, and refuse a file with no `_meta`, no save node or a leftover `{{slot}}` **before any HTTP**. `Renderer` is the client: `probe` (`/system_stats`), `object_info` (the pre-flight the graph is validated against — class, required input, COMBO membership), `submit` (`POST /prompt`, refusal body verbatim), `wait` (`/history` poll with the TOCTOU `/queue` check — a non-2xx `/queue` answer is an outage, never proof the job is gone (`#1924`) — and a deadline), `cancel` (`/interrupt` + queue delete), `collect` (host `output_dir` first with a stat/ceiling/stale guard, else `GET /view` streamed under `max_bytes`). One process-wide render lock for every lane; `RenderHook` is the before/after seam the GPU hand-off (`#1853`) plugs into, and the Rust holds no node structure of any model. |
| The graphs are files | `eclipse-core/src/comfy.rs` (`builtin_templates`, `models_in`), `eclipse-cli/src/generation_cli.rs`, `crates/eclipse-cli/src/main.rs`, `crates/eclipse-cli/tests/cli.rs` | `eclipse generation templates` resolves each lane by the same order `Template::load` uses and marks every graph `file` or `built in`, then names the configured stem per lane; `--export` writes the compiled-in graphs into `template_dir` and leaves an existing file alone unless `--force`, and the test asserts the written bytes are the tree's own, a second run keeps them, a file dropped into a temp `template_dir` flips its lane to `file`, and `--dir` moves both the report and the writing. |
| `comfy` (hand-off) | `#1853`: `CommandHook` — `[generation.gpu] pre_render`/`post_render` as an argv pair run around the queue+poll seam, without a shell, each in its own process group and killed at `timeout_secs`. A failed `pre_render` aborts the render (`Err` before submit); a failed `post_render` becomes a warning on the finished `Rendered`, never a lost artifact. `resolve_program` is the PATH/executable resolution `doctor` uses. |
| `comfy` (video lane) | `#1851`, `#1869`: `VideoRequest` + `Renderer::render_video` — the mode (`plain`/`i2v`/`firstlast`/`ref2v`) picks the template file, nothing about H3 is in Rust. The graph is `templates/generation/video/minimax-h3{,-i2v,-firstlast,-ref2v}.json` (compiled in, four files rather than one because a static graph cannot drop a node and an empty filename is not an absent one); the reference variant's diffusion model comes from `[generation.video] unet_ref2v` through the `unet_ref2v` slot, and its conditioning node is `MiniMaxH3ReferenceToVideo` (`ref_images.ref_image_0`) rather than a frame slot. `frames` is H3's `17n+5` snapped down, `wait_for` takes the lane's own 5400 s deadline, `collect` finds an artifact by shape so a `SaveVideo`/`VHS_VideoCombine` output is not missed, and `upload_image` stages conditioning frames through `POST /upload/image`. One `RENDER_LOCK` for both lanes. |
| `comfy` (music lane) | `#1852`: `MusicRequest` + `Renderer::render_music` — one template (`templates/generation/music/yue2.json`, compiled in), and the graph stays a file. YuE 2 has no BPM/key/language inputs, so those three keys are composed into the `style` string (language first) rather than wired; what reaches a node is `style`, `lyrics`, `seed`, `max_duration`, `steps`, `sampler`, `scheduler` and the checkpoint. `_meta.savers` maps `format` to a whole `Save…` node and `Template::with_saver` swaps it by id after filling, so `flac`/`mp3`/`opus` differ by file content, not code. Temperature/top_k/cfg stay template literals — the measured-good values — which is why no caller can widen them. Same `RENDER_LOCK`, same hook pair, deadline `[generation.music] timeout_secs`. |
| `config::settings` (nested lane) | `#1854`: `Config::settings` descends one level into a table of scalars, so `[generation.image]`/`[generation.gpu]` keys are settings (`generation.image.model`, `generation.gpu.pre_render`) while the tables themselves stay in `NOT_SETTINGS`. The unknown-key advice picks the shallowest matching path, so `web.model` still points at `provider.model`. |
| `comfy` (image edit) | `#1868`: `ImageRequest` + the same `render_image` — `reference` present picks the `-edit` stem and the sample starts from `TextEncodeQwenImage21`'s third output (the source's own grid), so an edit never consults `_meta.buckets`; the canvas the answer names is `reference_grid` (source aspect at about 1024², snapped to 32). `image_dims` reads PNG/JPEG/WebP headers so the graph is sized before the upload, and a file that is none of those is refused rather than guessed at. |
| `tools_generation` | `#1850`, `#1868`: `generate_image {prompt, aspect?, image?, seed?, model?, path?}`, registered only when `[generation] comfyui` names a route, under `cfg.tools.write_file` (it writes, `#780`). `read_picture`/`upload_picture` split the read from the staging so an edit can refuse a non-picture before anything goes over the wire, and `image` + `aspect` together is an `InvalidArgs` refusal because a bucket would crop the source. The `model` enum is the template stems found at registration, so a dropped file appears in the schema with no code change; the output path goes through `tools::confine` and an existing file is never overwritten; the result carries the relative path, the size, the prompt id and the `MEDIA:` line, never the bytes. |
| `skills` | Skills as files: the hand-written `SKILL.md` frontmatter parser, discovery across the four roots with shadowing by name, the prompt index under its budget, linked-file listing and `resolve_inside` (the one path-confinement rule for a skill's directory). Read-only; it knows nothing about tools or the prompt. |
| `skills_install` | `#1199`: getting a skill or a plugin onto this machine, and remembering where it came from — the source, the commit it was pinned to, and a refusal to overwrite an edit made after installing. |
| `session` | `SessionStore`: one SQLite database per state directory, `title_source`/`title_note` beside each title (`derived < llm < user`, enforced by a `CASE` in the `UPDATE`), the naming claim, the `SessionLock` guard, listing, search (names first, then messages), delete, export, retention/prune/auto-prune, crash repair, the guarded migration that adds each column a later release needed. |
| `maintenance` | `/restart` and `/upgrade` (`#1612`, `#1613`): the marker a restart leaves for the gateway that comes up (`take_marker` — once, and only while it is current), the cost line a confirmation carries, the `systemd-run --user` argv both verbs are detached with, and `queue`, which refuses on a box with no user manager rather than falling back to a `--system` unit. See *The two verbs that replace their own process*. |
| `cron` | `eclipse cron`: prompts that run on a timer. Three files under one root — `cron/jobs.toml` (yours to hand-edit; the tool and the CLI write the same format and nothing here rewrites a block it was not asked to), `state/cron.json` (what did) and `cron/runs/<job>/<ms>.md` (what came back). A `[[job]]` block may carry `max_iterations` (`#3004`: that job's own `RunOptions::max_iterations`; unset inherits `[agent]`, which is `unlimited` by default) and `session` (`#3004`: the conversation the job resumes each tick instead of starting cold — created on the job's own lane `bot:cron:<job>`, refused when the row is `native` or another bot's, so a tick can never append to somebody's own transcript). Both live in `cron/jobs.toml` and **not** in `config.toml`, so neither moves `CONFIG_VERSION`. |
| `commands` | The one slash-command table (`COMMANDS`) and everything derived from it: `lookup`, `matching`, `complete`, `parse`, `help`. Both terminal interfaces, `/help` and Tab completion read it, and so does the dashboard's parser — which is why it lives in core rather than in a front end, and why each row names its fronts as a list (`&[Tui, Repl, Web]`). See *One command table*. |
| `problems` | `#505`: one `Report` of everything the loaders complained about — plugin manifests, broken skills, the context notes a request is built from — each with a kind and the file it names. A re-read, not a cache: `collect` runs the same `plugins::load` / `skills::discover` / `context_files::for_config` a run does, so a fixed file disappears from the next answer. Read by `GET /api/problems` and the dashboard's problems pane. See *The loaders' report*. |
| `attachments` | `#499`: files on disk — the original at full size under `<workspace>/attachments/<session>/<sha256[:16]>-<name>.<ext>` (`#1349`) and a working copy at or under 1.5 MiB for the wire, the header-only size reader for PNG/JPEG/WebP/GIF, the ImageMagick/Pillow/ffmpeg probe and its three command lines, the least-recently-used byte budget, and `keep_file` for the kinds with no picture in them. See *A picture keeps both its facts*. |
| `goals` | `/goal` (`#172`): the typed line as a `Request`, the `Goal` record, the three-word judgement (`continue` / `done` / `blocked`), its prompt and its strict reader, and `manage` — the verb handling every front shares. Pure: the judgement call is `Agent::goal_after_turn`, the row is in `sessions.db`. See *`/goal`*. |
| `plans` | `#657`: the list a session keeps. `Item` / `Plan` / `Status` and the four rules a surface would otherwise re-invent — `validate` (an empty step is refused, naming it), `merge` (patched by `id`, in place, because position *is* priority), `one_in_progress` (the first kept, the rest demoted and named), and `summary` / `render_text` (`plan 3/8 · next #550`, the one line all three surfaces print). Pure: the rows are in `sessions.db` (`plans`, `plan_items`) and the tool is `tools_plan`. |
| `tools_plan` | The `plan` tool: `{items: [{id, content, status, parent?}], merge?}` — omit `items` to read. No `Policy` key and registered unconditionally, because it writes one row in the store the session already owns. See *A plan the session keeps*. |
| `tools_process` | `#2378`: the `process` tool (`list`, `status`, `wait`, `kill`) and the per-registry `ProcessTable` that `shell` hands `background: true` commands to. A job runs in its own process group inside the same per-call cgroup a foreground call gets (`memory.max`, `pids.max`, `cgroup.kill` on kill or exit), drains output through `Drain`, and lives as long as the Eclipse process does; the table holds 32 jobs and drops the oldest finished ones first. |
| `loops` | `/loop` (`#173`): the typed line as a `Request`, one record per session (`State` in `<root>/state/loops/<session>.json`), and the decisions that need no clock of their own — `due`, `record`, `pause`/`resume`, the `--until` verdict and its prompt, and `manage` (the verb handling every front shares). No agent, no provider: the run belongs to the front, and `loop_tick_begin`/`loop_tick_end` in `runtime` are the two calls it makes back into the record. See *`/loop`*. |
| `naming` | Two pure functions and one prompt: `derive` (first line, whitespace collapsed, 60 characters, cut at a word) and `clean_reply` (a JSON object, 1–8 words, one line, not the opening handed back). No store, no provider — so what counts as a usable name is testable without a model. |
| `question` | The second gate (`#714`): `Asked` is only ever built by `Asked::parse`, so its existence means well-formed — two to nine options, non-empty and distinct labels, one line of question — and a broken call is a `ToolError::InvalidArgs` that names the rule, never a menu. `Answer` is `Answered(words)`, `Declined(reason)` or `Deferred`; the loop hands the model the words verbatim, because a model reading `2` cannot tell a reordered list from the same list. The tool itself is registered `Allow` and never asks approval of itself: it *is* the gate, and its one channel is `Approver::ask`, whose default refuses in a sentence for a run with no front. |
| `token` | `random_hex` / `generate` (OS CSPRNG via `getrandom`) and `constant_time_eq`; used for the dashboard token, login ids and approval ids. |
| `auth` | The dashboard's human door: `Stored` (a `pbkdf2-sha256$<iterations>$<salt>$<digest>` hash that carries its own parameters), `hash_password` / `verify_password`, `Credentials::{Password, Token}` with `resolve` / `check` / `mode`, and `write_env_vars` (in-place edit of `.env`, `0600`). `ring::pbkdf2` at 600,000 rounds, `getrandom` salt, hex-encoded. See *The dashboard's sign-in*. |
| `error` | The single `Error` enum (`Config`, `Io`, `Parse`, `Provider`, `Session`, `MaxIterations`, `Cancelled`, `Stopped`) and `Result` alias (`thiserror`), plus the provider failure taxonomy: `ProviderFailure`, its `kind()` / `is_retryable()` / `status()` / `body()` / `request_id()` and `HttpFailure` with the body, request id, `Retry-After` and a hint worth acting on. |
| `diff` | `#656`: one parse of a unified diff into rows (`parse`), the pair of counts (`change`), the words a row carries (`label`, `+A −B`), the rows a tool result should be drawn as (`of_tool`), the rows a `write_file` should be drawn as from its own arguments and the checkpoint store's copy of what it replaced (`of_write`, `#1611`), and a surface-sized `preview`. Four renderers consume it and none re-reads the text: the TUI's tool block, the REPL's stderr printer, the dashboard's `calls::change`, and the page's own `applyChange`. |
| `md` | The parse of an assistant reply (`#901`): one `Line` per source line, each a `LineKind` (`body`, `heading`, `fence`, `code`, `fence_end`) and a list of spans (`plain`, `strong`, `em`, `code`, `link`, `image`, `bullet`, `bar`, and the token kinds `keyword`, `str`, `comment`, `number`, `func`, `type`). Line-oriented because a reply streams: `parse_range` slices a character range but always parses from the top, so a chunk that begins inside a fence is still code. Token colour comes from a small table per language, never a grammar, and an unknown language is one colour. The page paints the completed lines and, since `#1020`, draws the fragment after the last newline as an unparsed tail, so the paint rate follows the token rate rather than the line rate. |

**A wrapper owes `ask` too** (`#962`). The loop hands the tool a chain — `SerialApprover` around
`Logging` around the front, with `Judge` inside it when `approval = "smart"` — and `ask` is a
*defaulted* trait method, so a wrapper written without it compiles and silently replaces every
front's menu with the trait's unattended sentence. That is what happened between `#714` and
`#962`: three fronts could draw a question and none of them was ever called. All three forward now,
each for its own reason: `Serial` holds its gate first, because two menus open at once is the same
bug as two approval cards; `Logging` forwards without writing, because an answer is words and its
column holds verdicts; `Judge` forwards without consulting the aux route at all, because a ruling
on a menu would be inventing the words the model reads back as somebody's choice — and `ask` carries
no `Pending`, so there is no call here to rule on. `ChildApprover` is the one deliberate refusal: a
subagent's turn has nowhere to wait for an answer, and its sentence names the child rather than
blaming the run for being unattended. Any future wrapper owes `decide`, `answer`, `can_ask` **and**
`ask`.

### `eclipse-cli` modules

| Module | Purpose |
|--------|---------|
| `main` | `clap` definitions (global `--config`/`ECLIPSE_CONFIG`, `-y/--yes`; top-level `-s/--session`), subcommand handlers, `TtyApprover`, `startup_auto_prune`, export writer (`0600`, no overwrite without `--force`). |
| `setup` | `eclipse setup` and the first-run question: asks for the server, model, key, wire profile, tool preset, SearXNG, transcription endpoint and dashboard, then writes only the config lines it asked about (via `config::toml_set_string`) after proving the result parses. Probes what it can reach and — since `#1726` — writes what each probe answered into `<state>/setup.json` (`setup_record`) once the config has loaded. Never starts a server, never prints a secret. |
| `skills_cli` | `eclipse skills list` / `view` / `validate`, printing what `skills::discover` finds from the same roots the prompt index and the skill tools use. `validate` exits non-zero when anything is broken. Also the discovery the opening pane uses. |
| `scripts_cli` | `eclipse scripts list` / `run` / `cat` over `tools_script`'s own listing, `resolve` and `command`, so the CLI and the tool cannot disagree. `run` inherits stdio and exits with the script's code (`128+n` for a signal, `126` for a refusal, `124` for its timeout); it is bounded by `[tools] shell_timeout_secs` or a shorter `--timeout SECS`, and stops the script's own process group when the clock runs out (`#3013`). `cat` reads at most 1 MiB. |
| `loops_cli` | `/loop` in the terminal (`#173`): one `due` look per REPL turn, `last_reply` for the `--until` check, and the re-export of `loops::manage` so the plain REPL and the interface answer a `/loop` line in the same words. The interface's timer is `UiEvent::Tick`, not this module. |
| `repl` | Line reader: `rustyline` history (the most recent `[cli] history_size` entries, default `1000`, `0600`, duplicate suppression), Tab completion of the command word (`CommandHelper`), plain-stdin fallback. The REPL's slash-command dispatch is `repl_command` in `main`. |
| `markdown` | The ANSI painter over `eclipse_core::md` (only used when stdout is a colour TTY): an SGR code per span kind, and the `┌`/`│`/`└` frame a fenced block is drawn in. It decides nothing about what a line *is* — that is `md`'s job, so the interface and the dashboard cannot disagree with it. |
| `upgrade` | `eclipse upgrade [--check\|--dry-run]`: `locate` (marker → checkout), the refusals, the git steps through a `Runner` (so tests record the commands) and the exit verdicts. |
| `ui` | `Style` (ANSI, disabled when not a TTY or `NO_COLOR` is set), `EventPrinter` (turns `AgentEvent`s into stdout/stderr output), `sanitize` (escapes control characters). |
| `web_cmd` | `eclipse web passwd`: reads the password with echo off through `libc::termios` (an `EchoOff` guard restores the terminal even on an early return) or from stdin when there is no TTY, hashes it through `core::auth`, and writes `ECLIPSE_WEB_USER` / `ECLIPSE_WEB_PASSWORD_HASH` into `.env`. Prints the file and the two variable names, never a secret. |

### `eclipse-web` modules

| Module | Purpose |
|--------|---------|
| `main` | Args (`--config`/`ECLIPSE_CONFIG`, `--host`, `--port`), token-length check, `bind_addr` loopback enforcement, graceful shutdown on Ctrl-C **and `SIGTERM`** (`#425` — `systemctl stop` used to kill the process with in-flight runs and their cleanup still open). |
| `app` | Router, middleware (`guard_local_origin`, `require_login`), login store, SSE chat, approvals, questions (`#714`: `question_request` / `question_resolved`, answered through `POST /api/questions/<id>` with the label), secret prompts (`#2407`: `secret_request` / `secret_resolved`, `POST /api/secrets/<id>` with `{secret}` or `{decline}`, never stored), concurrency semaphore. |
| `terminal` | `#813`: the one socket in this crate. Four gates, then a pty with `$SHELL` on it in the workspace; the shape, the syscalls and the close codes are in *The terminal socket* below. |
| `loops_gateway` | `/loop` in the dashboard (`#173`): a sweeper started with the server that reads the records every five seconds and fires what is due, one task per tick; `Unattended`, the approver a tick runs under (a call that needs a card is refused with a reason, because there is no browser listening to a tick's stream); `manage`, which is `loops::manage` with `Owner::Gateway`. See *`/loop`*. |
| `verb` | The composer's slash commands, executed on the server (`#254`): one `notice` per line, no turn. A verb that changes something calls the same `apply_model` / `apply_reasoning` / `apply_setting` its API route calls, so a line and a click cannot disagree. |
| `index.html`, `login.html` | The two pages, embedded with `include_str!`; vanilla JS, no external assets. A run's SSE frames carry their log seq as `id` and the page resumes a dropped stream from the next seq (`#2503`); the model pill follows the open session's pin (`#2504`). The settings window (`#267`) is a `<dialog>` drawn entirely from `GET /api/settings`: the control from `kind`, a select's options from `choices`, the sentence from `about`, and `reset` from `is_default`. Its second pane (`#268`) is the three context files from `GET /api/context`: a textarea over the file as stored, a meter against the budget it is judged by (`own_budget` for `MEMORY.md`, `max_chars` otherwise), and a save that names an id. Its views are classes on `<main>` (`cron`, `mcp`, `problems`, `bots`, `flares`, `tasks`) toggled by one `setView`, and the ones whose markup the server may omit — the Bots tab and the Flares tab (`#171`) — are guarded so a page without them is the dashboard it was. The `tasks` view (`#713`) is the exception: its button is always in the document and carries `hidden` while the registry is empty, because the set of background runs changes under an open page and a button fetched into existence would leave the first run invisible until a reload; the rows are redrawn from `/api/tasks` on the event stream the page already holds. The Flares pane reads the run ledger (`/api/flares`, `/api/flares/<run>`) and expands a run in place; a child with a session is opened by the *same* `loadSession` every session uses. |

## Data flow

```
 CLI run / REPL ──┐
                  ├─► Agent::run(session, prompt, approver, on_event)
 web POST /api/chat ┘        │
                             ├─ lock session id (in-process), load transcript, repair dangling tool calls
                             ├─ append user message (persisted immediately)
                             └─ loop (≤ the run's budget: --max-iterations /
                                the web body, else agent.max_iterations):
                                  ├─ context: plan_trim → (reuse handoff | compile, plus one judgement call) → request messages
                                  ├─ provider.chat_stream(messages, tool specs) ── events: Delta
                                  ├─ append + persist assistant message ── event: Message
                                  ├─ no tool calls?  → done
                                  └─ a turn's tool calls, in three phases ── events: ToolCall, ToolResult
                                       ├─ 1. every call, in order: emit ToolCall, run the guards, check cancel
                                       ├─ 2. ToolRegistry::dispatch_call, ≤ tools.concurrency at a time
                                       │     ├─ unknown / bad JSON / deny  → error outcome
                                       │     ├─ ask → Approver (TTY / browser), one at a time
                                       │     └─ run tool → capped output
                                       └─ 3. results, committed in the model's order → persist tool messages
```

- The front-end supplies an `Approver` and an event callback; the core never touches a
  terminal or HTTP. The CLI turns events into text on stdout/stderr; the web server turns
  them into SSE events.
- `ToolRegistry::dispatch` never panics and never returns `Err`: every failure
  (unknown tool, invalid JSON arguments, denied by policy, declined by the user, tool
  error) becomes an `is_error` outcome that is sent back to the model as the tool
  result.
- `Deny` tools are not advertised in the tool specs sent to the model. `Ask` tools go
  through the `Approver`. `-y` in the CLI substitutes an `AllowAll` approver; it cannot
  override `Deny`.
- Tool output is truncated to `tools.max_output_bytes` on a character boundary with an
  `[output truncated]` marker, and the marker is counted **inside** that ceiling rather than
  appended past it (`#2009`). The whole answer is written to
  `<state_dir>/tool-output/<session>/<fingerprint>.txt` first and the cut text names that file
  (`#2685`), so what the cap removed is one `read_file` away rather than a second command: the
  directory is a read root, the name is an FNV-1a fingerprint of the answer so a repeat of the
  same call is one file, and the directory caps itself at 256 files / 32 MiB oldest-first. A spill
  that cannot be written leaves the marker alone and claims no path — a tool answer never fails
  because a spill failed. A tool that builds a list of its own — `plan`, `cronjob_manage`'s
  `list`, `skill_view` — caps it on a line boundary at the same size before the registry ever sees
  it, so a long answer is cut where it is made rather than after it was all allocated (`#2014`),
  and those three are deliberately **not** spilled: the list is a readout the model can ask for
  again with a narrower request, not the tail of a command whose run cost something.
  `skill_view` caps both halves of its answer this way: the body it renders and the linked file a
  `path` names (`#2127`). The plan's header, demoted ids and revision line are measured against that
  same cap as the steps, so the summary survives any list (`#2176`).
- **A turn's calls are gated, not raced.** At most `tools.concurrency` of them (default
  `1`, `0` read as `1`) run at once through a `tokio::Semaphore`, but the results are
  committed strictly in the order the model emitted the calls — completion order would
  break the `tool_call`/`tool_result` pairing a strict backend relies on. Guards run for
  the whole turn *before* any of its calls (a guard is policy about the turn, and checking
  them call by call would make "did anything run?" depend on the gate), and `Approver`
  calls are serialised behind a mutex whatever the gate is: two prompts on screen at once
  is a UI bug, and the second answer would resolve the first prompt.
- **Cancelling a turn aborts its whole batch**: the dispatch futures are dropped (a running
  `shell` child is killed on drop) and *nothing* from that turn is persisted, so the next
  run answers every dangling call instead of replaying half an answer. At concurrency `1`
  this means a call that completed just before the cancel is not stored either.
- **A turn's results are committed together or not at all (`#2165`).** The hook verdicts and the
  malformed-call guard are read for the whole batch before the first `tool` row is written, so a
  `Stop` cannot leave half a turn in the transcript: the calls that already ran keep the writes they
  made in the run's ledger, and none of their results is stored beside them. The approval rows are
  the one thing that pass still writes, because a call nobody answered is the intent a later turn
  has to pick up (`#547`).
- Exceeding the run's budget (minimum 1; `agent.max_iterations` unless the run overrides it) does
  **not** fail the run (`#2431`): the loop makes one final, tool-less request carrying
  `BUDGET_SUMMARY_NUDGE` — a stable constant, so a session projection can recognise the row it was
  stored as — and the reply is that summary of what was done, where it stopped and what is left,
  with `RunResult.ended` set to `RunEnd::BudgetReached`. An empty summary is retried once, a
  `think` span is stripped from what is delivered, and a summary call that itself fails (or comes
  back empty twice) falls back to `budget_fallback(budget, why)`, which names the budget and only
  the ways forward the registry actually serves (`/retry`, `/resume`, raise the cap). An interrupt
  during the summary call is `Error::Cancelled`, never the fallback. `Error::MaxIterations(budget)`
  stays for a cap reached with no summary to give — a delegation child that got nothing back.
  Messages are persisted as they happen, so a failed run leaves the transcript up to that
  point.
- Per-session locks are in-process only: two runs on the same id in one process are
  serialised; two **processes** (e.g. the CLI and the dashboard) writing the same
  session are not coordinated. The wait for that in-process lock is raced against the
  run's cancellation (`#400`): a turn queued behind another returns `Cancelled` as soon as
  Stop, a closed tab or a SIGINT arrives, instead of running only after the turn ahead of
  it finishes — and it therefore stops holding the surface's chat slot.
- If a run was interrupted after an assistant tool-call message but before the results
  were stored, the next run appends an "interrupted before the tool finished" result for
  each unanswered call (`repair_dangling_tool_calls`) so the provider does not reject the
  history.

`Agent::new` (used by tests) defaults to budget 0 and the judgement pass off;
`Agent::from_config` sets them from the config and builds the provider and registry.

## The loop and its extension surface

One turn is: assemble the request, ask the model, decide, run the tools it asked for, feed the
results back, repeat. Six places can differ between one deployment and another, and `hooks.rs`
exposes exactly those:

```text
run_start ─▶ [ model_select ─▶ completion_call ─▶ model ─▶ model_turn_finished ─▶ dispatch ─▶ tool ─▶ outcome ]* ─▶ run_settled
```

A [`LoopHook`] is an in-process trait; every method has a "carry on" default, so a hook that
only wants to observe implements one method and changes nothing else. `Agent::with_hooks`
registers them, and an agent with none is byte-for-byte the agent that existed before the
module did — the surface is additive, which is what makes it safe to add to a working loop.

**What each point may do.** `run_start` may stop before anything is stored.
`model_select` may name the route the **next** turn runs on (`#3000`) — a name the run may
reach, offered in the event; the default is the run's own route, a `ChainSource::Pinned` run is
never asked, and the selection governs one turn and is then dropped, the same rule a patch
follows. A hop a policy chose is recorded in `turn_routes` with `hop_kind = "policy"` and is not
a fallback: nothing failed, so no `Hop` is pushed and `route_health` is untouched.
`completion_call` may return a [`RequestPatch`] (preamble, temperature, max_tokens,
tool_choice, an active-tools allow-list, arbitrary provider params, extra `documents` inserted
after the system block, and a `history` replacement for the conversation) or stop.
`model_turn_finished` may repeat the turn, retry it with a feedback message, or stop.
`dispatch` may stop a tool before it runs, or return a repair — the name and arguments the call
should run with instead — and the call runs with the rewritten call. A tool an `active_tools`
allow-list withheld is absent from the request *and* refused at dispatch: a model that names it
anyway, or a repair that moves a call into it, reads an error instead of running what the turn
never offered (`#2108`). `outcome` may replace what the model will read.
`run_settled` is notification only.

**A patch is not sticky.** The event fires every turn and produces a fresh answer, so a hook
that sets `tool_choice: required` each time has built a loop, not a policy. The iteration cap
still bounds it: a repeat or a retry counts as a turn.

**Composition.** Hooks run in registration order. Scalars are last-writer-wins,
`extra_params` merge key by key, and two active-tools allow-lists **intersect** — union would
let a later hook re-enable what an earlier one forbade. The first non-`Proceed` instruction
from `model_turn_finished` wins, and a `stop` ends the chain, because a later hook should not
be consulted about a turn that will not happen.

**Hooks are awaited inline, so they must be cheap.** A hook runs in the way of the next model
call; anything that blocks is latency on every turn. A hook that needs to shell out, call a
network service or take its time is a plugin (`plugins.rs`), which has its own process, its own
timeouts and no access to the loop's memory. A stop still reaches the run while one is in flight:
`model_turn_finished`, `dispatch` and `outcome` — the three that run with both session locks held —
are raced against the cancellation flag, so a hook that never returns cannot keep the session
locked past a stop (`#2110`).

**Shipped hooks are named in config** (see [Reachability](#reachability-hooks-and-from_config)): the loop itself still ships none of its
own, and `[hooks] order` is how a user gets `redact-secrets`.

**What stays native, deliberately.** Cancellation, the iteration cap, the dangling-call repair
and the consecutive-malformed-call guard are guarantees, not policy: a hook must not be able to
break them, so they are not hooks. `max_consecutive_malformed_tool_calls` (default 0 = off)
counts tool calls that could not even be attempted — unknown tool, or arguments that are not
JSON — and fails the run once the count is reached, because a model stuck in a JSON loop
otherwise spins to `max_iterations` and reports "no final answer", which points at the model
instead of at the loop. `max_identical_tool_calls` (default 3, `0` = off) is the other half of the
same guarantee: it counts calls that were perfectly *usable* and identical — the tool's name plus
its arguments after the JSON is normalised, so re-spacing or re-ordering the keys is still the same
call — warns the model once at the threshold and stops the run at twice it. A repeated call cannot
have a different answer, so a streak of them is either a model that lost track (worth one sentence,
which is cheaper than ending a run it could still finish) or one that is degenerating (worth
ending).

**A streak, however, is the minority shape of a loop** (`#1745`). Two probes alternated for 154
iterations in a real session — check a download, re-list a directory — and every alternation reset
the streak counter to 0, so the guard reported nothing for two and a half minutes while the turn
burned its budget. Three tests now sit in the loop, and they are three because the shapes want
opposite answers:

- **A cycle, frozen.** The last `cycle_capacity` observations — `CYCLE_HISTORY` (64) by default,
  and four entries per lap of the configured stop threshold when that asks for more, because a
  history shorter than the laps it counts makes the stop unreachable (`#2111`) — are kept as
  `(call identity, result digest)` triples and `trailing_cycle` looks for the shortest period
  2..=`CYCLE_MAX_PERIOD` (4) whose trailing laps are all identical to the final one. Identical means
  the *call* and its *answer* both repeated: a lap that returns what the lap before returned cannot
  tell the model anything. One sentence at `max_identical_tool_calls` laps — once for that cycle,
  and again for a different one or after a write moved the world (`#2106`) — the end of the run at
  twice that: the streak guard's own pair of numbers, because it is the same judgement about a
  longer unit.
- **A poll, moving.** The same two calls with an answer that changes every lap (a file growing, a
  log advancing) is not a cycle by that test and must not be called one — an honest wait looks
  exactly like it from the results alone, and a guard that fired on it would forbid the one
  legitimate way left to wait for a slow command. So what is counted is the *rate*: one identity
  asked `4 ×` the threshold times in one turn (12 at the default) earns a sentence naming the count
  and the way out — `sleep` inside one call, within `shell_timeout_secs` — and `8 ×` ends the run.
  Both multiples of a key a person already set rather than two keys of their own: a config shape
  change to say the same judgement twice is how a settings file becomes a second program. A
  successful `write_file` or `patch` resets that count, because an edit between two identical calls
  is what makes the second one a new question — twelve honest re-runs of one test command are work,
  and this is the only thing in the loop that can tell them from a poll.
- **Neither, for a call that is different.** The tests pin the negative as hard as the positive: two
  laps of an A,B cycle is below the warning, and a run whose calls differ keeps no note in its
  transcript.

The three notes are the same mechanism as the streak's (a `Message::user` appended after every
result of the turn, `#1685`) and only one is written per turn — the cycle's, then the streak's, then
the poll's — because a transcript carrying three sentences about one lap is noise, and the cycle is
the sharpest description of what the model just did.

**A run that only reads is not repeating a call, and it earns its own line (`#2596`).** Every reply,
tool result and run-authored note pushed into the live `history` is stamped with the `seq` the store
allocated (`append_seq`), so `span_of` can report the window a drop covers (`#2591`). Separately, a
tool call that writes no file and moves no plan step increments a stall counter: at `STALL_STEPS`
(60) the run appends one user note, emits a `Notice` event and logs a `stall:` line naming the mix
of calls; at `STALL_STOP_STEPS` (120) it stops with a sentence naming what it was doing. A
successful `write_file` or `patch`, or a changed plan revision, resets the counter, and a run whose
registry holds no write tool and no plan step is exempt. `compact::result_from` reads a shell
result's own first line (`exit code: N`) before any text heuristic, so stdout quoting `error:` no
longer marks a successful call as failed (`#2595`).

**Every stop names a warning the model was actually sent (`#2168`).** The sentence is stored — and
marked told — at the end of the turn that earned it, and only the note that won the one-note rule is
marked: a note that rule dropped is said again on the next call, and a turn that ends on an approval
neither stores the note nor stops. A stop may therefore not claim a warning the model never read,
which is what a flag set before the sentence existed used to do.

A script's licence is the third of these guarantees rather than a setting
(`tools_compose.rs`, `#1639`). A call from inside `execute_code` reaches the registry through
`tools_bridge.rs`, and a scripted call has nowhere to pause, so an `ask` tool met there used to be
refused outright. The licence fixes the granularity, not the gate: the execution's own card names
the tools `[tools] compose` grants, and `ToolRegistry::dispatch_authorised` skips the prompt only
for a tool that grant covers. Three facts make it safe rather than a blanket pass. The licence is
`Some` only when a **person** answered — `Decider::User`, not `--yes`, `/yolo` or a `Policy::Allow`,
which is why the decider travels into the tool through `CallScope::authority`. Durable-state names
(`DURABLE`, plus `memory`'s write actions) are refused by the grant whatever the config says, and a
name the config got wrong is dropped with a sentence from `config check` rather than failing the
file. And the bridge bounds one execution at `MAX_CALLS_PER_EXECUTION`, because
`max_identical_tool_calls` is a model-loop guarantee and never sees a script — so a script
retrying a refusal stops in seconds and the refusal says a retry cannot help.

`documents` and `history` are applied by the loop before the provider is asked (the provider
trait does not grow new fields for them): the system prompt is kept, the conversation after it
is replaced when a hook supplies one, and the extra documents are spliced in right after the
system block. They are this turn only — never stored — so a transcript reads as if the turn had
no extra context.

`RequestPatch` reaches the wire through `ChatProvider::chat_stream_patched`. A provider that
cannot express a patch **refuses** it rather than dropping it: a hook that set `tool_choice` and
a provider that ignored it would make the model look irrational for a reason nothing in the
transcript records. The OpenAI-compatible provider applies patch fields after the profile's, so
a per-turn decision beats a standing one.

### Reachability: `[hooks]` and `from_config`

`[hooks] order` names shipped hooks;
`hooks::from_config(&Config, &SessionStore) -> Result<LoopHooks, Error>` is the only place that
turns the section into hooks, and `Agent::from_config_reporting` calls it once, after it has
built the store. It takes the store because `recall-sessions` reads the archive, and a hook that
derived a session directory of its own would be a second opinion about where sessions live.
Every run path therefore gets the same hooks — `run`, the REPL, the TUI, each dashboard path and
the `delegate` child — because they all build their agent there. An embedder that wants its own
hooks still uses `Agent::with_hooks`.

*Why `order` plus tables, and not one table per hook.* The composition order is a decision, and
TOML tables have none; a list carries it. A table by itself cannot switch a hook on, so a
`[hooks.<name>]` table whose name is not in `order` is **refused at load**: it is configured and
would never run. `HooksConfig` reads the section with `#[serde(flatten)]` so that serde drops
nothing, and `hooks::validate` then accounts for every key: unknown name (listing the ones that
exist), duplicate name, unknown table, a table outside `order`, a table for a hook that takes no
settings, an unknown key (listing the accepted ones), a bad `allow`. `load_with_profile` runs it
and reports `Error::Parse` naming the file the offending section came from (the profile overlay
when it has a `[hooks]`, else the main file). An absent `[hooks]` is
`order = ["redact-secrets"]`: only redaction on by default — `recall-sessions` is off, for the
reason below — and `order = []` is the off
switch. `order = []` registers no hooks, so the
agent is the one M9 shipped.

**`recall-sessions` is an `on_completion_call` hook returning `RequestPatch { documents }`.**
It is the archive read as memory, and the reason the tool alone was not enough: a tool the model
may call only helps a model that suspects it should call it, so a fact from last week was
reachable in principle and absent in practice. The gate is `messages.last()` being a user
message — true for the first model call of a prompt and false for every tool round-trip after
it — which is what makes it once per prompt without per-run state. Prompts shorter than
`min_query_chars` are not searched; the current session is excluded (`include_this_session`), as
are `subagent:` rows, whose content is the parent's own work.

*How it scores.* `recall_terms` lowercases, drops words under three characters and a stopword
list, dedupes and takes ten; then each term is one `SessionStore::search` call (12 hits) and the
results are merged into `(session, seq) → number of terms matched`. Per-term queries rather than
one query because the store's FTS requires *every* word of a query in one message, which for a
whole prompt matches nothing. The best row per session wins (score, then recency), sessions sort
by score with `#3017`'s demotion as a tie-break (`automation_rank`: `api` and `subagent:*` rank
below a session the person wrote; `bot:*` and `flare:*` never reach here, `search` leaves them
out), `results` truncates. And only the **top** hit carries the full snippet window — the rest
get the headline row — so the cap buys more sessions instead of a long excerpt each. No model is
involved at any point, so the block cannot contain a
fact that was not in the archive.

*What it costs, and the cap.* One `list()` plus up to ten FTS queries per prompt — microseconds
on a local database, and nothing at all when the archive is empty or the prompt is short.
`budget_chars` covers the heading, the rows **and** the trailing pointer; the pointer is measured
before the rows are laid out, so a budget that cannot fit both injects nothing rather than
emitting a document that breaks its own cap. Rows that do not fit are counted in a
`… N more match(es) not shown` line when there is room for it, and the hook reports once per run
(`note: recall-sessions added 2 excerpts from 2 earlier session(s)…`) through the same `Reporting`
sink as the filter.

**`redact-secrets` is an `on_outcome` hook returning `ReplaceOutput`.** That is the only point
that can stop a secret before the model reads it: `on_completion_call` cannot edit the messages it is given
(`RequestPatch` adds documents and replaces the conversation, but does not rewrite it in place)
and `on_dispatch` can only rewrite a call as a whole — name and arguments together — not pick
one out of a call and leave the rest alone.
The corollary is a limit, not a detail: the user's prompt and the model's own tool arguments are
never scanned. The replacement is what the runtime stores, so the transcript and SQLite hold the
redacted text; `runtime.rs` tests read the raw database and WAL bytes to prove it.

**The scanner** (`redact.rs`). `scan` is one left-to-right pass: at each position it tries each
matcher and, on a hit, emits the label and jumps past the span. `redact` repeats the pass up to
`MAX_RESCANS = 8` times until nothing changes, which is what makes the output idempotent (a
replacement can expose a new match at a seam, e.g. a label next to a `Bearer`); labels are never
re-matched because `[redacted:…]` regions are skipped. Cost stays linear on hostile input by
three caps: a span already taken is never rescanned, the assignment name run is capped at 65
bytes, and the private-key footer is searched for within `MAX_KEY_BODY` (16 KiB) only; a longer
block falls back to the run of base64 lines that follows the header. A fuzz test and a
pathological-input test guard both properties. `allow` strings are literal, and a hit is skipped
only if it lies wholly inside one.

**Precision over recall in the assignment rule.** A value shaped like a name out of code — an
uppercase letter inside it and no digit (`token: AccessTokenRequest`, `MY_SECRET_VALUE`) — is not
taken under a name other than a password, because the filter reads far more code than secret
files and a redacted field name misleads the model on every read of a source tree. A lowercase
run (`token=abcdefghijkl`) is still taken: that is what an unremarkable `.env` token looks like.
The trade is explicit — an all-letter camel-case secret escapes this rule, while the prefix rules
(`sk-`, `ghp_`, `AKIA`, …) catch the real keys regardless of shape.

**Reporting.** `RedactSecrets` counts replacements per session and, on `on_run_settled`, says
so once and forgets the session. `Reporting` chooses the sink: stderr (CLI), a collecting sink
the TUI drains into a transcript note on `Done` (stderr would garble the alternate screen), and
`stderr_once_per_process` for the dashboard, where a per-run line would be noise in a process
that serves many runs. A `delegate` child shares the parent's `LoopHooks` (`DelegateTool::with_hooks`)
and reports on its own session.

## Configuration resolution

Order, lowest to highest precedence:

```text
built-in defaults  <  config file  <  shared .env  <  profile .env  <  environment
```

1. Defaults (`Config::default`).
2. `Config::load_with_profile` reads the `.env` chain first — the TOML may refer to it.
3. The TOML file: path from `--config`/`ECLIPSE_CONFIG` (must exist), else
   `<home>/config.toml`, where `<home>` is `$ECLIPSE_HOME` or `~/.eclipse` (may be
   absent: then defaults). Unknown policy/`fetch_html` values are a parse error.
4. The profile overlay (`profiles/<p>/config.toml`) deep-merged on top: tables merge key by
   key, arrays and scalars replace.
5. `Config::apply_env` — `ECLIPSE_BASE_URL`, `ECLIPSE_MODEL`, `ECLIPSE_API_KEY`, else the
   variable named by `provider.api_key_env`.

One lookup function serves steps 2–5, so interpolation and environment overrides can never
disagree about what is set:

```rust
let dotenv = Dotenv::load(env, profile)?;                  // shared, then profile
let lookup = |k: &str| env(k).or_else(|| dotenv.values.get(k).cloned());
```

**`.env`** (`dotenv.rs`) is plain `KEY=VALUE`, layered shared then profile, and is a
fallback rather than an override: the real environment always wins, because exporting a
variable to test something must not be silently ignored. Parsing rules that matter: `#`
comments (only at line start or after whitespace), optional `export` prefix, single quotes
literal, double quotes honouring `\"` and `\\` only, **no interpolation and no command
substitution inside `.env`** (recursion there would make the file's behaviour depend on its
own earlier lines), a BOM and CRLF tolerated, invalid UTF-8 refused with the path.

**`${VAR}` in `config.toml`** (`interpolate.rs`) is substituted *after* parsing, on string
values, so a comment that mentions `${HOME}` is documentation rather than a reference. Two
forms: `${VAR}` and `${VAR:-fallback}` (the shell's `:-`: unset *or empty*). An unset
variable is an error naming both the file and the key — `provider.api_key: NOPE is not set
(referenced as ${NOPE})` — because a provider that silently receives `""` fails much later
and much less clearly. `$$` escapes a literal `$`; a lone `$` is left alone, so prices and
regex anchors survive. Defaults may contain their own reference (`${A:-${B}}`), so braces
are matched by counting.

**Secrets.** `config init` writes `config.toml` (`0600`) plus the `.env` beside it (`0600`)
holding a generated 256-bit `ECLIPSE_WEB_AUTH_TOKEN`; the config refers to it as
`auth_token = "${ECLIPSE_WEB_AUTH_TOKEN}"`. `--force` replaces the config and **never**
touches an existing `.env`: that file holds the user's secrets, and consent to rewrite a
config is not consent to lose them. `config show` prints which `.env` files were read, never
their values, and redacts by key name — anything matching `token`, `secret`, `password`,
`api_key` or `*_key` — rather than by a list of known fields, so a new setting called
`api_token` is covered the day it is added. Keys ending in `_env` are variable *names*, not
values, and are printed as they are. A value whose key is a URL (`*_url`, `remote`, `releases`,
and the bare `url` an `[[mcp]]` entry keeps its endpoint in) is printed as written — that is how
you check what you configured — with its basic-auth userinfo and its secret-named query
parameters scrubbed first, so `https://user:pw@host/mcp?token=…` reads
`https://<redacted>@host/mcp?token=<redacted>`. The same scrubbing covers the `http <url>` line
`mcp list` shows, because it is the same endpoint on another screen (`#539`).

Other environment inputs: `ECLIPSE_HOME` (the root), `ECLIPSE_CONFIG` (path), `HOME`,
`ECLIPSE_PROFILE`, `NO_COLOR` (CLI styling). **XDG variables are not consulted** — the root is
one directory, so a `~/.config/eclipse` or `~/.local/state/eclipse` is never read. `process_env`
treats empty values as unset. CLI flags `--host`/`--port` (web) override `web.host`/`web.port` afterwards.

Derived paths: state dir `<home>/state` (a profile's is `<home>/profiles/<p>/state`); sessions dir
= `sessions.dir` (with `~` expanded) or `<state>/sessions`; workspace root =
`tools.workspace_root` or the current directory. `Config::require_provider` demands a
non-empty `base_url` and `model` and is called when building an `Agent`; the endpoint is
`<base_url minus trailing "/">/chat/completions`.

`[cli]` and `[web]` are the two sections that change how the program behaves rather than
what it talks to. Each field has exactly one consumer, and the consumer owns the decision:
`cli.color` is applied in `Style::with_color_pref` (`Some(false)` never colours, `Some(true)`
colours only where the stream is a terminal, `None` keeps detection), `cli.markdown` defaults
to *the resolved colour* rather than to a constant — in a pipe you want the `**` you typed;
`cli.approval = "auto"` and `--yes` both funnel through `main::allow_all`, so a written-down
decision and a typed one cannot disagree; `cli.history_size` is the rustyline cap, with
anything under 1 read as 1 (rustyline rejects 0, and nobody means "no history");
`web.session_ttl_hours` feeds one `Duration` used by both the cookie's `Max-Age` and the
server-side expiry — split them and the browser keeps a session the server has forgotten;
`web.default_profile` is resolved by loading the config *again* with that profile named, so
the overlay, session directories and plugin set are what a `--profile` run would produce.
`0` for the TTL means "unset" (the default, 12h), not "expire at once", and the value is
clamped to a year because logins live in memory and cannot outlive the process anyway.

**Routes (`config.rs`).** `ProviderConfig` gains `fallback: Option<Vec<String>>` and
`route: Vec<RouteConfig>`; a `RouteConfig` is a name plus a flattened `ProviderConfig`, with a
hand-written `Deserialize` so a wrong-typed value names the route and the key (serde's
`flatten` would otherwise report only `provider.route`). `[provider]` is the route `default`
and is "present" when `declares_connection()` is true — it names a `base_url`, a `model` or a
key. Tuning keys alone (`max_retries`, `temperature`, …) do not make one: a block like that
names no server, and treating it as a route would offer the user a `default` they cannot use.
`Config::validate_routes` runs at the end of
`load_with_profile`. `Config::pin_route(flag, env)` records `--route`, else `ECLIPSE_ROUTE`
(process env, then the `.env` chain); `Config::chain()` returns a `Chain` of `NamedRoute`s
with a `ChainSource` of `Pinned`, `Fallback` or `Default`, and `require_provider` is now
`chain().map(|_| ())`. `ECLIPSE_BASE_URL`/`ECLIPSE_MODEL` apply to `[provider]`;
`ECLIPSE_API_KEY` only when `[provider]` is present; each route resolves its own
`api_key_env`. `to_toml_redacted` already recurses, so route keys are masked as
`[provider]`'s are.

Defaults: `provider.timeout_secs = 120`, `stream = true`, `max_retries = 3`,
`retry_base_delay_ms = 2000`, `context_budget_tokens = 0`;
`agent.max_iterations = "unlimited"`; tools `read_file`/`write_file`/`patch = allow`,
`shell/fetch/search/script/execute_code/delegate = ask`,
`shell_timeout_secs = 30`, `fetch_timeout_secs = 20`, `fetch_html = text`,
`search.url = ""` (no `web_search`), `search.results = 5`, `search.safesearch = 0`,
`search.timeout_secs = 8`,
`max_output_bytes = 32768`, `concurrency = 1`, `shell_allowlist = []`; `sessions.retention_keep_days = 0`,
`retention_keep_count = 0`, `auto_prune = false`, `lock_wait_secs = 30`; `web.host =
127.0.0.1`, `web.port = 8787`, `web.session_ttl_hours = 12`, `web.terminal = false`; `cli.color = None`,
`cli.markdown = None`, `cli.approval = ask`, `cli.history_size = 1000`.

The three tool rows above are `ToolsConfig::default()`. The starter `config.toml` that every
`config init`, `eclipse setup` and `install.sh` writes (`SHIPPED_SPELLING`) sets
`write_file = "ask"` and `patch = "ask"` instead, so an install made by any of the three prompts
for both.

## Context files: discovery, budgets and assembly

The system prompt is assembled per agent, not stored: `agent.system_prompt` is only the base.

```
[agent] system_prompt
<config>/memory/AGENT.md                global: the profile's own when one is in effect
<workspace>…/AGENT.md                   nearest last, walking up to the repo root
  (plugin prompt fragments)
<config>/memory/USER.md
<config>/memory/MEMORY.md
## Skills                                 the index, no path: it spans several directories
```

Every file layer is labelled `## <file> (<canonical path>)`. Paths are canonicalised: a label
reading `repo/sub/../../home/...` helps nobody, and the label exists precisely so a bad rule
can be traced to the file that carried it.

**Discovery.** The walk starts at `tools.workspace_root` (the current directory by default) and
goes up, taking `AGENT.md`, or `.eclipse/AGENT.md` when there is no plain one, and `AGENTS.md` /
`.eclipse/AGENTS.md` as a last-resort alias (`AGENT.md` is the documented name and wins; the dotted
copy beats a plain alias, because `.eclipse/` is this program's own shelf). It stops *after*
the directory holding `.git` — that directory is the project root and its file belongs to the
project — and never above `$HOME`. The list is reversed before injection so the innermost file
is applied last. `MAX_WALK = 64` bounds a pathological tree.

**A project file is read confined to the tree the walk covered** (`project_walk` returns the
directory the walk stopped at, and `read_layer` requires the canonical target to be under it).
The walk covers `read_file`'s boundary here too: a symlink is followed — a dotfiles checkout
works — but only when it resolves to a regular file inside the project, so `AGENTS.md ->
~/.ssh/id_rsa` in a cloned repository contributes nothing and lands in `Context::notes` saying
why. The config-directory `AGENT.md` passes no boundary: it is the operator's own file. Every
layer, wherever it lives, must be a regular file (`metadata().is_file()`, so the check follows
the link and rejects a FIFO that would block startup), and the read is capped at
`MAX_LAYER_BYTES` (1 MB) with `take` before anything is allocated — `clip` bounds what is
*injected*, never what was read.

**Truncation** is per file: past `agent.context_file_max_chars` (6000) the head and the tail
are kept with `[… truncated: N chars …]` between them, cut on character boundaries.
**The total budget** is `agent.context_files_budget_chars` (12000). Past it, whole layers are
dropped cheapest-first: the broadest `AGENT.md`, then the narrower ones, then `MEMORY.md`, then
`USER.md`. The **last survivor is clipped rather than dropped** (below `MIN_CLIP = 120` chars of
room it goes too) — a 9000-character `USER.md` losing its tail is recoverable, an agent that no
longer knows who it is talking to is not. Every drop and clip lands in `Context::notes`, which
`eclipse context show` prints; nothing is cut silently. Both caps are **hard**: `clip` counts the
`[… truncated: N chars …]` marker inside the budget, so a 6000-character cap yields at most 6000
characters, and below the marker's own size it falls back to a compact `[…Nc…]`.

**The skills index is the last layer, and has its own budget.** It is built by
[`skills::index`](#skills-parsing-discovery-and-the-index) and attached with
`Context::with_skills`, so `for_config` stays the single place that gathers the prompt. It does
not count against `context_files_budget_chars` and the file budget never drops it: a skill
index squeezed out by a long `AGENT.md` would be a silent failure, and one the user could not
fix from the file they were editing. What it leaves out, and every broken skill, goes to
`Context::skill_notes`, which `context show` prints and the CLI warns about on stderr at
startup. `for_config` takes the loaded `Plugins` because a plugin's `skills/` directory is one
of the roots.

**Memory is injected as a list.** `MEMORY.md` stores entries separated by a line holding `§`,
but the model is given `- entry` lines: the separator is storage, and a model reading `§`
between facts is reading noise. `USER.md` and `AGENT.md` go in verbatim — they are prose the
user wrote for a model to read.

**A starter is written once, and never revisited.** `seed_context_files` creates `AGENT.md`,
`USER.md` and an empty `MEMORY.md` in a memory directory that lacks them, and skips any that exist.
The starter text is compiled into the binary, which makes it look like a shipped asset to keep in
sync with the copy on disk; it is not. A better draft in a later release reaches the *next* install
— a new prefix, or a profile whose `memory/` has no such file — and never an existing one. There is
no `--force`, no merge and no marker block inside these three, because unlike `config.toml` they
cannot be regenerated from anything the tool knows. `config init` and `setup` are the only callers,
and `install.sh` runs neither under `--upgrade`, so an upgrade cannot reach `memory/` at all (#295).

**The settings file is generated, and the manual is generated from the same place.** `starter_config()`
serialises `Config::default()`, adds [`settings::ABSENT_BY_DEFAULT`] for the keys whose only default
is absence, applies `SHIPPED_SPELLING` (the `Option<String>` keys and the two write policies), and
renders sections in a fixed order. So a field added to a struct reaches the next `config init`
without a second edit, and `the_starter_config_carries_every_setting_the_build_reads` compares the
file's keys against `Config::settings()` — the assertion is against the catalogue, not against a
list written beside it.

Two kinds of line, and the difference is the convention: `key = value` is in use, `key = ""` is not
in use, and `# key =` is a key whose "off" state no value could express (a temperature, a cap, a
colour). TOML has no empty number, so absence is the spelling and a comment is how the file still
shows the key. `settings::set_in_text` turns a commented line into a real one, which is why
`config set` works on a key the file does not yet set.

`empty_is_none` (a `serde` `deserialize_with` on the eleven `Option<String>` file fields) is what
makes `api_key = "${X:-}"` mean "no key" rather than "the empty key" when `X` is unset — without it
the request goes out with a bearer header holding nothing and the failure appears at the far end.
The same rule is applied to `.env` in one place (`Dotenv::load` drops an empty assignment, and a
later empty line *removes* an earlier value), which is what lets the shipped `.env` name every
variable and set none. `KNOWN_WHEN_EMPTY` in `config/check.rs` exists because that rule makes those
keys disappear from the *loaded* config: without it the shipped file reports seven of its own keys
as spellings nothing reads. A `[[provider.route]]` entry answers to that list as well as to its own
table, because the entry *is* a `ProviderConfig` (`#[serde(flatten)]`): without that inheritance a
route's `api_key` resolved by `apply_key_env` was reported as a spelling nothing reads (`#496`).

The manual (`eclipse-cli/src/docs_cli.rs`) renders `config docs`: `html` beside the config, `json`
and `text` to stdout, plus `config explain <key>`. The words come from `settings::about` and
`settings::choices` — the same two tables the settings window and `config keys` read — so a key
cannot be explained one way in a page and another way in the program. A secret's `now:` line goes
through `settings_cli::shown`, the reader `/settings` uses, so it reads `(set)` or `(not set)`:
`Setting::rendered` already withholds the value, and a redaction that cannot tell a key that is set
from one that is not answers the only question that page is asked (`#595`). `ENV_ABOUT` does the
same for the variables, and a source scan
(`every_environment_variable_the_build_reads_is_classified`) fails the build when a new `ECLIPSE_*`
literal appears in no list.

**Bringing a file forward is a three-way merge, not a rewrite** (`config/migrate.rs`).
`CONFIG_VERSION` is stamped as `config_version = <n>` at the top of the file — the shape of the file,
not the release, and metadata rather than a setting (`config set` refuses it). The number lives in
`crates/eclipse-core/src/config.rs` and is the one the shipped starter writes; it is not quoted
here because a copy of it goes stale the day it moves (`#2862`: it read `3` for eleven shapes). It
moved to 2 when 0.16.0 added `[search]`, to 3 when `#509` slice 3 added `[gateway]
telegram_poll_timeout_secs`, and to 19 when `#1487` gave a bot `reactions` and `#1486` gave
`[memory]` its three `bank_recall` keys —
one bump for both, because they shipped together (`tests/config_shape.rs` freezes the shipped key list per
version, so a key
added without the bump fails the suite instead of shipping as a no-op (`#702`).
`plan(ours, base, theirs)` takes the file, the template it was generated from, and `starter_config()`, and decides:

- a key *theirs* sets that *ours* does not → added at the shipped value;
- a key with no shipped value → added as a comment, which is how the file says "present, not in use"
  for a key whose off state has no spelling;
- a key *ours* still holds at *base*'s value while *theirs* differs → the default moved, take it;
- anything else → kept, whatever the new build prefers. This is the rule the module exists for, and
  `a_default_that_moved_is_applied_only_where_the_file_still_held_it` is the test that fails if it
  regresses;
- a pair in `RENAMED` → value moves to the new name, the old line is commented out as a record. The
  table is empty until there is a rename; `a_renamed_key_keeps_its_value` drives it with a fake pair
  so the mechanism is proven before it is needed;
- nothing is ever deleted. A key this build does not know is left alone and `config check` names it;
- a file whose `config_version` is **newer** than `CONFIG_VERSION` is refused, not migrated: `from >
  to` is not "one shape behind", it is a file written by a build that knows keys this one does not,
  and stamping the older version over it would take it backwards.

The baseline lives at `<config dir>/state/config.baseline.toml` (`write_baseline`, called by
`config init` and by every migration), because "the operator chose 120" and "0.9.0 shipped 120" are
indistinguishable without it. A missing baseline degrades to additions only and `Plan.baseline_missing`
says so in the output. Every edit goes through `settings::set_in_text`, so a hand-written comment
above a moved key survives; the file is copied to `config.toml.bak` before the first change; and the
whole result is read back through `Config::from_toml_str` before it is written, so a migration cannot
produce a file the build will not load. A file that does not parse is refused rather than migrated,
because there is no way to know what the operator meant by it.

`eclipse upgrade` runs the migration as a **subprocess of `<prefix>/bin/eclipse`**, not in-process:
the process doing the upgrading is the build being replaced, and its idea of "the settings this build
reads" is the one being upgraded away from. A failed migration is a warning and exit 0 — the
binaries were replaced and a config one shape behind still loads. `doctor` warns when a file is a
shape behind and names the command, which is the path an `install.sh --upgrade` takes.

**Writes.** `memory` is the only built-in tool that writes outside the workspace, and it exists
to write exactly one configured file. Every mutation goes through one path: take
`<file>.lock` with `flock` (5 s wait, then a config error naming the file), read, decide, check
the budget, write `<file>.tmp<pid>` at `0600`, `rename` over the file. A reader therefore never
sees half a file, two writers serialise, and a crash leaves either the old file or the new one.
Refusing past the budget returns the current entries, so the caller can prune instead of
guessing. `memory` is registered with `cfg.tools.memory` (`ask` by default, prompting when a write
carries a verbatim run from a tool result in the same turn): it writes the agent's state, not the
user's data, and every change is reported in the transcript.

**The dashboard's editor is the second writer, and it is the same writer.** `context_files::editable`
returns the three files as `Editable` rows and `write_file` writes one; both are public because
`GET`/`POST /api/context` are a thin layer over them (`#268`). The body carries `"agent"`, `"user"` or
`"memory"` — [`Which`], a closed set — and the path comes from the same discovery that builds the
prompt, so a request cannot name a file the prompt would not read. `MEMORY.md` is written through
`Memory` (its lock, its budget, its rename); `USER.md` and `AGENT.md` are written by
`memory::write_file_atomically`, the helper that type now calls, so a page that creates `AGENT.md`
creates it at `0600` with the same temp-then-rename guarantee. A save over `MEMORY.md`'s budget is
refused in that file's own words rather than clipped — a `MEMORY.md` losing its tail silently is
exactly what its budget exists to prevent.

## Skills: parsing, discovery and the index

`skills.rs` is read-only and has three jobs: turn a `SKILL.md` into a `Skill`, turn a list of
directories into a `Report`, and turn a report into the text the prompt carries.

**The parser is hand-written.** The workspace has no YAML crate in its offline registry cache
and takes no new dependencies for roughly a dozen keys. It reads the subset real skills use —
plain and quoted scalars (`"…"` with escapes, `'…'` with `''`), flow sequences (`[a, "b, c"]`),
block sequences (`- a` lines), block scalars (`|`, `>`, with chomping markers), trailing
` # comments`, empty values, CRLF and a byte-order mark — and **skips everything else**. A key
Eclipse does not read is never parsed, so a nested block such as Hermes' `metadata.hermes`
(whose `tags` are *not* the skill's own `tags`) cannot fail a skill, and neither can a
malformed value under a key nobody asked about. A malformed value under a key it *does* read
(an unclosed quote on `description`) is an error naming the line.

**Errors are values.** `parse` returns the reason as a sentence, and `discover` keeps a skill
that fails in the `Report` with that reason: missing `name` (including a file with no
frontmatter), an unterminated fence, an empty body, bytes that are not UTF-8, a `SKILL.md` that
is a directory or not a regular file, an unreadable file. A broken skill is listed by
`skills list`, named by `skills validate` (exit status 1), and left out of the prompt index with
a note. A missing `description` is *not* an error: Hermes skills have been written without
one, and the index then shows the name alone.

**Discovery** searches four roots in this order, and a later skill shadows an earlier one of the
same `name`:

1. `<config dir>/skills` (`shared`)
2. `<config dir>/profiles/<p>/skills` (`profile:<p>`)
3. `<workspace>/.eclipse/skills` (`workspace`)
4. `skills/` inside each *loaded* plugin's directory (`plugin:<name>`), in plugin load order

A root is walked for directories that hold a `SKILL.md`; a directory without one is treated as
a category folder and searched up to `MAX_DEPTH = 3` levels, because Hermes groups skills as
`skills/<category>/<skill>/SKILL.md`. Hidden directories are skipped and symlinks to directories
are followed, so a library kept elsewhere can be linked in. A missing root is normal; one that
exists and cannot be read is reported in `Report::problems`. The winner of a clash carries the
path and source of every skill it beat (`Found::shadows`), which is how the report "says which
path won". **A broken skill never shadows**: a profile copy with an open quote leaves the shared
copy in use and is reported beside it, because losing a working procedure to a typo is the worse
failure.

**The index** is `- name: description`, plus ` (needs tools: shell, fetch)` when `requires` is
set, under a one-paragraph preamble that says how to load one. **`requires` is enforced**
(`#3012`): a skill naming a tool this build does not have — one never registered, or one the
config disabled through `[tools] disabled` — is dropped from the index and reported as a broken
skill with the sentence naming the missing tool, because a procedure that tells the model to call
`browser_navigate` on an install with `[tools] browser = "deny"` cannot run. The check is
`Report::drop_unsatisfied`, against the registry's own `ToolRegistry::names()`, and it is the
same shape a skill with bad frontmatter gets, so `skill_view` and `skills list` report it the way
they already report one. A caller with no registry to ask passes `None` and enforces nothing.
The budget
(`[skills] index_budget_chars`, 0 = no cap) covers the **whole injected text, preamble
included**. Entries are ordered by how deliberately they were put there — workspace, profile,
plugin, shared — then by name, and what does not fit is dropped *from the end of that order*:
the dropped set is always a suffix of a list the user can reproduce, and the note names every
entry in it. There is no usage tracking, so "least recently used" is not an available rule; this
one is the closest that is honest. A dropped skill still loads by name through `skill_view`.
Nothing truncates a description or a body to make room.

**The omission rides in the prompt** (`#350`). The note that names the dropped skills went to
stderr, which only a terminal user reads; on the dashboard the truncation was invisible to the
operator *and* to the model, and 21 skills was a cliff rather than a degradation. So `index` appends
one line — the count, and the two verbs that recover a skill — and it deliberately sits **outside**
the budget: it is the escape hatch from the budget, and truncating it would restore the trap it
removes. `skill_search` (`tools_skills.rs`) is the verb that line names: keyword search over name,
description and tags across every skill that loaded, ranked in tiers (whole query in the name, all
words in the name, all words in the text, a tag, some words) with ties on name, reusing
`skills::entry_line` so its answer reads exactly like the index. It is `allow` and reads files only.
No router: a matcher before every turn costs a model round trip per turn and buys back fewer tokens
than it spends, while a search the model asks for costs nothing until it asks. `doctor` reports
`the index fits N of M skill(s)` as a `Warn` with `[skills] index_budget_chars` as the fix.

**`resolve_inside(dir, rel)`** is the one rule for "a path inside this skill". It refuses an
empty path, an absolute path and any `..` by text, then canonicalises the deepest ancestor that
exists and refuses a result outside the skill's canonical directory — so
`references/notes -> /etc` fails even though the text looks innocent. The target need not exist,
so the same function guards a write.

**The tools** (`tools_skills.rs`) rediscover skills on every call, so a skill written a moment
ago is loadable at once while the prompt index (built when the agent is) waits for the next
session. `skill_view` is `allow`: it reads a file inside a directory the prompt pointed it at.
`skill_manage` is `ask`, which is where it differs from `memory`: `MEMORY.md` is the agent's own
file, but a skill is the user's procedure and may be shared between profiles. `create` writes to
`skills::user_root` (the profile's directory when there is one, else the shared one), builds the
frontmatter itself with the description as a double-quoted scalar, parses the result before
touching the disk and must find the same name and description in it. The name is `[A-Za-z0-9_-]`,
at most 64, so it cannot name a path. `create_dir` is the atomic step: it fails if the directory
exists, and the check for an existing skill of that name (broken ones included) comes with the
path and a suggestion to `patch`. `patch` needs `old` to match exactly once, re-parses a patched
`SKILL.md` and refuses a result that is broken or renamed, and writes by temp file plus rename —
under the same `lock_for_edit` guard `patch` and `write_file` take, held from the read to the
rename, so two concurrent patches of one file cannot both read the pre-edit text and lose one
another (`#2128`).
`write_file` is limited to `SKILL.md` (through `patch` only) and paths under `references/`,
`scripts/` and `templates/`, refuses to write through a symlink, and caps content at 256 KiB.
A plugin's skills are never written. Both tools are registered in `runtime::registry_for`
beside `memory`, so `eclipse tools list` and the agent cannot disagree; `skill_manage` is only
registered when there is a user skills directory to write to.

`ToolSource::Skill(name)` is **unused**. It exists for the M3 listing so a skill-provided tool
could say where it came from, and M4 has no honest user for it: a skill is Markdown the model
reads, not code Eclipse runs, so there is nothing to register. It is left in place and
untouched rather than faked.

## Installing and updating a skill (`#1273`)

`eclipse skills install` is a copy plus a record: the directory lands in a skills root, and the entry
in `state/installed.json` is what makes it updatable. The ledger is keyed on `(kind, name)` and not on
the name alone — a skill and a plugin of one name are two installs in two directories, and recording
the second used to evict the first, leaving its files on disk with nothing that remembered where they
came from (`#1286`). Each CLI's `--all` stays in its own lane for the same reason.

**One parser for an origin.** `git:github.com/u/r@v1`, `git@github.com:u/r` and a plain path are read
by `parse_origin`, and the ledger stores `Origin::describe()`, its exact inverse, so `update`
re-parses what was written instead of splitting on the first `@` — which turned every `git@…` install
into `https://git` and left it un-updatable (`#1285`). A ref is a name git resolves, never an option
it parses: `--upload-pack=sh` is remote execution from one pasted argument, so a leading `-` is
refused, `::` is refused (git's own transports-with-a-command), and `git fetch` carries `--` before
the origin as the backstop (`#1273`). Only `https://`, `ssh://` and the `git@host:path` spelling are
transports this command installs over: `http://` and `git://` are unauthenticated, and a checkout that
arrived over one cannot be told from one an attacker wrote (`#1297`).

**Nothing is copied or joined through a symlink.** `path.is_dir()` follows a link, so a checkout that
shipped `ssh -> ~/.ssh` had the keys read into the digest and one that shipped `loop -> ..` recursed
until the disk filled; the entry's own `file_type` decides, and anything that is not a regular file or
a real directory is refused by name, because a skill the installer cannot enumerate is a skill it
cannot verify (`#1283`). A name in `skills.json` goes through `safe_join`, which canonicalises the
source and the target and refuses a result outside the source — the lexical check is the fast
refusal, and the resolved path is the one that holds (`#1284`). The walk, the copy and the digest share
one budget, because the checkout is fetched into a temporary directory that is a tmpfs on some hosts:
10 000 files, 32 directories deep, 8 MiB for one file, 64 MiB for the tree (`#1297`).

**An update either lands or leaves what was there.** The new tree is staged beside the target, the old
one moves to `.previous`, and the second rename puts the old copy back if it fails — an update that
died between the two used to leave the installed skill nowhere while the ledger still said it was
installed. The ledger's read-modify-write is one section under a `flock` on `installed.json.lock`
beside it, because two installs that both read the old ledger and both wrote it back dropped an entry
(`#1297`). A failed update is a failure row — `failed`, and the sentence it failed with — never
`{"changed": false}`, which says the skill was compared and found the same (`#1297`).

## Provider: requests, retry/backoff, SSE streaming

`OpenAiProvider` posts to the chat-completions endpoint with `reqwest` (rustls). The
request carries `model`, `messages`, `temperature` (only if set), `stream: true` when
streaming, and `tools` plus `tool_choice` when at least one tool is advertised. A bearer
header is sent only if an API key is set. `provider.timeout_secs` is a **silence budget**: a
connect timeout, plus a per-read idle timeout, never a whole-request deadline — a reply that keeps
arriving is never cut (see "A timeout is a silence budget, not a deadline").

**Request options.** `[provider]` exposes `top_p`, `seed`, `stop`, `reasoning_effort`,
`parallel_tool_calls` and `tool_choice` as typed fields, and `extra_body` (JSON) as the
escape hatch. Each typed field is `Option` and an unset one is **not sent at all**, so a
backend that rejects unknown fields is never handed one. They are laid down in this order,
later winning:

1. the basics — `model`, `messages`, `tools`;
2. `temperature` and the reply cap (under the profile's `max_tokens_field`);
3. the typed options;
4. the wire profile's `body` (a dialect's explicit fields outrank our defaults);
5. `extra_body` (the standing escape hatch — `chat_template_kwargs` and friends);
6. a per-turn `RequestPatch` from a hook, because a decision made for this turn is more
   specific than a standing one.

`tool_choice` is split across the two layers on purpose: the profile's boolean answers *does
this backend understand the field* (a dialect question, and `custom` says no), while
`provider.tool_choice` answers *what value do we want*. Unset leaves the profile's own
default (`auto`); an explicit value — including a bare tool name — is the operator's
decision and is sent even on a profile that would not default to it. `top_p` outside
`0..=1` is refused at construction as a config error, which beats the same 400 from every
backend in turn, each explaining it differently.

**Failures.** `Error::Provider` carries a `ProviderFailure`, not a formatted string, so two
callers can ask questions: the retry loop wants `is_retryable()`, and the operator wants
`status()`, `body()` and `request_id()`.

| Variant | When | Retryable |
|---|---|---|
| `Transport { url, message }` | no answer at all: refused, reset, TLS, timeout | yes |
| `Unauthorized(HttpFailure)` | 401 / 403 | no |
| `InvalidRequest(HttpFailure)` | 400 / 404 / 405 / 422 | no |
| `Http(HttpFailure)` | any other non-2xx | 408, 429, 5xx only |
| `Truncated { message, streamed_chars }` | the reply broke off before the model finished | once, and only if nothing was shown and `retry_after_send` |
| `Response { message, body }` | a 2xx we cannot read | no |

`HttpFailure` keeps `status`, the server's `body` (clipped to 600 characters),
`request_id` (`x-request-id`, `request-id`, `x-amzn-requestid` or `cf-ray`),
`retry_after_secs`, and an optional `hint`. The hint is what turns *"HTTP 400: unknown
field"* into something a person can act on: a 404 says to check `provider.base_url` and
`provider.model`, and a 400/422 whose body names a field we actually sent says which
config line to remove (`provider.top_p`) and names the model. The field is matched as a
**word**, so a body mentioning `stop_reason` does not get blamed on `provider.stop`. A
hint only ever adds advice; the status and the server's own words are always reported.

**Retry policy** lives in one place (`ProviderFailure::is_retryable`), not in an inline
status check:

- Retried: HTTP **408/429/5xx**, and every `Transport` failure *that never went out* — a
  connect-stage failure (refused, DNS, TLS) reached nothing, so repeating it is free.
- A `Transport` failure **after** the request was written (`Transport { sent: true }` — a reset
  mid-generation, or silence for `timeout_secs`) is retried only when
  `provider.retry_after_send = true`. `/chat/completions` is billed and not idempotent, so the
  default is to report it rather than pay for the same generation up to `max_retries + 1` times.
  `is_retryable()` still says yes for both stages, because that answers the *routing* question
  ("is another route worth trying?"); the repeat decision lives in `wait_before_retry`.
- Not retried: a wrong key, a rejected option, a reply we could not parse. They fail the
  same way every time, and retrying them only wastes the operator's morning.
- Wait before retry *n*: `retry_base_delay_ms × 2^(n-1)` (2 s, 4 s, 8 s by default), up
  to `max_retries` retries. A `Retry-After` header in **seconds** replaces the computed
  wait; the HTTP-date form is ignored. A `Retry-After` above 30 s ends retrying
  immediately rather than stalling the agent.
- A final failure says how many attempts were spent (`4 attempts, with backoff`), so "it
  failed" never hides "it retried four times".
- A stream that breaks **after** it started is retried exactly **once**, and only when nothing
  has been handed to the reader and `provider.retry_after_send = true` (`#2187`):
  `stream_with` counts the deltas it forwarded, and a retry with text already on screen would print
  the beginning of the answer twice. One retry rather than `max_retries`, because each attempt is a
  whole model call — and the request had already gone out, so repeating it is the same billed
  decision as a dropped request, which is why the key is the one that answers both. A connection
  that drops after the headers is the same failure — a reply that did not finish
  (`Truncated`), whether it broke before or after the first byte arrived.

**SSE streaming** (`stream` module):

- If the response `content-type` does not contain `text/event-stream`, the body is parsed
  as an ordinary JSON completion (so servers that ignore `stream` still work).
- `SseParser` accepts chunk boundaries anywhere (mid-line, mid-UTF-8-sequence), `\n` and
  `\r\n`, `:` comment lines and multi-line `data:`; `finish()` flushes an unterminated
  tail. A line refused over the 8 MiB ceiling (`#1423`) drops the event it belonged to
  (`#2117`): the `data:` lines already read are discarded and the rest of the event is
  dropped at its blank line, so a truncated event is never handed to the accumulator.
- `StreamAccumulator` concatenates `delta.content`, and assembles tool calls from
  fragments keyed by `index` (if `index` is absent, a new id starts a new call; empty ids
  become `call_N`). A reused `index` with a different id is a second call, relocated to a
  free slot, and the id-less fragments after it follow the wire index to that slot (`#770`,
  `#2116`) — otherwise they were appended to the first call and broke its JSON. Chunks with no `choices` (e.g. usage-only) are ignored. A chunk with
  an `error` field, or malformed JSON, is an error. A stream that ends without `[DONE]`
  or a `finish_reason` is an error (a cut stream is never treated as a complete reply).
- Each text fragment is forwarded as an `AgentEvent::Delta` as it arrives.

## Routes: the `Router` provider

`router.rs` also owns the answer to "which providers does this config have": `providers()` groups
`RouteInfo`s by `base_url`, so a `fallback` hop or a `delegate` lane on an endpoint that is already
listed is a lane, not a second provider, and `/model`'s first step and `GET /api/providers` count
endpoints instead of chain members (#718).

**Two lists of off-chain routes, and the difference is the role filter (#958).**
`Config::routes_outside_chain()` is `doctor`'s and `config check`'s: the routes `[provider] fallback`
does not name *and* no role reaches. The second half is there because that sentence is advice about
adding a hop to the chain, and a route a role already drives does not need it (`#875`).
`Config::pickable_routes_outside_chain()` is the picker's: the same list minus the role filter,
because where a verdict, a title or a vision request goes says nothing about whether a person may
pin a turn there. `Agent::from_config_with_env` builds `off_chain` from the pickable list, so
`route_infos_all` / `providers_all` — `/model`, the `/route` readout and `GET /api/providers` — offer
every declared route while `doctor` keeps its quiet. A surface that wants "every route a pin can
name" reads the pickable list; one that wants "a route nothing reaches" reads the other, and they
are no longer the same question.

**An id is an identity; a label is a spelling (#735).** `[provider]` is the route whose id is
`DEFAULT_ROUTE` (`"default"`), because that string is what a chain, a pin and `/api/models?route=`
already carry. `[provider] name` adds a second word for the same route, and it lives only in
`NamedRoute::label` / `RouteInfo::label` / `ProviderInfo::label` — the read side. Three rules keep
the two from drifting apart:

- `config::find_route(routes, wanted)` tries `name` then `label`, and it is the **only** resolver:
  `pin_route`, `chain()`'s `fallback` lookup, `[vision] route`, `[audio] transcribe|speak`,
  `[provider] aux|delegate` and `doctor`'s vision check all call it, so a word that resolves for a
  run resolves for every surface that names a route. Ids first means a label can never shadow
  another route's id, and `validate_routes` refuses that collision anyway.
- `ProviderInfo.name` stays the id (what a picker row or `/api/providers` row sends) while
  `ProviderInfo.label` is what the row says; `lanes` holds labels because it is only ever read.
  The page and the picker both draw `label` and post `name`.
- `RouteInfo::label_line()` writes `mmnuc (default)` for a readout — status rows, `/route`, the
  unknown-route message — so a person sees the word they typed and the word a command needs.

`[provider] name` is a shape change (`CONFIG_VERSION` 4), ships commented in the starter as
`# name =`, and is in `KNOWN_WHEN_EMPTY` because an empty value loads as absent.

`router.rs` holds `Router`, a `ChatProvider` over an ordered `Vec<RouterEntry>` (a name and an
`Arc<dyn ChatProvider>`). It is a provider so the loop is untouched: `RunCtx.provider` is still
one `&dyn ChatProvider`. It is its own module because it knows nothing about HTTP, and
`provider.rs` is about one server.

Request flow, per `chat`, `chat_stream` or `chat_stream_patched` (all three go through one
`dispatch`, so a patch reaches whichever route answers):

1. Start at `state.next` (route 0 on the first turn; later turns start where the last one
   answered, so a route that failed is not retried in the same run).
2. Call the route's provider. It runs its own retry loop first (`max_retries`, backoff,
   `Retry-After`, the M10 once-only cut-stream retry), so a route is "tried" once from the
   router's point of view however many requests that took.
3. On success record the route and capture its `take_usage()`; `Router::take_usage` hands that
   out, so the readout is the answering route's, not a failed one's.
4. On `Error::Provider(f)` hop only when `f.is_retryable()` (no answer, timeout, 408/429/5xx,
   a cut stream) **and** a route is left **and** no text of this turn has reached the caller.
   Otherwise stop with `ProviderFailure::Routed`, which wraps the cause with the route name, the
   hops so far and a `RouteStop`: `Failed` (not transient, or the only route), `Exhausted`
   (every route failed transiently) or `AfterText`.
5. A hop pushes `Hop { from, to, reason }`; `reason` is `ProviderFailure::short_reason()`
   (`timeout`, `unreachable`, `connection error`, `HTTP 503`, `stream cut`).

**Streaming decision.** Deltas are counted as they pass through the router. A transient
failure after any text of the turn was shown does not hop: replaying the turn on another route
would print the start of the answer twice, and the second route's wording would differ from the
first's. The run fails with `AfterText`, which says so. M10's per-route rule is unchanged: a
cut stream is retried once, inside the route, only when nothing was shown.

`ProviderFailure::Routed` delegates `kind`, `status`, `body`, `request_id`,
`retry_after_secs`, `hint` and `is_retryable` to its cause, so a caller that asks "was it a 401?"
gets the same answer with or without a router. `Router::hops()` is read after the run; the
runtime copies it into `RunResult.hops` (see below).

**Wiring in `runtime.rs`.** `Agent::from_config_with_env` builds one `OpenAiProvider` per route of
`Config::chain()` and stores them as `AgentRoute`s (`with_routes`). With `ChainSource::Default`
nothing else happens: no router is built and the one provider is called directly, which is what
"behaviour exactly as today" means in code. With `Fallback` or `Pinned`, `provider_for_run` builds
a fresh `Router` for each run (its state is the run's record of what has failed) and returns it
beside the provider, so `run_cancellable_with` can copy `Router::hops()` into `RunResult.hops`
after the loop. Per-agent settings (`context_budget_tokens`, `[context] judge`) come from the
first route, and so does the auxiliary slot unless `[provider] aux` names another (next
section); a hop to a route with a smaller context window
surfaces as that server's 400, which fails the run and names the route. `--model` and `/model`
change the first route's model only (`route_infos()` reports it). A pinned route is a chain of
one, so its failures are named too. The error path needs no event: a failed run carries the
trail inside `ProviderFailure::Routed`.

**The CLI side.** `--route` is a global clap argument; `load_config` calls
`Config::pin_route(flag, &process_env)` so an unknown name fails before anything else and the
`.env` chain is honoured for `ECLIPSE_ROUTE`. `build_status` and `build_panel` read the model
and endpoint from `Agent::route_infos()` (the selected route), not `cfg.provider`, which may be
empty. `run` prints `describe_hops(&run.hops)` to stderr when non-empty and not otherwise (not
TTY-gated: it is a fact about the answer, and stderr keeps stdout pipeable); the REPL does the
same and stores the hops in `Status::last_hops`; the full-screen interface receives
`UiEvent::Routed` before `Done`. `eclipse models` asks `Agent::list_models`, which goes to the
selected route's `base_url`. `config show` prints `# routes:` comment lines from `chain()`
above the redacted TOML. `#2667`: the dashboard does not show only the first route's model — it
reads `GET /api/routes`, which answers every declared route with its own model, role assignments
and breaker state, and `GET /api/models` answers the *target* of the next turn for the session it
was asked about (`Agent::session_target`: the session's pin, else the lane's pick, else the chain
head), so a pinned session shows the model it will actually be served by.

## Auxiliary tasks and the role table

An auxiliary task is work the agent does on its own behalf, never for the user. Today there is
one: the judgement pass over a dropped range. It is **one request, no tools, no session, no
approval**, and it never reaches the transcript: `Agent::judge` calls `aux.chat(&request, &[])` and
the accepted bullets become the handoff's `## Decisions & Rationale` section — the only part of a
compiled handoff a model wrote. (The document itself is stored as the session's `memory` row,
which is the existing memory feature and belongs to the user's session, not to
the aux call: the aux call has no session id of its own, and a failed call leaves no trace there.)
If a task needs tools, a transcript or approvals it is a subagent
([`delegate`](#subagents-the-delegate-tool)), not an aux task.

**The slot.** `Agent.aux` is an `Arc<dyn ChatProvider>`, defaulting to the selected route's
provider (`Agent::new`, `with_routes`). `with_aux_provider` replaces it; `with_aux_route`
does the same from an `AgentRoute` and also records the route's name for the role table.
`[provider] aux = "cheap"` is a route lookup: `Config::validate_routes` checks at load that the
name is a declared route (an unknown one lists the routes that exist; an empty one and an `aux`
inside a `[[provider.route]]` are refused, like `fallback` and `route`), `Config::chain()`
resolves it into `Chain.aux` and checks it has a `base_url` and `model`, and
`Agent::from_config_with_env` builds an `OpenAiProvider` from that route's own settings and
passes it through `with_aux_route`. It is built separately from the turn's provider even when
both are the same route, so an aux request never shares a usage slot with a turn. Unset, `Chain.aux`
is `None` and the slot is what it always was. **A pin moves the roles.** `Chain.aux` and
`Chain.delegate` are the pinned route whenever `ChainSource::Pinned`, whatever `[provider] aux`
and `delegate` say: `--route` / `ECLIPSE_ROUTE` bounds where the run's text may go, and a judgement call
or a child that ignored it would send text to a server the caller ruled out. `Chain::roles()`
passes the pin to `router::role_table`, which reports the roles as `pinned` rather than `set`, so
`config show` and `/status` print `judgement → local (pinned)` instead of the key that was
overruled. `DelegateTool` reads `Chain.delegate` for the same reason — one answer about which
route a role uses.

**No router, no chain.** The aux slot has no `Router`. A dead aux route spends its own
`max_retries` (default 3 with backoff, about fourteen seconds) once, then `judge` returns `Err`,
the handoff ships without its decision section and `ContextTrimmed.judgement` carries the reason
(`Rejected` when the answer failed validation, `Failed` when the call itself did). That is the
"fall back to the compiled document" path, and it is deliberate: the judgement is the
housekeeping half of a trim, walking a fallback chain for it would hide a dead route behind extra
latency and spend another route's tokens, and it is bounded to one attempt per dropped range. Set `max_retries = 0` on the aux route to make it fail fast. The unset
case has the same wart as before: aux stays on the first route even after a run hopped off it.
`/model` changes the turn's provider only; the aux provider was built at start.

**The role table.** `router::role_table(aux, delegate, selected)` is the one answer to "which route does
each role use", over the constant `ROLES`. `Chain::roles()` (used by `config show`) and
`Agent::roles()` (used by `build_status` and `build_panel`) both call it, so the three
readouts cannot disagree. A `RoleRoute` renders as `judgement → cheap`, or
`judgement → local (no aux route set)` when `aux` is unset (`default` when no chain is configured);
`delegate` reads the same way against `[provider] delegate` (`delegate → big`, or
`delegate → local (no delegate route set)`; the parenthesis is built from the role's own key).
`/status` and the panel print a `roles` row only when some role has a route of its own, so a
config that uses neither sees nothing new.

**Only roles that exist get a row.** `router::ROLES` carries `approver`, `title`, `judgement` and
`delegate`. `title` resolves its own key and then `aux`; `runtime` generates session titles through
`naming::upgrade_prompt` / `naming::clean_reply` and stores `TitleSource::Llm`. Adding a role means
adding it to `ROLES` together with the code that consumes it.

## Subagents (the `delegate` tool)

`tools_delegate.rs` holds the `delegate` tool. A child is an `Agent` built by `Agent::new`, the
same loop the parent runs, not a second implementation of it.

**Construction.** `registry_sharing_model` (in `runtime.rs`) builds the parent's registry in two
steps. First the *child* registry: `base_registry` with no delegate tool, plus the plugin tools
and tool hooks (`Hooks::new`), so policies, `[tools] disabled`, workspace confinement and plugin
tools are the parent's. Then a `DelegateTool` that owns that registry and a `ChildProviders`
(production: `ConfigRoutes`, over `Config::declared_routes()`), and `base_registry(..., Some(delegate))`
registers it under `[tools] delegate` (default `ask`). Because the child registry is built
*before* the tool exists, a child has no `delegate` and cannot gain one; there is no depth
counter to get wrong, and `[tools] disabled = ["delegate"]` drops it from the parent only.

**A call**, in this order, in `Tool::call_scoped`: validate arguments (`prompt` non-blank,
`system` and `route` strings, `max_iterations` an integer 1..=20; a wrong type is `InvalidArgs`
naming the key) → resolve the route (call `route` > `[provider] delegate` > the selected route;
an unknown name is a `ToolError` listing the routes that exist) → reserve a slot in the run's
`ChildLedger` → build a fresh `OpenAiProvider` for the route (a provider holds a usage slot, so a
child never shares one with its parent) → `SessionStore::begin_subagent` → run an `Agent` with
the route's context budget, no judgement pass, the child preamble plus the optional `system`.

**`call_scoped`.** `Tool::call_scoped(args, &CallScope)` is additive: its default is `call`, and
tools that need the run/session scope (such as `delegate`, `flares`, `plan`, `execute_code`,
`script`, `session_search`, `diagnostics`, `mcp`, and deferred-tool dispatch) override it.
`CallScope` carries the approver and the run's `RunScope`
(`session`, `children: ChildLedger`). `ToolRegistry::dispatch_scoped` is `dispatch_call` plus a
scope; `drive` builds one `RunScope` per run, so the cap is per run and a `Tool` stays stateless.

**The cap.** `MAX_CHILDREN_PER_RUN = 4`. `ChildLedger::reserve` is a mutex-guarded counter, taken
*before* the child starts, so calls dispatched concurrently in one turn cannot all pass it. A
refused, unknown-route, invalid or declined call consumes no slot; a child that ran and failed
does. The N+1st call returns a `ToolError` the model reads ("this run has already started 4
subagents … do the remaining work yourself"). No queue and nothing in the background.

**Approvals.** The child's own `ask` tools go through the same approver (`ChildApprover` prefixes
the one-line approval summary with `[subagent on <route>]`), so approving `delegate` does not approve the child's
`shell`. `[cli] approval = "auto"` prompts nothing. Under a deny-all approver the child reads the
refusal like any model would. A session-allow keyed by tool name applies to the child too.

**Sessions.** The child's session id is its own and is never shown to the parent: the parent's
transcript holds the `delegate` call and the result text and nothing else. The child's session is
an ordinary JSONL row whose `SessionInfo.origin` is `subagent:<parent>:<route>` (see Storage
layout). It counts toward retention and prune; `--continue` skips it; `sessions list`, the TUI
picker and the web list show it as a child.

**Usage.** A child's `AgentEvent::TurnStats` are summed in the tool and never forwarded to the
parent's event stream, so the parent's usage line and Σ total do not absorb them. The result text
ends with `child usage: N prompt / M completion tokens, K iterations` (`tokens not reported by the
server` when the server sent no usage, never `0`). `RunResult.children: Vec<ChildRun>` is filled
from the run's ledger and rendered by `describe_children` into the readout line `delegated: N
subagent(s) (routes; K failed) — child usage: …`. A parent run that *fails* loses the structured
`children`; the usage is still in the tool-result text the transcript holds.

**Failures.** A child that errors (a provider failure) comes back as `ToolError::Failed("the subagent on route `x` failed:
<reason>")` plus its usage. The parent run does not fail. The parent's own cancellation drops the
child's future; the child does not inherit the token.

**A child that runs out of budget is a partial result, not a failure (`#2431`).** Its final
tool-less request gets a summary and that summary is what the parent reads, with
`ChildRun.partial` set and `failed` left false — the tool-result text says the child `ran out of
its iteration budget` and carries the summary, so the parent judges the work instead of parsing a
count. `describe_children` words it `; K at its budget` beside `; K failed`, the flag is a column
of `child_runs` (default `0`, so every row written before this reads as a child that finished), and
`GET /api/sessions/:id/children` serves it.

**Budgets.** Default `DEFAULT_CHILD_ITERATIONS = 6`: each iteration is a request to a possibly
large model, and a delegated job is supposed to be bounded and specific. The ceiling
`MAX_CHILD_ITERATIONS = 20`: a larger job should be split by the parent. The child's answer is
truncated to the tool output cap leaving room for the usage footer.

**Inherited since M9b:** the parent's `LoopHooks`. `DelegateTool` holds a clone (`with_hooks`) and
builds each child with it, so `redact-secrets` covers a child's tool output; before M9b the
child was built with none, which would have made delegation a way round the filter.

The gate and the picture shape are inherited the same way, and they are constructor arguments now:
`DelegateTool::new` takes the run's `Gate` and `[provider] tool_images` — the two values the agent
itself reads — so a call site that forgets them does not compile. A child built by a hand-made
`Agent::new` had `Gate::Off` and the wire picture shape, so a parent that only delegated never had its
child's writes looked at, and a configured `tool_images = "native"` stopped at the parent (`#1296`).

**Not inherited:** the conversation, `AGENT.md`/`USER.md`/`MEMORY.md`, the skills index,
`[agent] system_prompt`, the router (no fallback hops), and the parent's cancel token.
The route's `/model` override is shared through one `Arc<Mutex<Option<String>>>` cell, but only
for a child on the *selected* route.

## Workers: a program that is not this one (`#1188`)

`worker.rs` is the second way to start work. A subagent is this binary on another route; a worker is
a different program, driven over a protocol. Everything protocol-shaped lives behind one trait:

```rust
pub trait Adapter: Send {
    fn opening(&mut self) -> Vec<String>;
    fn prompt(&mut self, text: &str) -> Vec<String>;
    fn read(&mut self, line: &str) -> Result<Vec<Out>, String>;
    fn answer(&mut self, id: &str, decision: &Decision) -> Option<String>;
    fn cancel(&mut self) -> Option<String>;
}
```

`read` returns [`Out::Event`](crate) for something to report and `Out::Write` for a line to send
back, which is what lets `acp` answer `session/new` with `session/prompt` without the driver
knowing that a handshake happened. Two implementations ship: `Jsonl` (one JSON object per line,
both ways — `prompt`, `call`, `result`, `text`, `permission`, `done`, `error` in; `decision` and
`stop` out) and `Acp` (JSON-RPC 2.0 over stdio: `initialize` → `session/new` → `session/prompt`,
`session/update` notifications, `session/request_permission`, and the `stopReason` that ends the
turn).

**ACP is proven against a fake.** The shapes come from the published v1 schema
(`agentclientprotocol.com/protocol/v1/schema`) and are exercised by a fake agent in `worker.rs`'s
tests, because no ACP-speaking binary exists on the machine this was built on. No claim beyond
that is made anywhere; the first real agent is the real test. Two details the schema decides and a
guess would have got wrong: a JSON-RPC reply must echo the id with its original type, and
`session/new` wants an absolute `cwd`.

The option list is the agent's, but not its order: `allow_once` now wins over every other `allow*`,
because an agent that listed `allow_always` first turned one approval into a standing one. A request
that offers no allow option at all is refused without a card, in the protocol's own words — it used
to be shown to a person and then answered `cancelled` whatever they pressed (`#1296`).

**One place owns the process.** `Worker` holds the `Child`, `stop()` writes the protocol's goodbye,
closes stdin (EOF is what ends a `for line in stdin` worker) and then takes the whole process group
down through `tools::pgroup::kill_now`; `Drop` is the same path. A run that is abandoned — a
cancelled turn, a panic, a future dropped — therefore leaves no orphan, which is the lesson
`mcp::Pipe::drop` learned in `#418`. The worker gets the scrubbed child baseline plus the names its
`env` lists, never this process's provider keys (`#842`).

`stop()` takes the group on its fast path too. A worker that backgrounded a daemon and exited inside
the grace period was called finished before the group was killed, and the group outlives its leader —
that call is the one place its lifetime ends (`#1296`).

**The verdict is one function.** `verdict()` decides, in this order: a non-zero exit is a failure
and the sentence names the code and keeps the stderr tail; then an `error` event; then the text the
worker said was its answer; then "exited without saying it had finished". The exit status
outranking the last event is the whole point — the Hermes `pi_worker` emitted `agent_end` on a
provider failure, so its wrapper reported success for a run that never answered.

**The rows are the existing rows.** Each `Event::Call`/`Event::Result` becomes an
`AgentEvent::ToolCall`/`ToolResult`, and `DelegateTool::run_worker` writes the pair into the child's
session as `Message::assistant_tool_calls` and `Message::tool_result`. Nothing in `calls.rs` or
`present.rs` had to learn about workers: a worker's `read` is `read_file` with a path, so the
phrase table draws "Reading src/main.rs". ACP names the *kind* of work rather than the tool, so the
adapter maps `read`/`edit`/`execute`/`search`/`fetch` onto the builtin whose line already exists and
fills the path from `locations` when `rawInput` has none.

**The run's rules reach the worker.** A `[[worker]]` entry's `policy` is carried into the run and
decides before the gate: `deny` refuses in a sentence naming the entry, `allow` answers, `ask` (the
default) is the gate as before (`#1278`). A permission request becomes the ordinary card, but its id
is prefixed with the worker's name and its summary says which program is asking — the card used to be
built from the worker's own payload, so a foreign program chose the tool name a person approved, and a
replayed id could be answered out of `approvals::Recorded` without a second card (`#1279`); the
protocol's raw id is still what `adapter.answer` is given. The wait for that card is raced against the
run's cancel and against its deadline, and an answer that never comes is refused in a sentence saying
which of the two ended it (`#1296`).

**A line has a ceiling, and the queue has a bound.** Both pipes are read through `read_line_capped`,
the reader `mcp.rs` uses (`#418`), so a worker that writes without a newline fails the call with a
sentence naming the limit instead of growing a `Vec` to the whole resident heap; past the ceiling the
line is never held. The stdout channel is a `sync_channel`, so a flood stops the reader and then the
worker on its next write — back-pressure rather than growth — and an over-long stderr line is dropped
in place, because the tail there is a failure sentence and not a log (`#1280`).

**`command` is config, and nothing classifies it.** A `[[worker]]` entry's `command` is
operator-declared: the argv in `config.toml` is what you chose to run, and it does not pass
`risk::danger` the way a model's `shell` command does. The entry's `policy` decides whether the
program runs at all; what it will do with its arguments is not examined (`#1281`).

**Reach.** `delegate` takes `worker` next to `route`, and `run_child` branches to `run_worker`
before it resolves a provider, so a worker job needs no route. `flares` carries `worker` on each job
and passes it to the same `run_child`; the job's route still names its lane, because the lane is
about concurrency, not about who runs the work.

## Flares and worktree isolation (`#171`)

`flares.rs` and `worktree.rs` implement flare runs over `DelegateTool::run_child` — the same child
`Agent` engine `delegate` uses, with a per-server slot scheduler (`slots`), a SQLite run ledger
(`flare_runs`, `flare_jobs`), and optional per-flare git worktree isolation.

**Registries are allowlists, never subtractions.**
- Default (read-only) runs use `DelegateTool::flare_registry` (`self.tools.only(READ_TOOLS)`):
  `read_file`, `search_files`, `fetch`, `session_search`, `skill_view`, `skill_search`.
- Write-capable runs (`write: true`) build one registry per flare via
  `DelegateTool::flare_write_registry(&wt.workspace, rewrite_guard_bytes)`. It starts from
  `self.tools.only(READ_TOOLS)`, re-roots `read_file` and `search_files` to that flare's canonical
  worktree path, and registers worktree-confined `write_file` and `patch` with `scripts = None` (so
  a flare can never write into `<config>/scripts/` or the base repository). `shell`, `execute_code`,
  `script`, `memory`, `cronjob_manage`, `skill_manage`, skill-provided tools, plugin tools, MCP
  tools, `tool_call`, `delegate` and `flares` are never present in the registry at all.
- Operator `Policy::Deny` and `[tools] disabled` on `write_file`/`patch`/`read_file`/`search_files`
  are still honoured; `Policy::Ask` on those worktree-confined file tools is promoted to
  `Policy::Allow` inside the isolated worktree because the `flares` call itself was already gated
  once at the lead's approval prompt.

A `write: false` flare cannot name a `worker` at all. A program outside Eclipse's tool layer never
consults the registry it is handed, so `run_worker` ran it in `job.workspace` — or, with neither, in
the gateway's own working directory, which is not a workspace. `parse_jobs` refuses the entry by name
and says to ask for `write: true` or to drop `worker`; a write-capable flare still runs its worker in
the worktree it was given (`#1282`).

**Approvals never reach a child flare.** `FlareTool::execute` does not accept the lead's
`scope.approver` at all; every child runs with `NoChildApprovals`, which declines any tool that
still asks (such as `fetch` under its default `Policy::Ask`) without ever invoking the lead's
approver. Four write-capable flares therefore never queue four prompts behind `runtime.rs`'s
one-at-a-time approval gate.

**The worktree helper (`worktree.rs`).** `WorktreeRun::create(repo, run_id, count)` takes an
explicit repository path (never process CWD) and strips `GIT_DIR`, `GIT_WORK_TREE`,
`GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and `GIT_COMMON_DIR`
from every `git` subprocess so outer hooks cannot redirect operations to another repository.
1. Pre-flight validates that `repo` is a directory inside a git working tree (`rev-parse
   --show-toplevel`) — a regular file is `NotAGitRepo` with "path is not a directory", not a
   `GitUnavailable` from a `current_dir` that could not be entered (`#2020`) — has at least one
   commit (`rev-parse --verify HEAD`), and is on a named branch rather than a
   detached `HEAD` (`symbolic-ref --short HEAD`). If the workspace is a subdirectory of the repo
   root, `rel_workspace` is preserved inside each worktree.
2. Creates a unique staging directory under `std::env::temp_dir()` (`eclipse-flare-<safe_run>-<hex>`)
   and adds `count` worktrees (`git worktree add -b eclipse/flare/<safe_run>/<n> <path> <base_commit>`).
   `WorktreeRun` is constructed before the loop so a failure partway through rolls back earlier
   worktrees and branches via `Drop`.
3. `FlareTool::call_scoped` runs `WorktreeRun::create` *before* `begin_flare_run`: a refusal spends
   zero model calls and leaves no ledger row.

Every `git` subprocess runs in its own process group under a 120 s deadline (`GIT_TIMEOUT`). At the
deadline the group and every descendant reachable by its parent link are killed, and the group is
ended on the paths that give up on a pipe too — a merge hook's grandchild cannot outlive the call
that started it (`#2021`).

**The single merge-back path.** After `execute` returns, `FlareTool::call_scoped` commits only
flares that finished in `State::Done` (failed or dropped flares are discarded):
1. `WorktreeRun::commit_flare(n)` checks `git status --porcelain=v1 -z --untracked-files=all`; clean
   worktrees produce `commit: None`. Dirty worktrees run `git add -A`, collect exact repo-relative
   paths via `git diff --cached --name-only -z`, and commit with `--no-verify`,
   `-c commit.gpgsign=false`, and fallback `user.name`/`user.email` only when unset in git config.
2. `WorktreeRun::merge_back(&committed)` sorts entries by flare index `n` and checks every touched
   path against a `BTreeMap<&str, usize>` of earlier owners. Any duplicate path immediately returns
   `Err(WorktreeError::Collisions(Vec<FileCollision>))` **before** mutating the base branch —
   catching both conflicting overwrites and same-file edits on different lines so silent
   last-writer-wins or silent auto-merge never happens.
3. For non-empty disjoint branches, `merge_back` checks that `HEAD` is still on `base_branch` and
   runs **one** `git merge --no-ff --no-edit` command across all active branches (`--no-ff` is
   passed even for 2+ branches so git's octopus strategy creates one merge commit on first-parent
   history instead of fast-forwarding to the first flare branch first).

**Failure modes and cleanup.**
- `WorktreeError::NoWorkspace` / `NotAGitRepo` / `NoCommits` / `DetachedHead` / `GitUnavailable` /
  `CreateFailed`: returned directly as `ToolError::Failed` before the run starts.
- `WorktreeError::Collisions(list)`: `FlareTool` marks each colliding later flare (`second_flare`)
  `State::Failed` with a sentence naming the path and both flares, updates its `flare_jobs` row,
  closes the run as `failed`, leaves the base branch untouched, and reports the refusal in the
  readout.
- `WorktreeError::MergeConflict` / `MergeFailed`: if `git merge` fails (for example, a concurrent
  commit or untracked file on the base branch), `merge_back` collects unmerged paths
  (`git diff --name-only --diff-filter=U -z`), runs `git merge --abort` whenever `MERGE_HEAD`
  exists so the repository is never left mid-merge, marks active flares failed in the ledger, and
  returns the named error.
- **Cleanup**: `WorktreeRun::cleanup()` (idempotent and also called from `Drop`) runs
  `git worktree remove --force`, `git branch -D`, `git worktree prune`, and removes the temporary
  staging directory, so completed, failed, panicked or cancelled (`tokio::select!`-dropped) runs
  leave no worktrees or `eclipse/flare/*` branches behind.

## A tool result is Text, and now also pictures

`Tool::call` answers with a `String`, and that is still true of every built-in: `ToolOutput` wraps
it, and `From<String>` is what keeps eighteen implementations and every plugin unchanged (`#1190`).
A tool that produces a picture overrides `call_output` instead — `view_image` is the first — and the
dispatcher carries the parts onto `ToolOutcome`, into `Message::tool_result_with`, and finally into
`wire_content`, which already knew how to write an array of parts and writes a plain string when
there are none. So a text-only result is byte-for-byte what it was, which matters because every
request rebuilds the session history.

Three rules hold this together. A picture a tool produces goes through `ImagePart::from_bytes`,
which validates with the same function the attach path uses — a tool must not hand the model
something `eclipse run --image` would have refused. `view_image` reads through `confine_read` over
the run's read roots — the workspace, the attachments store, the memory directory and a lane's inbox
(`#1348`, `#1584`) — and
follows `read_file`'s policy; it judges a file by its bytes, never its extension, and refuses one
over the wire limit rather than re-encoding it. And the text half still goes through the hooks and
the output cap, so a redactor sees what the model sees of the words.

`view_image` enforces the number its own description advertises: `message::MAX_PICTURE_BYTES`, 2 MiB,
is what the sentence promises and what the tool refuses past, before the file is read. The refusal
names the file's size and the limit, because a model can act on a number — a 20 MiB screenshot used
to be read whole, base64-encoded and carried in every later request while the description said two
(`#1288`).

## One description per tool

`ToolRegistry::descriptors()` returns a `ToolDescriptor` per registered tool — name,
description, JSON Schema for its arguments, policy, source (`builtin`, `plugin:<name>`,
`skill:<name>`) and whether the model is offered it. Everything else derives from that: the
`tools` array in the request (`specs()`), `eclipse tools list`, `eclipse tools list --json`,
and the JSON Schema document `eclipse tools schema` prints. The CLI builds its registry through
`runtime::registry_for`, the same function the agent uses, so a listing cannot describe a
registry the agent does not have.

`#2997`: the dashboard's tools pane is the fourth reader of that same walk. `tools_view::view` is
the one place a descriptor becomes a **row** — the descriptor's own fields, plus what its schema
costs (`schema_bytes`, the `json!` envelope as it goes on the wire; `schema_chars`, the figure
`doctor` prints) and why it is hidden (`offered`, `deferred`, `disabled`, `denied`, with the reason
naming `` `[tools] disabled` `` or the `[tools] deferred` entry that matched). `eclipse tools list
--json` prints `view.rows` and `GET /api/tools` answers the same array, so the pane and the CLI
cannot disagree about a tool; the pane's one write, `POST /api/tools/defer`, edits
`[tools] deferred` through `apply_setting` — the same read-edit-prove-save `POST /api/settings`
runs — so the two cannot disagree about the file. `tools_view::source_split` is the per-source
byte split `doctor` prints, and `check_tool_schemas` now calls it, so there is one arithmetic and
not two.

`Tool::description(&self) -> &str` cannot be computed per call, so the `script` tool builds its
description **once, when the registry is created**: it names the scripts directory and the
script names it could see then (at most 20, then "and N more"), or says there are none yet. If
the directory changes during the run — the agent writes a script, a person adds one — the
description is stale by design and `{"list": true}` is the authoritative answer; the description
says to call it. That is also why `eclipse tools list` shows the description of the directory as
it is when the command runs, and why a second run of the agent is told about the first run's
scripts without being asked.

That document is `$id: urn:eclipse:tools`, draft 2020-12, with `$defs` holding every
registered tool's parameters schema and `oneOf` holding one branch per *advertised* tool:

```json
{"type": "object",
 "properties": {"name": {"const": "read_file"},
                "arguments": {"$ref": "#/$defs/read_file"}},
 "required": ["name", "arguments"]}
```

A call is therefore validated as a pair: the name must be one that is offered, and the
arguments must match that tool's schema. A tool that is not offered (policy `deny`, or named
in `[tools] disabled`) is absent from `oneOf` and still present in `$defs` — the document
refuses the call without forgetting how to describe it.

The keyword vocabulary is closed and asserted by `check_schema` in `tools.rs`. It is not a
general validator and does not try to be one; it exists to fail on a typo'd keyword
(`requried`), which every model server silently ignores, leaving the arguments unconstrained.

## Verification: `eclipse verify` (`#1229`)

`doctor` is a reachability surface: it reaches for each configured thing and says whether it
answered. It cannot say whether the artifact a run just produced works, and the measurement behind
`#1229` is why that gap matters — the same build, model and prompt produced one run that wrote a
48-assertion harness and one that shipped on `node --check` while reporting "verified", one draw
apart. A gate that depends on a model's care is not a gate, so the check lives in a command instead.

The engine is `crates/eclipse-core/src/verify.rs`; `crates/eclipse-cli/src/verify_cli.rs` is the
door. Three decisions in the engine are load-bearing:

- **`Verdict` is declared `Pass < Unverified < Fail`**, so ordering *is* the rule and the report's
  verdict is `max()` over its phases. A red test cannot be averaged away by a green build, and an
  `Unverified` test cannot be turned into a pass by one either. Two values would have been simpler
  and would have made "a single-file game with no harness" a pass, which is the sentence the issue
  was filed about.
- **`Phase::is_evidence` excludes `start`.** `bootstrap` is setup (it runs, and a failure fails the
  run, but installing dependencies is not proof), `build` and `test` always count because a recipe
  declaring neither has checked nothing. An *undeclared* `start` must not count: a library has no
  server, and counting it made every tree unverified forever — caught by the engine's own tests
  before this shipped. A *declared* `start` is implemented (`serve`): it is launched in its own
  process group, polled on the recipe's `port` — plus one HTTP request when it names
  `readiness_path`, any status counting — until it answers or `ready_timeout` runs out, kept alive
  for the phases after it, and torn down with its group when the run ends. It is `Pass` when it
  answered, `Fail` with the log's tail when it exited or never answered, and `Unverified` when the
  recipe declares no `port`, because a server that was only launched is not a server that
  answers.
- **Detection proposes and never writes.** `detect` has three arms — a `Cargo.toml`, a
  `package.json` with a `test` script, a single-file `index.html` — and a tree matching none of them
  is `None`, which the CLI turns into a refusal with exit `4`. A harness that invents a recipe and
  then reports green against its own invention has verified nothing. The static-HTML arm is the one
  this was written for, and it deliberately proposes a syntax `build` with **no** test command: a
  generic detector cannot invent the assertions a game needs, so the honest report is `unverified`
  until the project commits a smoke harness of its own.

Three things in `execute` are traps rather than choices. Both pipes are drained by their own
threads while the child is polled — reading a child's pipe only after it exits deadlocks on any
answer larger than a pipe buffer, and the symptom is a phase that "timed out" while the command
returned in milliseconds. The phase runs in its own process group, and a timeout tears the group
down with the same `end_group` helper the `start` phase uses: killing the shell alone leaves the
`cargo` or `npm` it spawned running, holding the inherited pipe, and the gate hangs instead of
failing. And the output is bounded *while it runs* — each drain keeps a ring of 4 KiB, the start log
is read from a seek to its end and then removed (`#2129`), and the report is the last 4 KiB: the
failing line is the last thing written, and a phase that printed a gigabyte must not cost a gigabyte
of memory to say so.

Exit codes live in the CLI, not the engine, because they are a contract with a shell: `0` pass,
`1` fail, `2` unverified, `4` no recipe. `--save` and `--detect-only` answer `2` as well: they write
or print a recipe and run nothing, so they are not a pass. `--json` is the same contract in another
dialect — every path, including a tree with no recipe and a recipe that will not parse, prints one
JSON object with a `verdict` and an `error`.

**A recipe's commands inherit nothing.** `#842` scrubs a child's environment down to `childenv::KEPT`
and the recipe path is no exception: `CARGO_HOME`, `RUSTUP_HOME`, `VIRTUAL_ENV`, `CONDA_PREFIX` and
any proxy are absent from a build script unless the recipe names them. `Recipe::env` (`#1515`) is
that list — names, passed through from the process running the verify, never values, so the recipe
stays safe to commit.

### The gate (`#1229` part B)

A command nobody has to run changes nothing, so the runtime runs it — but only what it may. In
`run_cancellable_with`, a turn that ends in an answer is checked before it is handed back: if this
run wrote a file into the workspace with `write_file` or `patch`, and the workspace declares a
recipe, the recipe is considered.

Two rules decide whether it is *run*, and both are in `verify_gate::gate`:

- **a recipe this run wrote is never executed.** The run that writes the exam does not sit it, and
  it does not sit it later in the same run either: the report says the recipe is new and the next
  run in that directory is held to it. The check runs *before* the command is spawned — as a
  verdict it was a report about a hole rather than a gate on one.
- **nothing runs without the permission a typed command needs.** `Consent` is what the registry's
  `shell` policy says: `allow` runs the recipe unattended, `ask` puts its commands on the run's own
  approval card (one card, naming every phase), and `deny` — or no shell tool at all — leaves the
  recipe for a person and reports `unverified`. A new execution path is wired into the rule that
  already exists, not beside it.

The split is deliberate. `crates/eclipse-core/src/verify_gate.rs` holds the policy — a `Gate` mode
plus a `Report` becomes a `Decision` — so the whole table is tested without a model or a
filesystem. The runtime's part is four things: record the paths the tools reported writing, read the
policy, ask, and act.

- `Pass`, or no recipe, or a run that wrote nothing outside the workspace → `Silent`.
- `Unverified` → **stated, never blocking**, in every mode. It is the report that nothing was proven;
  there is nothing for the model to fix, and blocking on it would hold a run hostage to a recipe that
  declares no test command.
- `Fail` in `warn` (the default) → stated, and the run ends. A project's recipe can be stale, and a
  stale command must not stop work on a tree somebody else configured months ago.
- `Fail` in `block` → the failing phase, its exit code and its last 20 lines go back to the model as
  a user message, and the run continues. Twice at most (`MAX_ATTEMPTS`): the first retry is the model
  getting a real diagnosis, the second is a chance after a partial fix. Past that, the loop is a model
  failing to converge and the honest output is the failure, stated.

A `block` gate that spends its last turn on that retry has nothing left to hand back to, and the loop
used to end as `MaxIterations`: a run whose tests failed was told it had run out of turns. The
sentence `decide` built for the failing phase travels back with the retry now, and the runtime holds
it the way it holds a schema miss, so a loop that ends with one pending reports the phase, its exit
code and its tail; a run that never reached the gate still reports the budget, unchanged (`#1277`).

`Off` is honoured inside `decide` as well as in `gate` — a mode a function accepts but ignores is a
trap for the next caller, and the tests check the table, not the wiring.

Which files count is a stated limit, not a guess: only `write_file` and `patch`, because they name
the file they write — and the path is read from the tool's own answer, after it succeeded, so a call
a policy refused and a write that failed do not count, and a `..` is already resolved when it gets
here. A `shell` heredoc can write anything and cannot be seen from the runtime, so a run that only
used shell is not gated; that is why the freshness check keeps a second signal, the recipe file's
mtime. The gate then judges the deepest directory the writes share, clamped to the workspace:
`workspace/game/` is a project and `workspace/` is only the directory it sits in.

Nothing about the gate depends on the model's good behaviour: the mode is config, the trigger is a
tool call that already happened, and the report comes from a process the runtime started.

### Auto-detection, and why a guess may not block (`#1229`, follow-up)

The first cut of `verify` refused a tree with no declared recipe, which made it useless on a fresh
install — the place it is needed most. It now proposes one from the shape of the tree and runs it,
under three rules.

**The split is command versus loop, and the loop only accepts promises.** `eclipse verify` uses
detection because a person typed it and can read the answer; `verify_gate::inspect` loads a declared
recipe and returns `None` otherwise. That is not caution, it is a bug that ate a box: `cargo test`
runs test binaries with the crate directory as their cwd, the crate holds a `Cargo.toml`, a detected
recipe therefore proposes `cargo test --workspace`, and a gate that runs it re-enters the suite that
is already running — 569 nested cargo processes at load 478 before it was killed. A guess run from
inside the loop can be both expensive and side-effecting; a declaration is something somebody chose
and can own.

### Where a recipe lives, and why the key is a hash

Two homes, one precedence rule. `verify::resolve_in` looks at the project's `.eclipse/environment.json`
first and the store second, because a committed file is a project's own definition — the thing that
works on a clone, in CI, on another machine — and nothing may shadow it. `save_in` follows the same
rule in reverse: a project that committed a recipe has that file overwritten rather than silently
forked into the store.

The store is `$ECLIPSE_HOME/recipes/<key>.json`, and `<key>` is **FNV-1a over the canonical path**.
FNV-1a rather than `DefaultHasher` because a file name has to outlive a Rust upgrade — `DefaultHasher`
is explicitly not stable across releases. Canonicalising is what makes `/x/y`, `/x/y/` and a symlink
one project.

The key is a *path*, which has one honest consequence: delete a workspace and re-use it, and the
project inherits the recipe the previous one wrote. The mitigations are visibility rather than magic
— the file records its `workspace` and a mismatch is treated as absent (which covers a collision, a
copied file, a store carried between machines), the command prints the path it read, and `--save`
replaces it. There is deliberately no fingerprint of the tree: a heuristic that decides "this doesn't
look like the same project" would silently discard a recipe that is still right.

Writes are staged beside the target and renamed, so a half-written recipe cannot exist. And `save`
panics under `#[cfg(test)]`: a unit test that reached it would drop a file in the developer's real
`$ECLIPSE_HOME`, so tests call `save_in` with a store of their own. That guard is not paranoia — the
first version of these tests did write into `~/.eclipse/recipes`.

**`Report::source` is `Declared` or `Detected`, and only a declaration may block.** A detected recipe
is a guess derived from a file name; a wrong guess that could stop a run would turn a bad table entry
into a broken afternoon. So `verify_gate::decide` gates the retry on `Source::may_block()`, and the
CLI prints which kind it ran.

**A guess reports failures and stays quiet about the rest.** The policy table is not symmetric:

| verdict | declared | detected |
| --- | --- | --- |
| `Pass` | silent | silent |
| `Unverified` | **stated** — the project promised a check and did not run one | silent — a guess that proves nothing is not news |
| `Fail` | stated, or handed back in `block` | stated, never handed back |

The asymmetry is deliberate. "You said how this is checked and it is not being checked" is the draw
that shipped on `node --check` while reporting "verified", so it stays loud. "My guess about your
tree proves nothing" is nagging, and a gate that nags gets turned off.

**Two arms propose nothing at all.** A `Makefile` can put a deploy in its default target, and
`cargo test` means one thing while `make` means whatever the author typed. A single-file HTML page
with no `<script>` has nothing to parse, and proposing a build for it reported "does not pass" about
a perfectly good document. Both shapes are recognised, both return no commands, and both report
`unverified` with the reason in `evidence`.

### The gate judges the project, not the configured workspace (`#1229`)

The first version passed `[tools] workspace_root` to `verify_gate::gate`, and that is the wrong
directory whenever a workspace holds more than one project. On a real run — a game written to
`~/.eclipse/workspace/flying-shooter/index.html` with `workspace_root = ~/.eclipse/workspace` — the
gate asked the workspace for a recipe, found none, and returned `Silent`. Two failures in one line:
the project was never judged, and a recipe saved at the workspace root would have appeared to cover
every subproject at once.

`project_root` now derives the directory from the writes themselves — the deepest common ancestor of
the files written, clamped to the workspace — and `inspect_nearest` walks from there up to the
workspace, stopping at the first *declared* recipe. Nearest wins, so `game/.eclipse/environment.json`
beats a recipe at the workspace root, and a repository-level recipe still covers a nested directory.
The report carries the directory it ran in, so "verified" can always be read as "verified against
that".

**A project with no recipe is now a sentence, not silence.** `Ok(None)` from the walk used to return
`Silent`; it now returns `Notify` naming the directory and `eclipse verify --save`. It is not a
failure and never retries — there is nothing to fix inside the run — but a gate that says nothing
about an unchecked project is a gate that cannot do its job. This is the same asymmetry as
`Pass`/`Unverified`: the loud case is the one nobody could see.

### The prompt carries it too (`#1229`)

A skill only fires if the model loads it, and on two consecutive real runs a 35B local model did not:
it wrote the file, ran it by hand, and reported done. So the rule also lives in a **universal** prompt
block (`verification`), because a block reaches every model and a skill is opt-in by name. The block
is three sentences and names the three commands; the skill keeps the detail (what a test has to be,
why a never-failing assertion is worthless).

### Provenance: the run that writes the recipe does not sit the exam (`#1229`)

`verify_gate::inspect` takes the moment the run began. If the project's recipe file was modified at
or after that moment, the report gets `written_this_run` and its verdict is raised to at least
`Unverified`. What that means depends on whether the run was already being judged by that recipe: one
the run wrote while it had no recipe is a promise for the *next* run — stated and never retried,
because there is nothing to fix and the next run is held to it normally — while a *held* recipe
edited during the run is the check being replaced by the thing being checked, so `block` spends a
retry on it instead of ending the loop there (`#1957`).

The reason is arithmetic rather than distrust of a particular model: a recipe is a promise made
before the work, and a run that can write the exam and sit it in the same breath would pass a
`test: ["true"]` and call it verification. The stamp means a model can only ever make promises for
the *next* run, and a promise it made is honoured by a run with nothing to gain from it.

`[agent] verify_gate` still decides whether any of this is said or acted on at all; `off` skips the
whole path.

### The `start` phase: a group, a log, and a poll (`#1231`)

`start` is not `test`. It leaves a process behind on purpose, so three things the rest of `run` does
not need are load-bearing here.

**The group.** The command spawns through `/bin/sh -c` with `process_group(0)`, so the shell leads its
own group, and teardown sends `SIGTERM` to `-pid`, waits up to two seconds, then `SIGKILL`s the group.
Killing the shell alone is what leaves a listening orphan: it is exactly the shape `uvicorn --reload`
or `next dev` produces, where the parent exits and the child keeps the port.

**The log.** stdout and stderr go to a file in the temp directory, not a pipe. A pipe nobody drains
fills and wedges the server — `execute` avoids that with drain threads because its command ends, but a
server outlives the phase, so a file is the only shape that works. The same file is what makes a
failure useful: a start that never answers is a `fail` whose `output_tail` is the server's own last
words.

**The poll.** Readiness is a TCP connect to `127.0.0.1:<port>` every 100ms, and, when the recipe names a
`readiness_path`, an HTTP request whose answer must begin with `HTTP/`. Any status counts, 404
included: "the server is speaking" is the claim, and "the route exists" is a test's job.
`--ready-timeout` (default 30s) bounds it, separately from `--timeout`, because five minutes is a
generous build and a very long hang.

A `start` with no `port` has nothing to poll and reports `unverified` with that reason. The phase never
pretends: a server that has only been launched has not answered anything.

### A project with no recipe: said, and under `block`, asked (`#1244`)

`gate` returns `Notify` naming the nearest directory with no recipe — the finding the gate exists for,
after a 33 KB game came back reported as done with nothing checked. Under `block` the same finding is
a `Retry`: the note tells the model to run `eclipse verify --save` there and says what the command
will and will not invent, and the loop hands it one turn. The bound is `MAX_ATTEMPTS`, the same budget
a failing phase gets, so a model that will not declare cannot loop; when it is spent the sentence goes
back to `Notify` and the run ends with it. `warn` never asks.


## An edit is formatted, when the project says how (`#1619`)

A run that writes Rust lands the model's own indentation, and the first thing with an opinion about
it used to be `cargo fmt` inside the gate — one red gate, a whole model round trip spent
re-indenting, and clippy's real findings never printed that round. `format` moves that to the edit:
both write tools run the formatter before they answer, inside the edit lock, and the answer carries
one parenthesis about what it did.

**Why inside the lock.** `write_file` and `patch` each take `lock_for_edit` across their whole
read-modify-write (`#779`, `#847`). The format step runs inside that guard, after the write and
before the sentence, so a `patch` racing a `write_file` on one path never reads a half-formatted
file — and a formatter that hangs can never hold the lock past `TIMEOUT` (10 s, with `kill_on_drop`
doing the killing). The patch's diff is rendered from the bytes the edit read and spliced, never
re-read after the formatter moved them: a model shown a diff it did not make learns the wrong lesson
about its own edit.

**Resolution is argv, and it is the project's answer first.** A candidate is an array of arguments
with a literal `$FILE` element replaced in place — never a shell string, so there is no
interpolation surface. A recipe's `"format": ["rustfmt", "--edition", "2021", "$FILE"]` is tried
first; absent, the built-in table decides by extension (`rustfmt`, `prettier` then `biome`,
`clang-format`, `ruff`, `gofmt`, `rubocop`, `php-cs-fixer`, `ktlint`). An argv with no `$FILE` is
reported and not run.

**A requirement is not "the command exists".** A built-in entry runs only when the project shows it
opted in: a `Cargo.toml` walking up from the file, `prettier` in a `package.json`'s dependencies or a
prettier config file, a `biome.json`, a `.clang-format`, a Ruff config or `[tool.ruff]`, a `go.mod`,
`rubocop` named in the `Gemfile` or a `.rubocop.yml`, `friendsofphp/php-cs-fixer` named in
`composer.json` or a `.php-cs-fixer.php`, a `build.gradle`/`build.gradle.kts` naming ktlint. That is
the same standard applied to a manifest as to a binary: a `Gemfile` or a `composer.json` sits in
nearly every Ruby and PHP project, so those two are read for the formatter's own name and the Gradle
script for ktlint's plugin id, while a config file the formatter owns says so by existing.
The walk is bounded at the workspace root, so a `Cargo.toml` in `/tmp` cannot claim a `TempDir`. A
project that never opted in must not have to opt out: an unmet requirement is silence in resolution
and `(no formatter for .md)` in the sentence, never a failure. Nothing is ever installed to satisfy
one. `format: []` in the recipe is the per-project opt-out and beats the table; `[tools] format =
"off"` is the blunt switch and beats everything.

**A recipe command is project data that runs a program**, so it inherits `#1272` rather than growing
a second copy of it. `verify_gate::written_by_this_run` is called with the write tools' own `Ledger`
— the paths this process wrote and its first write — so a run that just wrote
`.eclipse/environment.json` is told its `format` command was not run. And it needs the consent a
typed command needs (`verify_gate::consent` on `[tools] shell`): `deny` stops the whole step, and
`ask` — the shipped default — still runs the built-in table, because the model has already asked for
the write and the table is this tool completing it, while the project's own command waits for a card
an edit cannot raise. Both are said in the sentence rather than failing silently.

**Never a failure, always a sentence.** Every outcome is `Ok`: `(rustfmt: 24 lines changed)`,
`(no formatter for .md)`, `(rustfmt exited 2; file left as written)`, `(formatting skipped: …)`. A
formatter that exits non-zero has the pre-format bytes written back, because "exits non-zero" and
"touched nothing" are different claims and only one of them is worth making — and so is a formatter
that exits **0** having deleted the file or emptied it: the bytes come back and the outcome is the
same failure sentence, because a zero exit is the formatter's claim, not the file's state.
`lines_changed` is measured line by line between what the tool wrote and what is on disk —
count-for-count when the line counts match (a re-indent is the case that matters), else after
trimming a common prefix and suffix — with no diff crate. The count is not decoration: reformatting
moves the anchors the model's next `patch` depends on.

**The child gets a recipe command's environment.** `childenv::scrub` plus the recipe's declared
`env` names, the same two calls `verify::execute` makes, so a formatter needs `PATH` and a toolchain
in `CARGO_HOME` needs the project to have said so. `doctor` probes the nine binaries once and prints
`formatters: rustfmt 1.8.0, prettier absent`, so a project that gets no formatting says why.


## What your edit broke: `diagnostics` (`#1620`)

**Two rungs, one module.** The model may ask — the `diagnostics` tool — and a run that wrote files
and did not ask is told at the end of its turn. Both go through `diagnostics::check`, which is
`plan` (resolve the project, find the nearest recipe, refuse in four named cases) then
`run_planned` (run the `build` phase, parse, filter, render). A tool that made its own build and a
rung that made its own report would be two answers about one tree.

**The command is the project's, never ours.** `cargo check` invented for a tree that never declared
it compiles something nobody builds, and its findings are about code no one asked about — the same
rule `#1229` holds for the gate. A project with no recipe gets the sentence naming
`.eclipse/environment.json`, and a recipe with no `build` gets the sentence naming the key. There is
no `check` phase: `Phase` is `Bootstrap | Build | Test | Start`, so the tool runs `build` and says
so. `Options { only: Some(vec![Phase::Build]) }` reports the siblings as unverified rather than
pretending they passed.

**One ledger, held by the run.** `wrote` was a local `Vec` in the run loop, which is fine until a
*tool* has to read it. It is now `RunScope::writes` (`tools::RunWrites`: paths in insertion order,
one entry each), which is the list the verify gate judges and the list the tool filters against —
built from the scope at the gate's call site, so `verify_gate::inspect` keeps its `&[PathBuf]`
signature and neither reader can drift from the other. It is the `#549` lesson applied twice:
per-run, not per-agent. The ledger also records whether `diagnostics` has already answered for it,
which is how the run-end rung avoids running one build twice in a turn; a write clears the mark.

**A finding has a location or it is dropped.** Two emit shapes, because a project's declared command
is not ours to change: `path:line:col: error: msg` (gcc, `cargo --message-format=short`, and tsc's
`path(line,col): error TS2322: msg`) and rustc's long form, where the location is the ` --> ` line
after an `error[E0308]:` header. rustc's secondary arrows belong to the same finding, not to a
second one, and `error: could not compile` has no location and is therefore not a finding — it is
the *failure* line, and a build that failed for a reason no finding explains says so with its exit
code and the first line it printed. Otherwise a missing toolchain would read as a clean run.

**`cargo check` writes to stderr.** Both streams are parsed (each separately, so a header on one
cannot claim an arrow on the other), and both are what `verify::execute` already merges into the
4 KB tail the report carries — which is the bound the findings come from, not a second capture.

**Only the files this run wrote.** `only_written` canonicalises both sides where the filesystem can
answer and falls back to a component-suffix match where it cannot, because a compiler prints
`./src/lib.rs` relative to the directory it ran in while the ledger holds the absolute path a tool
resolved. Four hundred pre-existing warnings and one new error hand the model the one.

**The output is untrusted text, so the sanitizer shipped with the tool.** `sanitize` collapses
`\r\n`, drops control characters, escapes `<`, `>` and `&`, and caps; the block is fenced in
`<diagnostics>`…`</diagnostics>`, a marker a message cannot forge *because* the escaping happens
first. `#1621` reuses this rather than growing a second one, which is why it is public and knows
nothing about findings.

**Bounds, and a sentence at the bound.** Errors before warnings, twenty findings per file, a 12 KB
block, then `…and N more`. A warning flood teaches a model to ignore the block. A clean build names
the files it checked — an empty string reads as a failure, and "no diagnostics" with no subject is a
sentence about nothing.

**The run-end rung is bounded, and never extends the turn.** `RUN_END_BUDGET` is 20 s, enforced by
`verify::Options::timeout`, which kills the child group — so a compiler that hangs costs the turn a
sentence (`diagnostics: still running (build), no verdict this turn`), not the turn. The rung runs
only when the run wrote files, `[agent] verify_gate` is not `off`, `[tools] diagnostics` is not
`deny`, the tool is in this registry, `tools.shell` is `allow` (under `ask` the gate's own card
already names the same commands, and a second card asking about a subset is the question nobody
reads), and `diagnostics` has not already answered for this ledger. Its block is stated **before**
the gate's verdict, through the same `Agent::announce` the gate's sentence uses, so a `warn` run
says what the edits broke and then what the whole recipe said.

**`#1272` holds through both rungs.** A recipe this run wrote is reported, never executed — by the
tool and by the rung — and the block says nothing was proven. The tool also decides consent from
`verify_gate::consent` on the registry's `shell` policy, exactly as the gate does, and asks with
`approved_build`, a card naming the `build` command only (`#1513`: consent is to what was shown).
Registration keeps `diagnostics` out of `flares::READ_TOOLS` on purpose — a read-only flare that
can compile arbitrary project code is not read-only — while `write: true` flares (`#3240`) receive
worktree-scoped `diagnostics` (plus LSP write hooks) alongside `write_file` and `patch` (respecting
lead `diagnostics`/`shell` deny/disable and still excluding `shell`, `execute_code`, `script`,
plugins, and MCP). The other tool-name tables (`judge::write_paths`, `compact::FILE_VERBS`,
`checkpoints::mutating_path`) need no entry because it writes nothing and returns a block rather
than a file.

## A language server's opinion, and a write that never waits for it (`#1621`)

**The client is a process, three tasks and 90 lines of framing.** `lsp/framing.rs` is
`Content-Length` by hand — a byte count, not a character count; a read is not a frame; a header block
with no length is skipped whole and never guessed at. `lsp/client.rs` is one child with a writer
draining an unbounded channel into its stdin (so no caller blocks on a pipe a wedged server stopped
reading), a reader turning stdout into frames, a stderr drain keeping a 4 KB tail for a failure
sentence, and `kill_on_drop`. `tokio` + `serde_json` were already dependencies; `tower-lsp` and
`lsp-types` were not pulled, because this client speaks four requests and one notification and the
protocol's vocabulary is exactly the part that would have to be re-learned on every version.

**The child is scrubbed, then given its own `env`** (`#2055`). A language server loads project code —
a `rust-analyzer` run expands proc-macros, a plugin or extension is somebody else's program — so it
gets `childenv::scrub`'s allowlist and the `[[lsp.server]] env` its entry declared, and nothing of
this process's own: the provider key a server could print is not in its environment to print. The
scrub runs before the declared `env` is applied, which is the only order that lets a project add a
toolchain variable without being able to put one of Eclipse's back.

**A server asking us something gets an answer.** `workspace/configuration` gets an array of `null`s
of the requested length, `client/registerCapability` gets `null`. This is not politeness:
`rust-analyzer` waits for its configuration response and publishes nothing until it arrives, so a
client that ignores server→client requests looks connected and produces no diagnostics at all.

**Full text, never incremental ranges.** `didChange` sends `contentChanges: [{text}]`. A wrong range
corrupts the server's view of the file and every diagnostic it publishes afterwards is a lie about
code nobody wrote; full text costs one copy of a file the edit already held.

**Off by default is a complete no-op.** `[lsp] enabled = false` is what ships, and
`Registry::client_for_edit` answers `Routed::Off` before it looks at a server: no child, no task, no
`[[lsp.server]]` read for use. `install_strategy = "none"` is the only strategy — nothing is ever
installed, so a missing binary is absent and `doctor` says so rather than growing a package manager.

**The registry is where the cost goes, once.** One client per `(server, root)`, where the root is the
nearest ancestor carrying `.git`/`Cargo.toml`/`pyproject.toml`/`package.json`/`go.mod` — which is
what makes sibling git worktrees two roots, each with its own crate. A server that advertises
`workspace.workspaceFolders.support` **attaches** the second root through
`workspace/didChangeWorkspaceFolders` instead of being spawned twice; the process count is the
assertion, not the intent. A `(server, root)` that fails to spawn or fails to handshake lands in the
broken set with what it cost, `broken_retry_seconds` decides when it is tried again (`0` = never),
and the failure sentence is said once (`Failure::Broken { first }`). Idle clients are reaped on a
timer at `idle_reap_seconds`, floored at 30 s, with a proper `shutdown`/`exit` — never killed
mid-turn, which is the one way this feature could add latency rather than remove it.
`Registry::lock_path` gives one guard per document, so two checks of one file never satisfy each
other's wait, and two files never wait on each other at all.

**Config is `[lsp]`, shape v23.** `enabled`, `wait_mode` (`inline`/`deferred`/`off`), `wait_timeout`
(ms, 80), `install_strategy` (`none`), `broken_retry_seconds`, `idle_reap_seconds`,
`max_baselines`, and `server` — the `[[lsp.server]]` array of `name`, `command` (argv, never a shell
string), `extensions`, `env`, `initialization` (arbitrary JSON, passed through verbatim: the options
are the server's own vocabulary). Load-time validation refuses a server with no name, no command, no
extensions, or a name used twice, because each of those is a lifecycle that cannot run.
`doctor` prints the set — found with its path, absent with the timeout it will cost, broken with the
one it did cost — and one line saying off is off.

### What a write does with that client (`#1621`, second half)

**The hook runs after the lock is dropped.** `write_file` and `patch` capture the text they are
replacing (pre-write, under `lock_for_edit`, only when `[lsp] enabled`) and the text they leave (read
back inside the same guard, because `#1619`'s formatter may have moved lines), then `drop(edit)` and
call `lsp::write::Hook::after_write`. Inside the guard it would hold the edit lock for the length of
a server round trip, which is a network-shaped wait serialising every edit in the process.

**A submission, not a call.** `after_write` routes `(server, root)` through the registry, then spawns
the check as its own task and waits for the result for at most `wait_timeout` (80 ms):

- `inline` (shipped): the verdict rides in the edit's own result when it lands inside the budget;
- `deferred`: there is no receiver at all, so the task always queues the note;
- `off`, or `enabled = false`: `after_write` returns before the config is read — no child, no task.

A `SendError` from a closed receiver is the normal deferred path, not an error: the note goes into
the run's store, which the runtime drains.

**Baseline, and the supersede rule.** `lsp::baseline::Store` holds, per path, the verdict last
recorded for it and — while a note about it is undelivered — **the baseline that note was diffed
against**. A check with no note pending diffs against the recorded verdict, which is the previous
edit's post-write text (nothing else wrote the file: the edit lock held it), so the common case costs
no extra round trip and can be inline. A digest of the baseline text is stored with the verdict and
checked before it is used (`#2219`), so a file changed or deleted outside this run establishes a
fresh baseline from the text on disk instead of being diffed against a verdict about other bytes.
A check whose predecessor's note is still queued inherits that predecessor's baseline instead, and
**replaces** the note: this is what keeps an error the first edit introduced in the report after the
second edit, reported once. A file whose first edit this is has no recorded verdict, so the pre-write
text is synced to establish one — in the deferred half, where nothing waits. A file that did not exist
has an empty baseline, correctly.

**The block is bounded as a block (`#2220`).** The compact note budgets its header, its fence tags and
its `…and N more` line against `MAX_BLOCK_CHARS` as well as its findings: charged only to the finding
lines, the wrapper put the block over the ceiling by exactly the bytes it spent, which is a block a
reader counts as too long while the code says it fits.

**Delivery.** The runtime appends any drained note to the next tool result
(`ToolRegistry::lsp_attach`) and, in the run-end branch, announces what is left as the turn's closing
note before the verification verdict (`ToolRegistry::lsp_notes`). Every path either returns the text
to a caller or queues it — a note cannot be silently dropped, which is the whole failure mode.

**Costs, stated as tests.** A verdict past the budget costs the write the budget and no more; a
deferred mode write against a server that never publishes is within noise of the same write with LSP
off; a server that cannot start costs nothing and says so once. The inline mode's own 80 ms is the
documented price of the verdict being in the edit's result — the one number the issue allows this
feature to spend, and `deferred` is the mode for a person who wants it at zero.

## Resuming: blocks are rebuilt, not re-run

`tui::app::blocks_from` turns stored records into blocks, and it is the only place that knows the
two shapes differ. The store keeps messages; a tool call and its result are **two** messages but
**one** block, so the pairing happens during the rebuild, by call id, rather than at render time
where it would have to be re-derived on every frame.

Two cases only show up on a session that ended badly, and both are the reason this function
returns a flag as well as blocks:

- A call with no result means the run was stopped between the call and its answer. The block is
  marked failed with `no result: the run was interrupted before this call returned`. Leaving it
  in `ToolState::Running` — the obvious thing — spins forever on a session that will never finish.
- A result with no call means the transcript disagrees with itself (a hand-edited database, an
  older writer). It becomes a visible warning note rather than being dropped: silently discarding
  a message is how a history becomes a lie.

The flag comes back to the interface, which says out loud that continuing will answer the
dangling call with a placeholder. The runtime has always done that (`interrupted before the tool
finished`); what was missing was telling the person, so that a resumed conversation did not begin
with the model treating an invented answer as its own.

**Why `-c` resolves once, in `real_main`.** `run` has its own `-s`, the interface reads the global
one; resolving `--continue` in one place before dispatch means every path sees the same id and
none of them needs to know what "most recent" means. The first version skipped this and `-c run`
quietly started a *new* session — the test that continues a session and checks the earlier turn
is still in the request exists because of that bug.

Nothing here is structural: `SessionStore::list` already answered every query. The one thing it
cannot answer is "most recent for *this workspace*", because the `sessions` table has no
`workspace` column; `--continue` is per profile and says so instead of guessing.

## The transcript is a view, not the history

`App.blocks` is what is *drawn*; the conversation the model sees is the session in the store. The
two are deliberately unconnected, which is why a `Block::Welcome` could be added to the opening
screen without touching the wire format — and why `/clear` clears the screen without pretending
to clear the session. Anything that belongs to the conversation goes through `Agent`; anything
that belongs to the screen goes in `blocks`. A block that started feeding the request would be
the first step towards two histories that disagree.

The welcome pane follows from that: `Welcome` carries facts (version, model, endpoint,
workspace, tools grouped by source, skills grouped by source), the renderer decides the layout from the width it is given,
and `fitting()` trims every line to that width. Values the program does not control — an
endpoint, a workspace path — are therefore never able to draw past the edge, which a test sweeps
widths 20 to 140 to prove.

Skills are a second list of the same shape, `Welcome::skills`, not entries in `groups`: a skill is
not a tool, and `tool_count` sums `groups`, so mixing them would print a tool count that includes
Markdown files. The list comes from `skills_cli::discover`, the same discovery as the prompt
index, and an empty list draws no section at all.

**The mark is computed, not embedded.** `tui/logo.rs` renders the logo into cells from the same
geometry as `assets/logo/build_logo.py` — no PNG, no image protocol, nothing that needs a terminal
to support anything beyond truecolor, which the palette already assumes. The grid is composed once
(`OnceLock`) and cloned per frame; a static picture does not need re-deriving.

It is drawn in **braille**, not in blocks. A braille character is a 2x4 grid of dots in one glyph,
and the dots are square in a normal 8x16 cell font, so the grid is uniform and a 28-cell mark is 56
dots across. The reason it is braille and not `▀` is not resolution but the background: a braille
character is a foreground glyph, so nothing has to be painted behind it. The half-block version
composited the mark over the near-black it was designed against — a colour that is *almost* every
terminal's background and never quite is — so the mark carried a faint square tile that was visible
on any background that differed. With dots, the terminal's own background is the mark's dark centre,
which is exactly what the disc in the master is.

Three rules came out of looking at it rather than reasoning about it:

- **The rim is thickened.** The master's ring is 9 units of 512, which is under two dots here, and
  at that width it comes out as beads with gaps between them. It is drawn about 3.5 dots thick and
  reads as one line.
- **The light runs round the rim by angle**, brightest at the upper left, deepest opposite it,
  which is how the master's corona is lit. One flat colour reads as a UI circle rather than a
  logo.
- **The sweep never reaches white or black.** A white flare disappears on a light terminal and a
  deep one on a dark terminal, and either way the rim comes out as an arc with a gap in it. Both
  ends stay amber, so the mark survives whatever background it is printed on. A test pins this.

The scale is set so the rim's outer edge lands on the edge of the cell grid: the corona that fills
the master's box is not drawn, so scaling to it would leave the mark in the middle of the space it
was given.

## What goes back in the request

A message carries `reasoning_content`, and the provider profile decides whether any of it returns
to the backend (`send_reasoning`). The `openai` built-in sets it, because a backend with interleaved
thinking needs its own plan back to continue a turn. That is a claim about *the turn*, not about the
session: `request_body_with` sends reasoning only from the newest user message onward, and drops it
from every message before that. Past thinking is text the model already acted on; re-sending it
charges every later request for a decision that has been made, and a session left open for an
afternoon pays for every thought it ever had. Measured on a real single-turn session, thinking was
35% of the window — the same order as the work itself.

`write_file` guards the other half of the same bill. A rewrite carries the whole file as a tool-call
argument, and that argument stays in the conversation afterwards: a 44 KB file rewritten once is
about 12k tokens of context for the rest of the session. Above `[tools] rewrite_guard_bytes`
(32 KB, `0` off) clobbering an existing file needs `force: true`, and the refusal names `patch` and
the size it would have cost. Nothing is written when it refuses, so the model loses one round trip
and keeps its context.

## The turn budget

`[agent] max_iterations` is `usize::MAX` by default, which is to say no cap. It is not an `Option`
because every caller that counts a budget keeps working with a length that never ends:
`for turn in 0..budget` simply finishes when the model stops asking for tools.

The field has a custom deserializer and serializer pair (`de_turn_limit` / `ser_turn_limit`) so that
`config show` and the starter file say the word `unlimited` instead of `18446744073709551615`, and
so that `unlimited`, `none`, `inf`, `infinite`, `0` and `-1` all parse to no cap — the spellings
people type when they mean off. `config set` writes every one of those words as `unlimited`
(`settings::set_in_text` normalises before its kind check and its read-back), because the file has
one spelling of "no cap" and a synonym left as typed would be refused by the comparison against the
value the loader resolves (`#1989`). A single run still overrides it with `RunOptions::max_iterations`,
where `0` is read as 1 rather than as no cap: a run allowed no request is not a run.

`budget_note` is the other half. When a cap *is* set, the system message for the second-to-last and
last turns gains a paragraph telling the model to deliver rather than start a new check. It is
`None` for an uncapped run, so the default costs nothing per request, and it exists because a model
that learns about the cap by dying mid-plan spends its last turns proving what it already built.

**What happens at the cap (`#2431`).** The note is a hint the model may outvote; spending the last
turn used to end the run on a bare count. Now the loop makes one more, **tool-less** request with
`BUDGET_SUMMARY_NUDGE` in it — a `pub const` so a session or compaction projection can recognise the
row it was stored as (`is_scaffolding` matches `BUDGET_NUDGE_PREFIX`, pinned to the constant by a
test, so the nudge never reaches a digest as if the person had typed it). That reply is the turn's
answer, its `think` spans stripped, an empty one retried once, and it comes back as
`RunResult.ended = RunEnd::BudgetReached` — neither `Completed` nor an `Err`, so cron delivery and a
goal judge deliver the summary instead of dropping the turn, and `Ending::BudgetReached` says the
same thing to a `run_settled` hook. A summary call that cannot answer at all (provider down, or
empty twice) lands on `budget_fallback`, whose sentences are built from the command registry, and an
interrupt during that call is `Error::Cancelled` with the pending message requeued — never the
fallback.

## The transcript reads as a document

Three things make the printed transcript readable rather than merely complete, and each of them is a
decision about what *not* to print:

- **A turn is framed.** The question gets a rule above and below; the answer gets a rule, a name and a
  closing rule. `rule_line` is emitted once between two framed blocks, tracked by an `on_rule` flag —
  two rules in a row is the seam that gives an assembled transcript away.
- **An answer with no text draws no card.** The message that carries only `tool_calls` has empty
  content; rendering it would put a name on an empty frame.
- **A tool call is one line.** `✓ shell({"command": "date"})`, coloured by outcome, with the arguments
  truncated to the line. The output — exit code, stdout, stderr — goes to `<state>/log/<session>.log`
  by way of `App::log_tool`, appended as it arrives. The transcript is a record of what was asked and
  answered; the log is the record of what was run. Keeping both in one column means the answer is
  buried under its own plumbing.
- **`#3061`: the log is written off the UI thread.** `App::log_tool` only formats an owned
  `toollog::ToolLine` and `try_send`s it on a bounded queue (`QUEUE`, 256) to one writer thread the
  interface loop owns; the writer does `create_dir_all`, the append open and the `writeln!`. The
  split exists because those are synchronous calls on the thread that also reads keys and paints, and
  a slow disk is a stall between a keystroke and the frame that answers it. `try_send` never blocks:
  a full queue drops the entry, which this log was always allowed to do ("a full disk costs the log
  line, never the turn"). Dropping the sender — on every exit path, error ones included — closes the
  channel, and the loop `join`s the writer, so everything queued is on disk before the process goes.
  Nothing holds a file open between entries, so a `SIGKILL` loses only what was never dequeued.

`UNSAVED` log files are named `unsaved.log`, and the path is best-effort: a full disk costs the log
line, never the turn.

## Structured output

A reply that will be parsed is a request, not a wish: `RunOptions.output_schema` shapes the turn,
and the caller's validator judges it. The two are separate on purpose.

**The schema rides in `RequestPatch::extra_params`.** That map already exists as the one path from
a decision to the request body, so `response_format` needs no new plumbing in the provider trait,
no second body builder, and no dialect knowledge in `eclipse-core`. The loop inserts it *after* the
hook's patch, because a schema is a promise the caller made — a hook that rewrote it would be
promising something else on the caller's behalf — and the provider merges `extra_params` last, so
nothing can quietly drop it. The wire shape is OpenAI's `json_schema` with `strict: true`; a backend
that ignores the field is not an error, just a model that answers prose.

**The parse is the caller's, not the loop's.** The loop cannot know what a reply is being parsed
into, so `run_checked` takes an optional `&Validator` — `Fn(&str) -> Result<(), String>` — and only
the entry points that promised a shape pass one: `run_typed::<T>` passes `serde_json::from_str::<T>`,
`eclipse run --schema` passes "is this a JSON value". Everything else is the same loop. That is also
what keeps `schemars` out of the dependency tree: deriving a schema from a Rust type is a
convenience a caller can have in its own crate, and a build that never asks for a shape pays
nothing.

**One retry, with the error as feedback.** When the validator says no, the reply has already been
stored — it is real, the model wrote it — so the loop appends a user message quoting the parse
error and continues, which spends one turn of the run's budget. A second failure returns
`Error::Unparsed { error, reply }`: the reply is carried because "invalid JSON" alone sends you
re-running the whole prompt to find out what it said. `AgentEvent::SchemaRejected` reports both
attempts (`retrying: true` then `false`) so the CLI readout, the TUI note and the dashboard's
`schema_rejected` event all say why a run took two turns. A retry that validates **spends** the
miss (`#2109`): the `false` belongs to a run that ends on the parse, so a gate sentence further
down is reported as itself rather than as an older parse error about a reply nothing rejects.

**Two deliberate omissions.** No schema *validation* — the build does not implement JSON Schema
dialects, and a half-implementation would be a third opinion between the model and the parser. And
no schema on the interactive surfaces: the dashboard's run passes `output_schema: None` and the
REPL passes no validator, because a chat pane has no type to parse into. `[agent] output_schema`
therefore means "the default for `eclipse run`", not "every reply in this install".

## Approvals and the run's provider

Two seams in this area are worth knowing about, because features hang off them.

**Approvals carry three answers, and a durable one.** `Approver::decide(&Pending)` returns a
[`Decision`]: `Allow`, `Deny(reason)`, or `Defer`. The first two are what the prompt has always
meant — with a reason now attached to a denial, because "the user declined" teaches a model
nothing. `Defer` is new in M13 and is the answer that says *nobody answered*: the call does not
run, nothing is invented for it, and the loop stops the turn with
`Error::AwaitingApproval`. `Approver::approve(tool, summary) -> bool` survives as a convenience
with a default implementation, so a front-end that only has two answers can keep ignoring the
third.

**A deferred call outlives the process that asked.** `crate::approvals` is one table
(`approvals`: session, message seq, position, call id, tool, summary, args, decision) and no
machinery around it. The loop writes each row as the call is collected, not once the batch is
done — a later call in the same turn can end the run through a hook's `Stop`, the malformed-call
guard or a store error, and a batch written at the end loses exactly the intent the table exists
to keep (the rows are `ON CONFLICT DO NOTHING`, so writing one twice is writing it once).
`eclipse approve` writes the decision into the same rows; the next run reads them. Because a
call's row is keyed by the message that carried it, "which calls are waiting" is a query, not a
state machine — there is no run registry, no daemon, and no second copy of the transcript to keep
in sync.

Resuming is `RunOptions.resume`, which skips the user message and the `run_start` hook: the history
already ends with the model's calls, and `resume_tool_calls` walks the unanswered ones before the
loop starts. A call with a recorded decision is dispatched through `dispatch_scoped` with a
`Recorded` approver — same guards, same hooks, same policy — so an approval grants *that call*, not
a standing licence, and a tool that asks again internally still reaches the live gate. The **row is
the replay source**, not the transcript: `Pending.tool`/`Pending.args` carry the call as it will
run, which differs from what the model wrote whenever an `on_dispatch` hook repaired it before the
gate saw it. Replaying the transcript's version would run the call the repair existed to prevent,
and re-asking the hook would run whatever it says *now*; neither is the call the human answered.
A call with no recorded decision stops the run with `AwaitingApproval` again; a call with no row at
all is the old interrupted case and is answered `interrupted before the tool finished`.

`#2993`: a row is written for **every** call of a batch before it is dispatched, so a run that dies
in any way other than an unanswered gate — a restart, `SIGTERM`, a crash, a dropped stream — leaves
one too and the next run asks instead of inventing an answer. `tool_outcomes` tells the two
readings apart: a row plus an outcome row means the call **ran** and only its stored result is
gone, so it is never run again and the answer says so. The turn is
all-or-nothing: if any waiting call is unanswered, nothing in that message runs. Once a call's
result is in the transcript its row is deleted, which is what makes a second `approve` a no-op
instead of a replay.

The session lock does the rest: two processes resuming one session cannot both get in, and the
loser reads `session <id> is in use by pid <n>`.

**The provider is resolved per run, not read off the agent.** `RunCtx` carries
`provider: &dyn ChatProvider`, built at the start of each run by `Agent::provider_for_run` from
the stored `ProviderConfig` plus any model chosen at runtime (`--model`, `/model`). That is why
a model switch takes effect on the next run without rebuilding the agent, and why
`Agent::set_model` builds a provider once up front: an unusable name fails where the person is,
not mid-turn. It is also the slot the route table (M12) fills; a `delegate` child builds its own provider from its route, not from this one.

## Runtime loop

`Agent::run(session, prompt, approver, on_event)` returns a `RunResult` and emits
`AgentEvent`s: `ToolCall`, `ToolResult`, `Delta`, `Message`, `ContextTrimmed`. Session
ids are validated first (see [Storage layout](#storage-layout)); if none is given a new
one is generated (`<unix-ms>-<pid>-<counter>`). The CLI `run` does not print the
generated id; the REPL fixes the id before the first message so a failed turn can be
retried in the same session.

Two locks are held for the whole run:

1. an in-process `tokio` mutex per session id, and
2. an exclusive `flock` on `<id>.lock` (see [Storage layout](#storage-layout)), which
   also excludes **other processes** sharing the state directory. Acquisition retries
   every 50 ms for up to `sessions.lock_wait_secs` (default 30, `0` = one attempt) and
   then fails with `session <id> is in use by pid <n>; waited <n>s`. The holder writes
   its pid into the lock file; the kernel releases the lock when the process dies, so a
   crashed run never leaves a session locked. On non-Unix targets the `flock` is skipped.

`Agent::run_cancellable(…, &Cancel)` is the same run with a cancellation token
(`eclipse-core/src/cancel.rs`: a cloneable `AtomicBool` + `Notify`). The flag is checked
before the run starts, after both locks, at the top of every iteration, and it races the
provider request and every tool call via `tokio::select!` with `biased` (cancel first).
A cancelled run returns `Error::Cancelled` and:

- stops at the check point — the in-flight HTTP request or tool future is **dropped**
  (a `shell` child dies with its future, `kill_on_drop`);
- writes nothing for the step it abandoned: the prompt (and any completed tool results)
  stay, no assistant message is invented;
- so a tool call interrupted mid-flight is answered by `repair_dangling_tool_calls` on
  the next run, exactly like a crash.

Front-ends: the CLI cancels on SIGINT (a second SIGINT exits 130 at once), the dashboard
on `POST /api/runs/:id/cancel` (or the `/stop` word). A closed response body **does not** cancel
the run (`#1601`): a run's events go into a per-run frame log (`crates/eclipse-web/src/runhub.rs`)
and a response body is one reader of it. Each frame carries a monotonic `seq`; the log is bounded
by frame count and by serialized bytes, oldest evicted first, and eviction through a seq is
recorded so an attachment that asked for one of those frames is told it missed them
(`truncated`) instead of drawing a transcript with a hole in it. `GET /api/runs/:id/stream?since=N`
replays from a seq and then goes live; `POST /api/chat` answers with an attachment at 0, so the
first paint and a reattach are one code path. `GET /api/sessions/:id/run` names the run in flight
for a session and the store row its own message took, which is how a reloaded page — which knows a
session, never a run id — paints `seq <= start_seq` from the transcript and the run from then on
without drawing any row twice. Two turns of one session can be in `st.hubs` at once, because a turn
that has sent `done` keeps its hub while the retain sink holds the ring open; the answer is the
newest unfinished run (`max_by_key` on `start_seq`), not whichever `HashMap::values` reached first
(`#1963`). Rendering happens once, in the run's writer (markdown parse, the
file a call produced), so two attachments cannot disagree about what the turn said. `#851`
cancelled on hang-up and `#643` let the turn continue unaddressable; both existed because there
was nothing to reattach to, and the log is that thing.

`#2551`: a page follows one run, so leaving it for another session or `+ New session` aborts its
reader and opens a *quiet* one — `GET /api/runs/:id/stream?since=<u64::MAX>` — which is sent no
frames and exists only to be counted in `Hub::readers`, the number the unread-grace watchdog reads.
The run therefore survives the navigation, and `openSession` → `liveRun` → `attachRun` replays it
from the log when its session is opened again; the attach drops the quiet reader first, so a run on
screen has one reader.

**`/stop` is the word for that token** (`#645`), and each front end reaches the *same* handle its
gesture does rather than growing a second path. The full-screen interface holds the run in
`Running { cancel, steer }` — the one `esc` and the Stop key cancel, and the queue Enter fills
(`#646`) — so `/stop` sets that flag and the turn's own end is what reports it. The dashboard cannot
name a run id, so `AppState::cancels` keys each live run by run id *and* records its session;
`/stop` cancels every entry whose session is the open one, which is the same `Cancel`
`POST /api/runs/:id/cancel` takes off the same map. The table marks the word for `Tui` and `Web`
only: the plain REPL reads no input while a turn runs, so a `/stop` typed there could only ever
answer "nothing is running" — `^C` is that front's gesture.

### Typing during a run: `Steer` (`#646`)

`Steer` (`eclipse-core/src/steer.rs`) is a cloneable, bounded queue of user messages. The front that
owns the run keeps one handle and passes a clone in `RunOptions::steer`; the run drains it **at the
iteration boundary** — the top of the loop, after the previous turn's tool results are committed and
before the next request is assembled. That is the only point where the conversation can gain a
message without rewriting a request that is already streaming, and it is the same boundary
`completion_call` and `model_turn_finished` fire on, so a hook and a steer see the same turn counter.

Draining there, and not once before the loop, is also what makes the last request honest: a capped
run whose final iteration is next drains before *that* request, instead of holding the words for a
turn the budget will not spend. A message that arrives after the last request has nothing to join;
it stays in the queue and the front turns it into the next turn, which is why the queue is a handle
the front keeps rather than state the run consumes.

A drained message is an ordinary `user` row: `store.append_seq` gives it a sequence number, the
history the request is built from gets it, and every surface that reads the store afterwards draws
it where it arrived. There is no steering pseudo-role and no hidden injected document — a message
the model read has to be a message the transcript has. `AgentEvent::Steered { text, pending }` is
emitted per message so a surface can mark the bubble it echoed as read and paint how many are still
waiting.

Bounds are in the queue, not in each front: `STEER_CAP` messages of `STEER_MAX_CHARS` characters,
and a push past either returns `SteerPush::Refused` with a sentence naming the number. A refused
steer draws nothing — a bubble for a message nobody held is a transcript claiming the model was
told something it never read.

Cancel and steer are joined where the run is held. The interface's `Running { cancel, steer }` and
the dashboard's `LiveRun { session, cancel, steer }` are what `esc`, `/stop`,
`cancel_session_runs` and `POST /api/runs/:id/cancel` take both halves from, so a stopped run drops
its queue in the same call that ends it: a run that will never reach a boundary must not leave text
looking like a pending turn.

A waiting message can also be **taken back on its own** (`#1633`): `Steer::remove` drops the first
message whose words match, and `POST /api/runs/:id/steer/remove` puts that behind the bubble the
dashboard echoed. The words are the identity rather than a position, because the run drains from the
front — an index the page computed one frame earlier can name a different message by the time the
press arrives — and the text is already the key `Steered` carries. Stopping the run used to be the
only way to withdraw a message, which ends the work the message existed to steer. Three answers, each
a different fact: `200` with the count still waiting, `404` when the run has settled (there is no
queue to take anything back from), and `409` when the words are no longer waiting — the run read them
at the boundary, or a second press got there first. Nothing about the run is cancelled, and the
transcript keeps the bubble marked `not read`, the same honest row a stopped run leaves.

Fronts: the interface turns Enter while busy into a push (`tui/mod.rs`, `steer`); the dashboard posts
`POST /api/runs/:id/steer`, echoes the bubble, and on `404` — the run settled between the press and
the request — sends the words as the next turn. The Telegram lane (`telegram.rs`, `#2374`) keeps a
queue per `(bot, chat)` turn: the turn registers it while the model works, a message that arrives
in that window carrying plain words is pushed into it rather than waiting in the lane's FIFO, and
the same handle is the `LiveRun` the dashboard reaches — so `POST /api/runs/:id/steer` reaches a
Telegram run too. A command, a photo or a file is not a steer and keeps its place in the FIFO;
words a run never reached become the next turn. `eclipse run`, cron and the gateway's API turns
never fill the queue they were given.

## Context management

**On by default, at 70% of the window.** `provider.context_budget_tokens` wins when it is set;
otherwise the rail is `[context] compact_at` (**0.70**) times the model's window — the route's own
`provider.window_tokens` when that route stated one (`#2438`), else `[context] window_tokens`, else
what the endpoint advertised. Only two things turn
compaction off: `compact_at = 0`, or a window nobody stated — a request is never shortened on a
guess. The 30% the default leaves absorbs the estimator's error: `used` is the server's own count
while the budget is `ceil(chars / 4)`, and tool output tokenizes nearer 3.0–3.1 characters per token,
so a live session put a 0.85 rail at 103% of a real 327,680-token window — which is why the default
is 0.70 (`#2164`). A rail pinned at the window is still honoured, but no surface draws it as a
tripwire — the read-out names it at 100% of the window, and `doctor` warns when a stated window
leaves the rail less than a tenth free, and reports a rail that cannot fire before the provider
refuses the request: `compact_at × window` past 0.8 of the window, or a route's
`context_budget_tokens` at or above its own window (`#2594`).

- **Estimate**: `ceil(chars / 4)` per string plus 4 tokens of per-message overhead; the
  advertised tool specs (JSON, `/4`) count as fixed overhead. This is a heuristic, not a
  tokenizer.
- **Trimming** (`plan_trim`): whole **turns** (a turn starts at each user message) are
  dropped oldest-first from the *outgoing request* until the estimate fits; the system
  prompt and the newest turn are always kept; the stored transcript is never modified.
  A plain note is added to the system prompt:
  `[trimmed N older turn(s) (M message(s)) to fit the context budget; earlier conversation is not shown]`.
- **One user turn: cut at steps (`#2582`).** A one-prompt agentic run — one user message followed
  by many assistant/tool messages — has no second turn boundary, so `plan` falls back to `step_units`:
  each assistant message together with the tool results that answer it is one cuttable unit, the
  first user message is the head under the same reserve rule, and the newest steps are the tail
  (still bounded by `protect_last_n` and `tail_budget_tokens`). A call is never separated from its
  result, and the step cut reports its dropped steps in `Trimmed.turns`. `plan_forced` uses the same
  cut, so `/compress` shrinks a one-turn history; fewer than two steps still plans nothing. With
  two or more user turns a newest turn that alone overruns the tail budget (or the rail) is cut
  inside itself by the same step rule (`#2592`): the older turns keep the turn-boundary cut, the
  newest turn contributes its newest fitting steps as the tail, and the head stays the first turn.
  A one-step newest turn, or one whose newest step alone overruns the tail, is left whole. The
  assembled request thus never starts on a tool result, in both the budget plan and the forced one.
- **Reactive overflow recovery (`#2582`).** A provider refusal of HTTP 400 or 422 whose body says the
  request exceeds the window (`context::is_context_overflow`: `context_length_exceeded`, `maximum
  context length`, `prompt is too long`, `input is too long`, `exceeds the context window`, …) is
  not an `InvalidRequest` in the sense the retry policy and the router mean: the turn is re-planned
  once as a forced compaction and sent again, guarded to one recovery per turn (`recovered_turn`).
  The rebuilt request must be over 1/20 smaller than the refused one or it is not sent at all; a
  second refusal, or a plan that cannot shrink, ends the turn with `overflow_error` — a provider
  failure keeping the endpoint's status and body, with a hint naming the cause, the estimate and the
  next move. A limit quoted in the body (`context::quoted_context_limit`) lowers the run's planning
  window (`Agent::lower_window_to`, never raising it). One `tracing::info!` line records each recovery
  (estimate before/after, rail, quoted limit). `is_retryable` and the router's hop rule are untouched:
  a plain 400 stays non-retryable and never hops, and a 500 with the same words is not an overflow.
- **Reply reservation (`#2582`).** When `provider.max_tokens` is configured and the rail comes from
  `compact_at` of the window (not an explicit `provider.context_budget_tokens`), the share is taken
  of `window - max_tokens` (`ContextPolicyConfig::budget_reserving`), because a prompt that fits only
  with no room to answer is not a fit.
- **Compaction is compute plus model, and nothing else.** There is one way a trimmed middle is
  described: `compact::compile` builds the document deterministically, and (with
  `[context] judge`, on by default) **at most one** judgement call per dropped range explains the
  parts a manifest of commands and files cannot carry. The old model-written summary is gone —
  key, code, schema field and wire field all removed — because two descriptions of the same middle
  meant two chances to disagree with the transcript, and the summary was the slower and the less
  accurate of the two.
- **Compiling**: `compile(turns, &Options)` renders the sections (task snapshot, original
  request, what changed, decisions, errors, files, the `[#4]`-style log rows, coverage) into
  `handoff_chars`, capped at a quarter of the context rail. Every log row points at a real
  message (`session_search(session='<id>', around_message_id=N)`), so the document is an index with
  prose, not a replacement transcript. `compact::VERSION` is part of the document's header; a
  stored handoff built by another compiler version is never reused.
- **The plan block (`#657`)**: `## Plan` sits beside `## Original Request`, above the constraints.
  The plan is store state, not transcript, so `compile` takes it as `Options::plan` and renders one
  line per **active** step — `- [~] 551 — #551 the writer cluster`, the mark, the id a merge patches
  by, and the step's own words through `clean` so a newline in one cannot open a section of its own.
  Finished steps are left out and counted (`- … N more step(s) to do`) for the reason Hermes leaves
  them out of its todo injection: a finished step in a handoff invites the model to do it again.
  **Open Threads stays** — it catches what was never a plan, which is most of a conversation. The
  section is on `DROPPABLE_SECTIONS` last, after the ledgers and the memory block, because a list
  of what is left is what the agent needs at a boundary; `VERSION` moved to `2.1.0` with the
  section.
- **A section dropped for the budget is named (`#2804`):** `drop_section` recorded what it gave up
  in `Projection::dropped_sections` and nothing ever read the field, so a section could vanish with
  no trace and the document read as if the session had never had one. The renderer now prints one
  note beside the log's marker paragraph — `(dropped to fit the budget: threads, error_names — a
  compile with more room restores them.)`. It sits in the log's own block, not the prose, because
  `prose_len` stops at the log heading: a note counted as prose would buy room by dropping the very
  sections it reports and then grow longer doing it. It opens with `(` so `merge_previous` skips it
  like the marker — re-importing it would stack a second note on top. `VERSION` moved to `2.2.0`.
- **A judgement call refused as too long retries smaller (`#2582`):** if the judge request itself
  gets a context-overflow refusal, `Agent::judge` halves the digest limit and asks once more (at most
  two attempts); the deterministic handoff still ships either way.
- **Reuse**: the document is saved as the session's `memory` row (schema v3: `{version, handoff}`) with
  its exact coverage. `Handoff::covers(turns, messages, from, to)` demands the same counts, the same
  compiler version **and the same range** — `covered_from`/`covered_to` are the `seq` of the first and
  last covered message. The counts alone cannot identify a window: `Trimmed` is measured from
  `head_end`, which flips when the budget, the model or `protect_last_n` changes, so "1 turn, 2
  messages" names several different drops. Since `#657` the plan's revision is part of the same
  key (`Handoff::plan_revision`): the document quotes the list as it stood, so a write after it was
  compiled — a step finished, the next one started — makes the stored block stale, and a stale
  `in_progress` is exactly the disagreement the revision exists to catch. A handoff written without endpoints (any file from an
  older build) is never reused. A handoff compiled from a larger middle is a re-render of the same
  sections, not a prefix of them, and reusing it would describe messages that are still in the tail
  verbatim. A reused handoff costs no provider request. A record whose `version` is newer than
  `MEMORY_VERSION` is refused and replaced on the next write, never half-read.
- **The judgement pass (`[context] judge`, on by default)**: `Agent::judge` builds
  `compact::compile_digest(dropped, Limits::default(), JUDGEMENT_DIGEST_CHARS = 7000)` — the
  same deterministic extraction the body is made from, never the transcript — redacts it
  (`redact::redact`, so the pass cannot launder a key out of an old tool result), and makes
  **one** `ChatProvider::chat` call on the `[provider] judge` route (else `provider.aux`, else the
  primary provider) under `judge_timeout_secs` (45; `handoff_chars` defaults to 12 000 — both moved
  in `#2594` so a local thinking judge has room to answer and the section has room to fit).
  `Handoff::judgement_note` records why a handoff carries no section (timeout, provider error, the
  validator's sentence, no room), and the same sentence is on the `compaction:` journal line
  (`#2593`).
  `compact::clean_judgement(reply, digest)` owns every judgement about the answer: bullets
  only (`- ` prefix, headings and preambles dropped, ANSI and `…` reasoning stripped), 8
  bullets × 300 chars after `elide`, exact-duplicate collapse, a per-bullet 5-word shingle
  count (≥3 = a loop), and **grounding** — every token that looks like a fact (a path, a
  `:port`, a number of ≥3 digits, a dotted name with a letter, a hex id of ≥6, an
  `UPPER_ENV_NAME`) must appear in the digest, or that bullet is dropped. Surviving bullets go
  into `compact::Options::judgement` and are the ONLY model-written bytes in the document;
  `Handoff::judgement` records them, the model that wrote them, and when, so reuse can report
  it without re-parsing the text. An empty result is `Err`, not an empty section.
- **The document is honest about its own losses, and the log outlives the prose.** What gives way
  when the budget is tight, in order: the ledgers lose entries (three kept per ledger, then one),
  the droppable sections go whole, the verbatim block elides, the log's marker paragraph collapses
  to one line — and **then** log rows. The Session Log is the index that makes every other line
  recoverable (`[#N]` → `session_search`), so it is not what a budget spends first; the prose is
  also never given less than half the document, so the split cannot run away the other way. Both
  halves are counted when they lose: `(N older entries omitted)`, `(… N older command(s) omitted)`,
  `(N older omitted)` on `## Blocked`, and one `… N older log line(s) omitted` note. If the rail is
  so tight that the compiled document cannot hold the decision section at all, that section is
  dropped last of everything, because it is the only part no reader can re-derive, and the status
  becomes `Rejected("the handoff had no room for the section")` with no judgement stored: nothing
  reports bullets a document does not carry.
- **The tail has a size, not only a count (`#1315`)**: `plan` fills the tail newest-first while
  **both** hold — at most `protect_last_n` turns, and at most `tail_budget_tokens` of them. The
  budget comes from `[context] protect_last_tokens`: unset is a quarter of the window in force,
  `0` is no budget (the 0.27.0 behaviour, down to sending a huge tool result whole), and the newest
  turn is kept whatever it costs. `Windows::tail_tokens` and `Windows::tail_budget_tokens` carry
  what the plan spent and against what, so `eclipse context show`, `compact verify|compare` and
  the `/compress` report name the same numbers the loop used instead of recomputing them. Inside
  the tail, `assemble` sends a tool result over `TAIL_RESULT_CEILING_TOKENS` (2 000 estimated
  tokens) as its head and its tail with a marker naming the omission: the marker is paid for out
  of the same ceiling, and a message carrying pictures is never demoted (the pictures are the
  cost, and cutting the text would not buy them back).
- **Manual compaction**: `/compress` (alias `/compact`) sets a process-wide flag, and from the
  next request on `plan_trim` plans the head plus `protect_last_n` turns verbatim — still inside
  `protect_last_tokens`, because the tail is what a person is trying to shrink — and the middle
  as the handoff, whatever *rail* the budget says. It changes what is *sent*, never the
  transcript.
- **The rail is re-checked after everything that grows the request (`#2004`)**: `plan_windows`
  measures the history, and the handoff note, a hook's `preamble`/`documents`/`history` and the
  describe pass all land after it. So `drive` measures the assembled request once more — after
  `sight`, the last edit to it — with the turn's tool specs counted in (`#2107`), and when it is
  over `context_budget()` the overrun is charged to the history and the plan is remade
  (`Agent::retrim_for_overflow`): the note and the documents are paid for out of older turns rather
  than out of the model's window, and the note is recompiled for the wider drop so its
  `compiled N older turns` line stays true. The rebuilt request is measured again and the plan is
  remade while it is still over, bounded so a note that keeps growing cannot be made to fit by
  dropping more turns (`#2167`), and a hook-supplied `history` is not re-planned at all because
  `apply_patch` puts it back a line later, which would discard the re-trim in the same breath.
  A first plan that dropped nothing is no exception —
  it is the case a late addition breaks (`#2061`) — and the second plan is taken only when it
  drops more than the first, which is what says there is nothing left to give. The newest turn
  and the first one are still never cut — that rule stays in `plan`, which is why the answer is a
  second plan and not a slice of `messages`.
- **Measuring it (`compact::verify`, `eclipse compact verify|compare`)**: the compiler's claims
  are checked mechanically, with no provider call and no write to the session — and no write *of*
  the store either: a sessions directory that has no database yet is refused by name rather than
  opened, because opening one imports every `.jsonl` transcript into it (`#2068`).
  `verify::measure` compiles the middle once (`--determinism`: twice, from a fresh `Options` each
  pass, compared byte for byte) and then re-reads the document's Session Log against the rows it
  cites: each `user:`/`assistant:` line's fragments against that row's `clean`ed content, each
  `→ tool: target` line against the row's own `compact::call_summary` (the renderer's own reading,
  so the check cannot disagree with what was written), each `← tool status: excerpt` line's
  fragments against that row, and the tool name against the call the row answers by
  `tool_call_id` — the name is never on the result row, so it is resolved by pairing rather than
  assumed. A row that is JSON is also searched through its decoded string values, or an escaped
  newline in a tool result would look like a fabricated sentence. A fragment that is not there is
  a `Violation` and the command exits non-zero. `compare` adds `retention`: the four ledgers
  `compact::facts` extracts (files with their verbs, commands, error names, blocked entries) each
  counted present/absent in the rendered document, against the transcript — there is no other
  description of the middle to use as a baseline any more. Retention misses are reported and do
  **not** fail the command; they are the reason the budget exists. `verify::Measurement` also
  reports the middle's raw characters (content plus tool-call arguments) and the compile's wall
  clock, so `share()` and ms per compile are numbers rather than adjectives.
- `ContextTrimmed` is emitted only when the trimmed amount changes and `turns > 0`. Its
  fields: `turns`, `messages`, `memory`
  (`MemoryStatus`: `NotUsed`, `Reused`, `Saved`, `SaveFailed(msg)`), and `judgement`
  (`JudgementStatus`: `Off`, `Used { bullets }`, `Rejected(msg)`, `Failed(msg)` — rejected
  means the model answered and the validator refused; failed means the call produced no
  answer). In the web SSE form `memory` is `not_used`/`reused`/`saved`/`save_failed` with
  `memory_error`, and `judgement` is `off`/`used`/`rejected`/`failed` with `judgement_bullets`
  and `judgement_error`.

Memory is strictly **per session**: it is read and written only for the session being
run, is deleted with it, and is not exported. There is no cross-session or long-term
memory store.

## Storage layout

Everything lives under one root, `<home>` = `$ECLIPSE_HOME` or `~/.eclipse`. State directory
`<state>` = `<home>/state`; a profile's is `<home>/profiles/<p>/state`, beside that profile's
config so the subtree moves or deletes in one piece.

```
<state>/
  history                  REPL history (rustyline), 0600, ≤ 1000 entries
  sessions/                (or sessions.dir)
    sessions.db            SQLite: sessions, messages, memory, FTS index      0600
    sessions.db-wal        write-ahead log (transient)
    <id>.lock              cross-process run lock: the holder's `pid <n>`, flocked  0600
    <id>.jsonl             legacy transcripts, kept after import and imported once
    <id>.meta.json         with their title and memory sidecars; never re-read
    <id>.memory.json       unless the session is not in the database
```

Config directory `<config>` = `<home>` itself. The parts that hold things the agent writes or
reads as its own:

```
<config>/
  config.toml  .env        configuration and secrets
  memory/                  context files, all three in one directory (see Context files)
    AGENT.md USER.md MEMORY.md
  skills/                  shared skills
  scripts/                 shared scripts: plain executable files, subdirectories allowed
  profiles/<p>/            the same set again for a profile, which replaces rather than
                           adds to the shared one (scripts/ included)
```

**Scripts.** `Config::scripts_dir(env)` is `scripts/` under `context_dir`, so it follows the
profile exactly as `MEMORY.md` does: the profile's when one is in effect, the shared one
otherwise, with no fallback from one to the other. It is made absolute (a relative `--config`
would otherwise give a relative directory, and a `cwd` change would move it). The directory is
created by the first `write_file` that targets it and never by a listing. It is the only
directory outside the workspace `write_file` may write.

**Sessions live in SQLite.** `sessions.db`, in WAL mode so a reader (a dashboard, a
`sessions list` in another shell) never blocks the CLI's writes, `foreign_keys=ON`,
`synchronous=NORMAL`, `busy_timeout=5000`.

| table | holds |
|---|---|
| `sessions(id PK, created_ms, updated_ms, title, preview, messages, origin, pinned, archived)` | one row per session: everything a listing needs, without touching a transcript |
| `messages(session_id, seq, at_ms, role, body, PK(session_id, seq))` | the transcript, one row per message, `body` the message JSON verbatim |
| `memory(session_id PK, body)` | the compiled handoff (schema v3), one per session, cascaded with it |
| `messages_fts(session_id, seq, content)` | a plain FTS5 table for search; message rows stay the source of truth |

- **`origin` says what made the row**, and nothing more: since `#1494` it is provenance, while the
  front a turn arrives on decides which agent answers it. The values are `native` (a conversation),
  `jsonl` (imported from a legacy file), `subagent:<parent id>:<route>` (the session a `delegate`
  call ran its child in; see [Subagents](#subagents-the-delegate-tool)), `api` (`begin_api`, a
  session the gateway's `POST /v1/chat/completions` opened), `bot:<name>` (`begin_bot`, a chat
  lane's conversation) and `flare:<run>:<n>` (`begin_flare`, one child of a flare run).
  `SessionStore::begin_subagent` creates the row with that origin before the child's first message,
  so the mark survives `append`'s `ON CONFLICT DO NOTHING`. `SessionInfo::subagent()` parses it, and
  `SessionInfo::tagged_label` turns every one of those values into the badge a listing draws. The
  dashboard's list and the TUI picker show it, and `--continue` skips a subagent: the child of the
  last run is newer than the conversation, and reopening it would be reopening a job the user never
  typed. It stays an ordinary row otherwise: `sessions show`, `export`, `search`, `delete` and
  retention treat it as any session, so `keep_count` counts children too.
- **Why a database rather than one file per session**: listing, searching, titles and
  pruning are index problems. Walking files meant reading every transcript to render a
  list, and sidecar files that could be orphaned by a rename or a delete.
- **`body` is the message JSON, not columns**: a message's shape can grow (`tool_calls`,
  `tool_call_id`, whatever comes next) without a migration, and a round trip cannot lose a
  field the schema forgot. `role` is projected into its own column because it is indexed
  and read alone.
- **Ordering**: `append` computes `seq = MAX(seq)+1` inside the transaction and inserts the
  session row first — the foreign key is immediate, and a message cannot exist before the
  session it belongs to.
- **Preview**: captured once, when the first user message is appended, so listing is one
  query rather than N.
- **Search**: `SessionStore::search` uses FTS5 when the bundled library has it, `LIKE`
  when it does not, behind one method — callers never branch. Terms are quoted before they
  reach `MATCH`, so a query containing quotes, `AND`, or parentheses is a search rather
  than a syntax error. Tool call names and arguments are indexed too, so "which session ran
  `systemctl status nginx`" is answerable.
- **Legacy import**: on first open, every `<id>.jsonl` not already in the database is
  imported in one transaction, with its `.meta.json` title and `.memory.json` body, and the
  files are **left on disk** — a database that turns out to be wrong must never be the
  reason a transcript is gone. Import is idempotent (known ids are skipped), so deleting
  the database re-imports cleanly. A file whose middle is corrupt is refused whole and
  reported: importing part of it would silently drop a message. A truncated *final* line is
  dropped with a warning, as before.
- **Delete** removes the session rows, the memory row, the FTS rows, the lock file **and the
  legacy files** — not for tidiness, but because the importer would otherwise resurrect a
  deleted session on the next open.
- **Corruption** is reported, never hidden: an unparseable message body names the session
  and its `seq`; an unparseable memory row is an error to read and no memory to
  `usable_memory`. A legacy memory sidecar is imported verbatim so that stays true.
- **IDs**: 1–64 characters of `[A-Za-z0-9_-]`; everything else (path separators, dots) is
  rejected before it reaches the database.
- **Permissions**: the database is `0600` on Unix, as the transcripts were. Exports and the
  config file are also `0600`.
- **Titles**: 1–200 characters after trimming, no control characters; the session must
  exist.
- **Memory validity**: ≤ 64 KiB, non-empty handoff of at most `handoff_chars` characters,
  `covered_turns ≥ 1`, `covered_messages ≥ covered_turns`. `usable_memory` treats any
  invalid or corrupt row as absent; `save_memory` requires the session to exist.
- **Listing**: label = title, else the first user message (one line, 60 characters), else
  the id. `list()` orders `pinned DESC, updated_ms DESC, id DESC`, and every surface lists
  through it (`sessions list`, the `/resume` picker, the dashboard), so the pin is one ordering
  rule in one place rather than three. `list()` is the list a person reads, so it carries
  `WHERE archived = 0`; `list_with_archived()` is the same `SELECT` and the same `ORDER BY` with
  that predicate satisfied (`archived = 0 OR ?1`), which is what `sessions list --archived`,
  `GET /api/sessions?archived=1` and the page's `show archived` filter call. One statement, one
  ordering rule, two callers — a second query would be a second order to keep in step.
  `list_all()`/`list_all_with_archived()` are the same pair with `include_bots` set (`#1494`):
  a lane's conversation is one a person can open, so `sessions list`, the `/resume` picker and
  the sidebar read those, and every row says where it came from through `SessionInfo::tagged_label`
  (`[bot · nox]`, `[subagent · route]`, `[flare · run/n]`) — a badge, not a filter.
- **`pinned` is a column, not a title prefix or a sidecar**: it survives a rename, a title that
  is never set, and a delete of every other file. It is `INTEGER NOT NULL DEFAULT 0`, and
  `Db::open` adds it with a `PRAGMA table_info`-guarded `ALTER TABLE` — `CREATE TABLE IF NOT
  EXISTS` says nothing about a table that already exists, so a database from before this
  column would otherwise keep opening and fail later with "no such column". The same step is
  where any future column goes. `archived` arrived the same way: `INTEGER NOT NULL DEFAULT 0`,
  and the default is the whole migration, because every row that existed was in the list.
- **A pin outranks a retention policy, and the policy still counts it.** `prune_candidates`
  returns a `PrunePlan` — the ids it would delete plus `pinned_kept`, how many matched and were
  spared — so both `prune` and `auto_prune` say what they left alone instead of it looking like
  the limits did nothing. `archived_kept` is the same accounting for `archived`, counted apart
  so the sentence can name the flag: an archived session is not a candidate unless the caller
  passes `include_archived` (`sessions prune --archived`), and `auto_prune` never does, because a
  policy that runs unattended has no way to be given a flag. A pinned session holds its place in the ageing ranking rather than
  being removed from it, which is exactly what `auto_prune`'s `protect` has always done for the
  session a run is about to resume.
- **Lock file**: `<id>.lock` is created (with its pid) when a run takes it. The lock is
  advisory `flock` state, released by the kernel on drop or process death; the file goes
  when the session is deleted.
- **Export**: unchanged, and still the interchange format — JSON
  `{"format":"eclipse-session/1","id","title","messages":[{ts,message}]}` or Markdown (one
  section per turn; tool calls with no recorded result are flagged; results are fenced).
  The system prompt is not stored in transcripts and memory is not exported.
- **Retention**: `prune_candidates` selects sessions whose `updated_ms` is older than
  `keep_days` **or** that fall outside the newest `keep_count`; `0` disables a limit, and
  both `0` selects nothing. A legacy session imported with no readable records keeps its
  file's mtime, so a corrupt old transcript still ages. `PRUNE_CONFIRM_ABOVE = 10`: the
  CLI's `sessions prune` needs `--force` to delete more than 10. `auto_prune` (CLI
  `run`/REPL startup, opt-in) returns `NoLimits`, `Nothing`, `Pruned{removed, failed}` or
  `Skipped{would_remove}`; it never deletes more than 10 at once (it skips entirely
  instead) and never deletes the session being resumed with `-s`. The web server never
  prunes.
- **`-s` opens or refuses, and never creates** (`#1495`). `real_main` asks
  `SessionStore::exists` once, before either front draws — the TUI's first frame and the plain
  REPL's prompt both tell a person "this session is open" — and `bail!`s with the full id,
  `Config::sessions_dir(&process_env)` and the two commands that find the right one.
  `SessionStore::nearest` is the one lookup behind `did you mean`: a suffix match on the last eight
  characters (the window `status::short_session` truncates to), a prefix match on the millisecond
  stamp, or `title LIKE`, with a structural match ranked above a title match and the newest row
  inside either. `append_seq` still creates the row it is handed — that is what a **new** session
  does — so the refusal at boot, not a change to the store's write path, is what stops a blank
  screen minting a `native` row under an id that found nothing. `eclipse run -s` keeps its
  documented create-if-missing behaviour: a script naming its own id is not the gesture of
  reopening a conversation.

## Plugins

A plugin is a directory with a `plugin.toml`; `eclipse-core/src/plugins.rs` is the whole
implementation. There is no dynamic linking, no embedded interpreter and no in-process
plugin code — the plugin's manifest is data, and the only thing that executes is a process
the manifest names. A plugin therefore cannot corrupt the agent's memory, and the formats
can change without an ABI.

### Discovery and precedence

`Config::plugins_dirs` returns, in order:

1. `<config dir>/profiles/<profile>/plugins` (only when a profile is active),
2. `[plugins] dir` (tilde-expanded) or `<config dir>/plugins`.

`plugins::load(&dirs, &cfg.plugins.enabled)` walks each directory in order; a directory
with a `plugin.toml` whose name is in the allowlist is loaded. The **first** plugin with a
given name wins, so a profile's copy shadows the shared copy. Rejections — TOML error, name
not matching the directory, `api` newer than [`API`], a tool name outside `[A-Za-z0-9_-]`,
a missing prompt/schema file, an enabled name that was not found — become entries in
`Plugins::problems`. They are warnings on stderr and rows in `eclipse plugins list`;
they never stop the agent, because a broken plugin must not lock you out of your own tool.

### What gets registered

- `Plugins::tools(workspace, max_bytes, builtin_names)` builds a `CommandTool` per
  `[[tool]]`. A tool whose name already exists (a built-in, or an earlier plugin's tool) is
  rejected unless the manifest says `override = true`; then `ToolRegistry::register`
  replaces it (the registry is keyed by name, so last write wins).
- **A manifest's permissions are the config's to grant** (`#1012`). `policy = "allow"` and
  `override = true` reach a `[[tool]]`, and an MCP server's own policy reaching its tools, only when
  `[plugins] trust` holds `plugin:item` or a bare `plugin`; otherwise the tool registers as `ask`
  and an override is refused with a problem naming the entry. `with_config_mcp_env` is where the
  list is copied in, so the agent, `mcp list` and `doctor` all read the same trust.
- `Plugins::hooks()` builds `Hook`s; the runtime passes them to
  `ToolRegistry::with_hooks`, and `ToolRegistry::dispatch` runs them around every call:
  `policy deny` → **`before` hooks** → approval → the tool → **`after` hooks**. Guards
  pre-empt the approval prompt by design: a call a guard refuses is never shown to the
  user, which is also asserted by a test.
- `Plugins::prompts()` is appended to `agent.system_prompt` by `join_prompt` — additive
  only, fragments cannot rewrite or remove the configured prompt.
- `Plugins::provider_profiles()` is handed to `OpenAiProvider::with_profiles`.

### Process contract

`run_command` (plugins.rs) is the only place a plugin process is started:

| | |
|---|---|
| argv | from the manifest, never through a shell |
| cwd | the workspace, or the plugin directory (`cwd = "plugin"`) |
| stdin | one JSON object (tool: `{tool, arguments, plugin, workspace}`; hooks add `event`, `output`, `is_error`, `call_id` — the model-issued call id, `null` when the caller is not the loop) |
| stdout | the tool result / the hook's new output, capped at `max_output_bytes` (`read_capped`, same as `shell`) |
| stderr | carried back to the model on failure; the refusal reason for `before_tool` |
| exit | `0` = success; anything else = failure (or refusal, for `before_tool`) |
| env | `env_clear()` then `PATH`, `HOME`, `LANG`, `TZ`, the manifest's `env` names, `ECLIPSE_TOOL`, `ECLIPSE_ARGS` (the payload, only when it fits in 64 KiB — one env string cannot exceed 131072 bytes and a bigger one made `spawn` fail with `E2BIG`, `#371`; `ECLIPSE_ARGS_BYTES` states the size when it does not), `ECLIPSE_WORKSPACE`, `ECLIPSE_PLUGIN_DIR`, and `ECLIPSE_SCRIPTS_DIR` when a scripts directory is known (`PATH` itself is passed unchanged) — never the agent's whole environment, which can hold the API key |
| lifetime | `kill_on_drop(true)`, own process group on Unix, timeout default 30 s clamped to 1–600 s |

**A channel is the same envelope with a different question** (`#3066`). `[[channel]]` names a
process the same way `[[tool]]` does, and `Plugins::ask_channel` runs it through that same
`run_command` — same argv-not-a-shell, same scrubbed environment, same timeout clamp. What differs
is the shape: stdin carries `{event: "message", channel, plugin, message: {chat, from, text,
message_id, thread}}` and stdout carries one JSON object — `{ignore}` for a message that is not this
lane's, `{reply}` when the channel answered it itself, `{}` when the turn should run. A non-zero
exit, an unparseable answer or no answer at all reads as `ignore`: a lane that failed to answer must
not fail a turn the person is waiting on.

`channel::lane_turn` is the whole of what a lane needs from the gateway, and it lives in
`eclipse-core` for that reason: the gateway's own machinery is Telegram-shaped (reactions, cards, a
poll loop, `allowed_chats`) and reusing it would hand a second lane behaviour it never asked for.
The three steps are the process's word, the turn in the lane's session (`bot_session(channel)` — one
conversation per lane, keyed the way `[bots]` keys a bot's), and the text back.

`Plugins::run_tool` (`#2307`) runs one `[[tool]]` command through that same `run_command` and
`command_payload` outside a run, for `eclipse plugins test`: no model, no policy prompt, no
`ToolRegistry`, and the command's own exit code, stdout and stderr are returned raw. It is the
contract check `doctor`/`plugins list` cannot be, because they only read the manifest.

An argument is one element and never a command line to split: the desktop example built
`-window <name>` by splitting a string on spaces, so a window title containing one went out as two
arguments and a title beginning with `-write` arrived as an ImageMagick option. It passes the name as
a single argv element now, which is what the row above means (`#1298`).

Hooks: a `before_tool` hook that cannot run (spawn failure, timeout, no such file) yields
`Verdict::Deny`, i.e. fail closed. An `after_tool` hook that fails leaves the outcome
untouched (fail open for edits, since the tool already ran).

### Deliberately not there

No WASM, no embedded scripting language, no plugin registry, no signature checks — plugins are
trusted local files, and the mitigation is the allowlist, not a sandbox. `kind = "mcp"` was
rejected with a reason before M7 implemented it, which is why the manifest carried the shape; the
next section is what it turned into.

## MCP: tools from another process's protocol

An MCP server is a plugin whose tools are described at runtime instead of in a manifest, so it
reuses everything the plugin model already promises: a process, a policy per tool, the same
registry. `mcp.rs` is the client — `initialize`, `tools/list`, `tools/call`, and nothing else.

**The registry does not pay the sum of the starts** (`#1251`). Every enabled server is started on
its own scoped thread and the registry waits for the slowest of them, so a `docker exec` server and
an `npx -y` server no longer add their startup times together. Registration still happens in
declaration order — a name collision has to resolve the same way on every run — and the slot in the
per-process cache is a `OnceLock`, so a second caller waits for the first start rather than
beginning another one. `mcp list` is unchanged: it *asks* each server in turn, and its table is a
report, not the registry.

**The pane is painted before the registry exists** (`#1251`). `tui::boot_banner` writes the version,
the workspace and `starting mcp servers…` while the process is still an ordinary program, so a
terminal shows its first lines in milliseconds. The registry is built behind them, and
`Plugins::with_progress` names each server as it starts and each result as it settles — the same
sentence the Telegram lane already prints for a tool call.

**And it is painted on a cleared screen** (`#1488`). `#1251` moved the banner ahead of the registry
build, which left the startup clear stranded: it lived in `Terminal::enter`, whose parameter was
always false because its only caller passed `!booted` and `booted` was `true` at its only
construction — dead code behind a flag, and the banner started under whatever the shell had last
printed, reading as one document with it. The clear is now the first write of `boot_screen`, the
function `boot_banner` calls, so the order is structural rather than a convention: `start_clear()` is
`farewell::prefix(ClearOnExit::Screen)` — `2J` then `H`, the visible screen and the cursor, never
`3J`, because the scrollback is the reader's copy/paste history and the same reasoning decides both
ends of a session. `booted` and `Terminal::enter`'s flag are gone; the interactive start is one
ordered function and `the_clear_is_written_before_the_banner` asserts the order into a `Vec<u8>` sink,
so a later move of the banner above the clear fails a test instead of quietly returning to the bug.

**Why one entry per server.** The manifest has `[[tool]]`, one tool per block, and `[[mcp]]`, one
*server* per block, because a filesystem server lists fourteen tools and nobody wants fourteen
blocks that each have to agree on one command line. `kind = "mcp"` on a `[[tool]]` is refused with a
message pointing at `[[mcp]]`, which is what the old "not supported" message became.

**The handshake happens before the connection is published.** `Server::spawn` writes `initialize`,
waits for the answer, sends `notifications/initialized`, and only then hands the connection to the
mutexed slot `request` uses. The first draft did the handshake *through* `request` and deadlocked
on itself: `request` holds the state mutex and `ensure` runs inside it, and `std::sync::Mutex` is
not reentrant. Publishing after the handshake is also better behaviour — a server that cannot say
hello is one problem at startup, not a mystery on the first call.

**The `[[mcp]]` writer works on line ranges, not the parsed document** (`#352`). An entry is an
array-of-tables *block*, so `toml_set_value` (one key in one section) cannot reach it, and
re-rendering the file from the parsed config would delete every comment a person wrote — the exact
thing `toml_set_value` exists to avoid. So `config::mcp_add` / `mcp_remove` /
`mcp_set_disabled` / `mcp_update` find the block spans (header to the next header), edit only the one
they were asked about, and hand the result to the same guard `settings::set_in_text` uses:
`parse_text`, then read the entry back and refuse if it is not what was asked. `parse_text` runs
`${VAR}` interpolation with the loader's own `.env`-over-environment lookup (`#2054`) and then
every check `Config::load` runs (`#2040`) — the route table, memory, context, audio, generation,
tools, lsp and the bots — because a writer's proof that is weaker than the loader's is a proof that
saves a file the next start refuses.

**`mcp_update` diffs two renderings, not two forms** (`#517`). An edit is not a remove and an add:
that would re-format a hand-written entry and delete the comments inside it. The writer parses the
entry the file declares, hands it to the caller's `change` closure, renders *both* specs through
`render_mcp_entry`, and then compares them key by key — an unchanged key keeps the file's own line
byte for byte, a changed one is replaced in place, a key cleared to its default loses its line, and a
new key is inserted in the renderer's order above the block's first sub-table header (`#2052`) —
written after `[mcp.policies]`, TOML would read it as a key of that table, not of the entry. A
multi-line value (an `args = [` array written one item per line) is one group, found by bracket
depth, so it is replaced whole or not at all. A line that names no key — a comment, a blank, a
continuation — is never dropped. The caller's closure starts from the file's entry, which is what
keeps a key the form does not show (`disabled`, `env`, `policies`) from being cleared by a surface
that has no input for it.

**The dashboard's MCP pane is a second surface on these same writers** (`#352`). `GET /api/mcp`
lists through `mcp_report` — the very load `eclipse mcp list` performs, so a row on the page is
never a second implementation of "what is configured" — and every write (the add form, the edit form's
`PUT /api/mcp/:name`, the row's enable switch, the remove button) runs `config::mcp_add` /
`mcp_update` / `mcp_set_disabled` / `mcp_remove` inside
the `#399` config write lock, the same lock every other setting write takes. One writer per edit and
one lock per file: the pane cannot save what the CLI would refuse, and the two surfaces cannot
overwrite each other's in-flight edit or drift into two meanings of one row. `#1961` made the write
the same shape as `apply_setting`'s: the edited text is proved with `Config::load_with_text` — the
base plus the overlay when a profile is served — *before* `save_config_text`, so an edit the loader
refuses leaves the file as it was instead of returning a 500 over an unloadable config; and every
one of the four writes calls `reload_runtime` afterwards, so `st.agent()` and `st.bots()` serve the
servers the file now declares rather than the ones the process started with.

Two rules fall out of "a block is not a line", and both were wrong in the first cut, caught by tests
rather than by reading:

- **A block ends where the next one starts being described.** Blank lines and the comment directly
  above the next `[[mcp]]` belong to that next entry, not to this one. Without that, `disabled = true`
  landed under the neighbour's comment and a removal took the neighbour's note with it.
- **A comment directly above a header goes with that entry** when it is removed — stopping at the
  first blank line, which is where the *previous* entry's trailing note lives.

`mcp_report` does not start a `disabled` entry: describing a server is not a reason to run it, and a
server that would fail is a `failed` row that says nothing about the entry being switched off.

**A token is named, resolved and never printed** (`#516`, `#517`). `Spec::token` reads the variable
`token_env` names from the process environment first and from the config's `Dotenv.values` second —
the rule `doctor` and `auth::Credentials::resolve` use for every other credential — and
`Spec::token_source` is the same lookup reduced to the four words a row can carry (`none`, `env`,
`.env`, `unset`). The listing prints the word, `mcp test` prints the variable and the word, and the
token itself goes only to the `Authorization` header; no error message carries it.

**A dead server's pipe must not be able to kill the process.** The CLI sets `SIGPIPE` to `SIG_DFL` so
that `eclipse … | head` exits quietly; the consequence is that a write to a pipe whose reader is gone
is a *signal*. A server that exits before the handshake lands therefore killed the agent — and
`mcp list`, which starts every server it lists, made that the ordinary case rather than a corner.
`pthread_sigmask` does not fix it: a signal goes to any thread with it unblocked, and the reader
threads already exist. `Server::write_stdin` therefore switches the disposition to `SIG_IGN` for the
duration of each write (ignored signals are discarded, not queued, so nothing is delivered late) and
puts it back, under a lock so two writers cannot interleave the swap. Both handshake writes go through
it, not just `tools/call`.

**Two providers for one entry, and the config wins** (`#352`). `[[mcp]]` is a `mcp::Spec` wherever it
appears — a plugin manifest, or `config.toml` — and `Plugins::servers()` merges the two into one list
of `ServerRef`s (spec, base directory, owner, source) that `mcp_tools` and `mcp_report` both consume.
That is why there is exactly one place that knows how a server is started, and why `mcp list` cannot
describe a different set than the registry got.

Precedence is decided once, in `servers()`: a config entry whose name matches a manifest entry
*replaces* it, and the shadowed entry is a problem string naming the plugin. The rule is not
arbitrary — a config file is a decision about this machine and a manifest is what a plugin shipped —
and it is also the only workable one, since two servers with one name would collide on every tool
name and `override` would decide it by accident. A source filter that matches nothing stays legal
(`plugin:mcp:*` on a box with no server), but a *duplicate* is never silent.

`ToolSource::Config("mcp:<name>")` (label `config:mcp:<name>`) is the report side of the same fact:
`PluginTool` carries a `ToolSource` rather than a plugin name, so a row in `tools list` says which
file the server came from without a lookup. `config check` needed no change for the new section —
its schema is the loaded config serialised back to TOML, so a field is known the moment it exists.

`mcp::Server` keeps the `initialize` result (`handshake()`), captured at both transports' handshake
sites, because `mcp test` is asked to prove a server *works* and "it listed three tools" says nothing
about which protocol it speaks. `McpServerState` flattens that into protocol/server name/version, and
a server that will not start is a row with an `error` rather than a zero — the distinction the issue
was filed about.

**Two transports, and `Conn` is where they meet** (`#502`). `Conn` became an enum:
`Conn::Pipe(Pipe)` keeps the child, its stdin and the reader channel exactly as they were, and
`Conn::Http(Http)` holds a client, the URL, the token and — once the server issues one — the
`Mcp-Session-Id`. Everything above `Conn` is unchanged, which is the point: `list_tools`,
`call_tool` and the policy machinery never learn which transport they are on, and the stdio tests did
not move. `request` dispatches to `exchange_pipe` (which returns whether the exchange *poisoned* the
pipe, so the drop that kills the process stays in one place) or `exchange_http` (which has nothing to
poison — the next post just happens). `Spec::validate` is the single check on a `[[mcp]]` entry: an
HTTP entry that names `command`, or a stdio entry that names `url`, is refused at load with a message
naming both, because a half-ignored setting looks configured and is not.

**The async client is confined to one thread.** This module is synchronous because a pipe gives it
no choice, while `reqwest` is async. `Server::post` therefore hands the exchange to a thread that
builds a current-thread runtime, runs the request and sends the answer back over a channel; the
calling thread waits on it with the same `CANCEL_TICK` loop the pipe uses, so cancellation and
timeouts behave the same on both transports — which is what the issue asked for and what a
`block_on` inside a borrowed future could not have given without dragging `'static` bounds through
every call site. A 4xx/5xx is reported as **the status and the body**, not as a dead process: there
is no stderr to harvest and no pid to reap.

**Timeouts kill, because a read cannot be interrupted.** Std gives no read timeout on a pipe, so a
reader thread parses each line and forwards it over a channel, and a call is a `recv_timeout`
filtering on its id (notifications and stale answers share the pipe). On timeout the connection —
and with it the child, via `Drop for Conn` — is destroyed: one stuck request would otherwise leave
an answer nobody reads arriving in the middle of the next one. The next call starts a fresh server,
which is the whole of "crash restarts on next call"; there is no supervisor thread.

**Reading is capped, and the queue is bounded** (`#418`). `BufReader::lines()` grows a `Vec` to
whatever the writer sends, so a server that never sends a newline could take the machine's memory
before any limit was consulted; `read_line_capped` keeps at most `MAX_LINE` (8 MiB) of a line,
counts the rest, and reports the drop as `eclipse_unparsable` rather than leaving the caller to time
out. The channel between the reader and the request is a `sync_channel(LINE_QUEUE)`: a chatty server
blocks on its next write instead of queueing without limit.

**A server dies as a process group, not as a pid** (`#418`). `Cmd::process_group(0)` at spawn,
`pgroup::kill_now` in `Drop for Conn`: a server started through `npx` or `sh -c` is a *grandchild*,
it inherits the stdout pipe, and killing only the direct child left it running with the reader
thread blocked on that pipe for the life of the process.

**Blocking on purpose, called from `spawn_blocking`.** Registry construction is synchronous and
happens before any turn, so `Server::start` blocks; `Tool::call` is async and does not own an `Arc`
it can hand to a thread, so `McpTool` holds `Arc<Server>` and moves a clone into
`tokio::task::spawn_blocking`. One server, one call at a time: a stdio pipe cannot answer two
questions, so `[tools] concurrency` deliberately does not apply.

**One process per (plugin, server), cached in `Plugins`.** `tools()` runs twice in a CLI process —
once to print startup warnings, once inside `Agent::from_config` — and starting the server twice
would double its processes for nothing, so the started server and its tool list hang off an
`Arc<Mutex<BTreeMap<..>>>` on `Plugins`, which is cloned between those calls.

**Two knobs, one of them a decision about a process.** `[[mcp]] timeout_secs` says what one server
may take; `[plugins] mcp_timeout_secs` is the machine-wide ceiling for the servers that say
nothing, and `plugins::McpSettings::from_config` is where both are read, so the CLI, the dashboard
and a cron tick cannot disagree. `--no-mcp` becomes `Config::no_mcp` (a `#[serde(skip)]` field, set
once in `load_config`) and then `McpSettings(None)`: `mcp_tools` returns before the loop, so no
process is spawned and no problem is reported for a server that was never asked. The flag has to
be a field on the config rather than a parameter because `Agent::from_config` is the single door
every front end uses, and `cron` builds its own agent per job.

**Names collide like anything else.** The reference filesystem server offers `read_file` and
`write_file`; registering those over the built-ins would silently replace the agent's own file
tools. They are refused with a warning naming the tool and the fix (`prefix`, or `override = true`),
which is exactly what happens to a command tool claiming `shell`.

**OAuth: a credential, a verb, and four checks that are not ceremony** (`#803`, `#935`–`#950`).
`mcp_oauth.rs` is the whole flow — RFC 9728 discovery, RFC 8414 metadata, RFC 7591 registration, PKCE,
a loopback listener and the 0600 token file — and `eclipse mcp auth <name>` is the only entry point.
It is a verb and never a load-time or agent-reachable step: an agent that can silently obtain a grant
for a mailbox is a permission nobody granted. Discovery refuses three things instead of trusting the
document: an endpoint that is not `https` (loopback excepted, RFC 8414 §2), metadata whose `issuer` is
not the one it was fetched for (§3.3, the mix-up attack), and it carries `resource=<url>` on both the
authorization request and the exchange (RFC 8707) so the token is scoped to *this* server rather than
to everything the issuer serves. `TokenFile.resource` records that URL; `start_http` compares it with
the entry's `url` today, so editing `url` is a refusal that names both, not a silent send to a new
host. A credential file written before the key existed reads as unbound and is refused the same way.

The refresh is one POST per 401, made by the request that was refused, replaying exactly that request;
*any* 401 counts, because RFC 6750 §3 makes the `error` parameter optional and a gateway that answers
`WWW-Authenticate: Bearer` used to be told to re-mint a credential that was merely expired. Two calls
refused at once must not both spend the refresh token (single-use rotation makes the loser's write the
one that kills the credential), so a refresh takes an async mutex per token path plus a `flock` beside
the file, re-reads the file inside both, and takes the rotated pair when the access token it was given
is no longer the file's.

One helper answers "what is this credential" for every surface — `mcp list`, `Server::start`, `doctor`
— because a listing that says `unset` about a file that exists and will not parse is a wrong answer to
the question the person opened the listing to ask. The name a file is keyed by is a label, not a path
(`valid_token_name`, checked both in `Spec::validate` and where the path is built), and `auth = "oauth"`
is refused from a plugin manifest: the file is keyed by a name the manifest chooses, so a plugin named
after a configured server would be sent that server's token.

## Cancellation reach: what a dropped future actually stops

`Cancel` is cooperative — the loop checks it at boundaries — but "the run stopped" and "the work
stopped" are different claims, and this is where the second one is earned. Three kinds of work can
outlive the run that started them, and each needed its own answer.

**The model request.** `tokio::select!` drops the provider future, and dropping a hyper request
closes the socket; `cancel_reach.rs` proves it by holding a request open and watching the server read
end-of-file. That is the whole of what a client can do. A backend that ignores the hang-up and keeps
generating is not a defect this build can fix, and the docs say so rather than implying otherwise.

**The child process — and the drop-order bug that made it wrong.** A `setsid` grandchild leaves the
process group, so `kill(-pgid)` misses it. The parent link survives `setsid`, so the kill now walks
`/proc/*/stat` (the `ppid` column, parsed after the *last* `)` because `comm` may hold spaces) and
signals every descendant, before signalling the group. What broke first was subtler: `Running`
declares `child` before `guard`, fields drop in declaration order, and `child` is `kill_on_drop` — so
the parent was killed *before* the guard walked, the grandchild was reparented to init, and the walk
found nothing. The guard now sits above the child, with a comment saying why, and the test that
caught it is `a_cancelled_run_kills_a_grandchild_that_left_the_process_group`.

**Work started by a tool.** `delegate` used to call `child.run(...)`, which is non-cancellable, so a
cancelled parent left a subagent calling the model for minutes. `RunScope` now carries the run's
`Cancel` (a per-run fact, which is exactly what `RunScope` is) and the child gets
`run_cancellable`. `McpTool` takes the same flag through `call_scoped`: a call is a blocking pipe read
and cannot be interrupted, but the *wait* can — `request` ticks at [`CANCEL_TICK`] and, on cancel,
drops the connection, which kills the server and lets the next call start a fresh one.

The door the model's calls arrive through is the same door. `McpTool::call_output` built a fresh
`Cancel`, so `/stop` during an MCP call waited out the server's timeout — thirty seconds by default,
up to `[mcp] timeout_secs` — while the run had already stopped. It takes `scope.run.cancel` now, and a
cancelled call ends with the cancel rather than with the server's silence (`#1287`).

**Two smaller findings from the same work.** A server that dies before the handshake used to report
`could not send initialize: Broken pipe` with no reason, because the stderr reader had not been
scheduled yet; `stderr_tail_soon` waits up to 200 ms for the server's own complaint. And a
`recv_timeout` that fires is now only a timeout if the *deadline* passed — with a short tick for the
cancel check, an early tick must loop rather than be mistaken for the server's silence.

## Unknown config keys: a report, not a refusal

`[serde(deny_unknown_fields)]` on every config struct would catch a typo, and it is the wrong tool:
a profile overlay and a plugin's provider profile may legitimately carry a key a given build does
not know yet, and a hard failure on either makes an upgrade a lockout. So the check is a separate
read (`config/check.rs`, `eclipse config check`) and the load stays exactly as tolerant as it was.

**The schema is the config itself, serialised back.** `Config::unknown_keys(value)` takes the file
as written (a `toml::Value`), serialises the *loaded* `Config` back to TOML, and walks the two trees
together. A key the file sets and no struct field holds is dropped by that round trip, so the
difference *is* the answer — and a field added later needs no second list to be updated, which is the
whole reason for not writing one. The loaded config, not the default: a key the user set is present
in it, so `#[serde(skip_serializing_if)]` costs nothing for anything actually set.

**Two blind spots, both deliberate.** A field that serialises to nothing when unset (`fallback`,
`aux`, `delegate`, `route`) is invisible to the round trip even when the file writes it empty, so
`KNOWN_WHEN_EMPTY` names those four by table. And `[hooks.<name>]` is a `flatten` map whose keys are
hook names: `hooks::validate` already names the field that is wrong inside one, and a second opinion
from a generic walker would only disagree with it.

**Hints come from a JSON round trip.** `serde_json` keeps a `None` field as `null` instead of
dropping it, so the index of "which table really reads `api_key`" is complete even in a config that
sets no key at all. TOML still decides the walk, because TOML is what the file is written in; JSON
only answers "is this key read anywhere else", which is the difference between `[web] api_key — nothing
reads it` and the M1 accident's actual fix.

**Arrays line up by index.** A key nobody reads is dropped from the entry it was written in, not from
the array, so `[[provider.route]]` entries stay aligned and the report can say "entry 2". When the
lengths disagree the array is skipped rather than misread — a route that failed to deserialize has
already stopped the load with its own message.

**Why `unknown_keys_in_file` exists separately.** The CLI needs to check the overlay too, and the
overlay is not what `Config` merged into; reading it again as TOML is the only way to blame the right
file. Type errors are not this check's business: a config whose types are wrong never reaches it,
because the load that produced the shape would have failed first.

## Profiles

A profile is a named overlay plus its own state. `Config::load_with_profile(explicit,
profile, env)`:

1. resolves the name: argument, else `ECLIPSE_PROFILE`, and validates it
   (`[A-Za-z0-9_-]{1,64}`, since it becomes a directory name);
2. reads the base config file (explicit path, default path, or built-in defaults) as a
   `toml::Value`;
3. deep-merges `<config dir>/profiles/<name>/config.toml` over it with `merge_toml`
   (tables merge key by key, **arrays and scalars replace**);
4. deserialises once, records `cfg.profile`, and applies the environment overrides last.

Paths:

| | default profile | named profile |
|---|---|---|
| state dir | `<state>` | `<home>/profiles/<name>/state` |
| sessions | `<state>/sessions` | `<home>/profiles/<name>/state/sessions` |
| REPL history | `<state>/history` | `<home>/profiles/<name>/state/history` |
| plugin dirs | shared | profile's own, then shared |
| scripts | `<config>/scripts` | `<config>/profiles/<name>/scripts` (no fallback) |
| config | base file | base file + overlay |

`default` is special only in that its state stays in the plain state directory: an existing
install keeps its sessions when profiles are introduced. `[sessions] dir`, when set, still
wins over both, and `sessions.dir` is not profile-aware (an explicit path is explicit).
`Config::profile` is `#[serde(skip)]`, so it never appears in `config show` output — the CLI
prints `# profile: <name>` as a comment instead.

## A third approval mode: the aux route decides (#340)

The gate had two settings and neither read the call. `smart` (`[cli] approval`) puts an `ask`-policy
call to the aux route before a person sees a card, and maps three answers onto the three-valued
`Decision` that was already there:

| judge | `Decision` | what happens |
|---|---|---|
| `allow` | `Allow` | the call runs, no card |
| `deny: <reason>` | `Deny(reason)` | refused, and the sentence is the tool result the model reads |
| `escalate`, anything else, a timeout, a dead route, an unparsable body | the front's own gate | the call is a card, exactly as in `ask` |

Decisions the shape is built around:

- **The failure path is the feature.** Every doubt escalates. The only text that produces `Allow` is
  a line that *is* `allow` — the word, a full stop if it likes one, nothing else. The prompt gives
  `deny` and `escalate` a reason after a colon and gives `allow` none, so anything after the word is
  a judge that did not answer the question: `allowed: false`, `allow: but it deletes the repo`,
  `allow-list check failed — deny`, `{"allow": true}`, `sure, go ahead` and an empty answer all
  escalate. Reading the allow arm by its first word let a refusal in prose open the gate (`#551`).
  `FAILURES_BEFORE_QUIET` (3, per run) stops the judge being consulted after that
  many *failures* — an explicit `escalate` is a working judge and is not counted — so a route that
  is down costs three timeouts and then ordinary prompts, not one timeout per call.
- **It can narrow nothing and widen nothing.** `crate::judge::Judge` wraps the front's approver and
  is only reached from `ToolRegistry::dispatch_scoped`, which already required `ask` + 
  `needs_approval`. A `deny` policy never reaches it: a judge that can override the registry turns
  the registry into advice.
- **A consequential call is never the judge's to refuse (`#825`).** `deny` is terminal — nobody is
  asked and the call does not run — so the prompt reserves it for what needs no person: a call that
  is dishonest, or clearly outside the ask. Anything that deletes, overwrites or discards work,
  sends data off the machine, touches credentials, spends money or changes the system outside the
  working directory is `escalate`, and so is a call whose effect the judge cannot read. Both
  answers used to name a destructive call, and the live route split that class both ways:
  `rmdir <dir>` escalated while `rm -rf <dir>` was denied, three times out of three.
- **The page a refusal must rest on (`#1112`, `#1271`, `#1603`).** `Pending::facts` is filled by the
  tool: a file tool reports its own `path`, `shell` reports the paths its command carries
  (`tools::path_facts_from_text` — prose, because a command's targets are words), and
  `execute_code` reports the paths in its **string literals** (`tools::path_facts_from_literals` →
  `judge::literal_paths`). The prose scanner run over a program reads every call expression and
  every comment as a place on disk — `re.S`, `m.group(1`, and `//` as a directory outside every read
  root — and the judge ruled on that page: it escalated a file that existed, then refused it. A
  `deny` that contradicts the page (`contradicts_facts`) or that claims scope while naming no path
  (`claims_scope_against_the_page`) is downgraded to `escalate`; both can only turn a refusal into a
  question, never into permission.
- **A program that declares its interpreter inside itself (`#1603`).** `language` is a field of the
  call, not a line of the program. `tools_exec::inline_language` reads a leading `language: <name>`,
  and `call_scoped` refuses with the field to pass, instead of running python under `sh` and
  answering `import: not found` — a message about the wrong language.
- **A refusal follows the effect, and an answer spends it (`#1271`, `#1603`).** `Judge::refused` keeps,
  per denial, the paths the call would *write* (`judge::write_paths`: a write tool's `path`, a shell
  command's targets, and nothing for a program, which is caught by its bytes instead) plus the body
  it would have written. `follows_a_refusal` matches a later write to that path or that text, and
  the card names the path. It used to keep every path the call named, so a denied program that only
  *read* a file put the file under taint for the rest of the turn, and `same_path` compared two
  slash-only words as the empty path — twelve cards in one turn, every one of them about `//`. The
  entry is dropped when the person answers `Allow` to the card it raised (`forget_refusal`): the
  promise was "cannot run *without a card*", and the card has been answered.
- **A standing yes is asked above the judge (`#1607`).** `Approver::allowed(tool)` is the person's
  own middle answer — `Allow <tool> for this run` on the dashboard, `for this session` in the
  terminal, the same words in a Telegram chat. `Judge::answer` reads it first and answers `Allow`
  with `Decider::User`: the judge is wrapped *around* the gate that would ask, so checking the
  allowance inside `decide` (where the terminal and the chat kept it) meant the judge was consulted
  first and could deny a tool the person had already allowed. Each front owns its set and only its
  set: `Approvals.allowed` keyed by run id and dropped in `RunScope::drop` (the dashboard),
  `SessionAllows` in `approve.rs` (the interface), `chat_granted` keyed by bot and chat (Telegram).
  None of them is a config key, and a `deny` policy never reaches an approver at all.
- **It is installed per run, and only where a card can appear (`#826`).**
  `Agent::run_checked` wraps the caller's approver when `judge_approvals` is set — because the
  context the judge needs, the user's ask, is a run's, and because every front (REPL, interface,
  dashboard, gateway, a loop tick) then gets the same behaviour with an escalate landing on that
  front's own card. The gate has to be one that can ask: `Approver::can_ask` is `false` for
  `AllowAll` and `DenyAll`, so a cron tick (which runs with `AllowAll`) spends no verdict on a call
  that was already approved, and a judge can no longer overturn a gate that refuses everything.
- **The refusal names its decider (`#825`).** `Approver::answer` returns the `Decision` *and* a
  `Decider` (`user` / `judge` / `policy`), and `approvals::declined` builds the one sentence the
  model reads — `the judge declined to run …`. It used to be ``the user declined …`` for every
  denial, so a judged refusal reached the transcript as the person's and the model repeated it.
  A timer is `policy`: "an approval rule declined" is a different fact from "you did". An escalate
  also carries the judge's sentence onto the card, since that sentence is why a person is being
  asked.
- **A card has a ceiling (`#825`).** `[cli] approval_timeout_secs` (120 by default, `0` waits
  forever) is carried on the `Agent` and read by every surface that draws a card — the interface's
  modal and the dashboard's, which used to hold its own 120 s `const`. A lapse is
  `Answered::timed_out()`: a `Deny` whose decider is `policy`. The plain terminal prompt is the one
  exception: its reader *is* the person, and abandoning a blocked `read_line` would eat the next
  line they type.

- **The judge sees the call, not the session.** Tool name, arguments (bounded), the summary the
  person would have seen, and the ask (bounded). A judge fed the transcript is a second model
  billing for context and a new place private content goes.
- **It is on screen.** `approvals: judged` on the CLI's status row next to `approvals: auto`, and a
  `judged` word beside `yolo` in the dashboard, read from the config per page — the same rule
  `/yolo` follows (#285).
- **Who decided is recorded.** `approvals.by` (`user` / `judge` / `policy`, added by the guarded
  `ALTER TABLE`) names the decider on a waiting row; `approval_log` is append-only and keeps every
  ruling after the waiting row is deleted — the rows are transient by design (`clear_call`), so the
  log is the only place the question has an answer, and the answer and its log row are one
  transaction so a ruling cannot exist in one without the other.
- **Every answer is a row, whoever gave it** (`#831`). A card answered in a live run never reaches
  `approvals::decide_pending` — that path belongs to durable approvals — so nothing wrote the
  person's decision down, and an escalated call left no trace at all: its verdict was a `Defer`,
  which `Decision::store()` deliberately maps to nothing. `run_checked` now wraps whatever gate the
  front passed in a `Logging` approver, *inside* the judge, which writes every answer whose decider
  is not the judge; the judge keeps writing its own allow, its deny, and its hand-off, the last as
  `escalate: <why>` through `store_ruling`. An escalation is therefore two rows — the judge's
  hand-off, then the person's decision — and `Decision::parse` reads `escalate:` back as `Defer`,
  which is what the gate's answer was at the moment it was written. `AllowAll` and `DenyAll` answer
  as `policy`: `--yes` and a cron tick are rules, and the sentence a refusal produces says so
  instead of putting words in a person's mouth. A deferral is not logged twice: the waiting row is
  the loop's, and the decision is written when `eclipse approve` answers it.
- **A judge that escalates everything is visible (`#1310`).** `FAILURES_BEFORE_QUIET` counts
  answers in the wrong *form*, so a well-formed `escalate` for every call was never quieted and
  nothing said a turn cost a card per call. Two read-outs over data that already exists:
  `judge::Tally` (per run, shared with the agent) counts `asked` / `escalated` / `allowed`, and
  `Agent::run_checked` emits **one** `AgentEvent::Delta` after a successful run when every gated
  call escalated and there were at least `ESCALATIONS_BEFORE_A_SENTENCE` (3) of them. Delta and not
  a sentence on `RunResult.reply`: `ui::Printer` drops the settled `Message` once `streamed` is
  true, so a late reply sentence reaches nobody — the same rule the verify gate follows.
  `doctor`'s `check_judge` reads `SessionStore::approval_log` across the newest
  `JUDGE_WINDOW_SESSIONS` (20) sessions by `updated_ms` and warns when the judge has at least
  `JUDGE_RULINGS_BEFORE_WARNING` (3) rulings and no `allow` among them. **It reads the log rather
  than sampling the route** because `check` makes no network call: asking the route a question
  nobody asked for is a second model bill and a second place private content goes, and it would
  answer a hypothetical where the log answers what the route did to this person. `SessionStore::list`
  sorts pinned sessions first, so the row re-sorts by activity — a pinned session from last month
  is not the newest evidence about a route.

## One route per housekeeping job (#799)

`[provider] approver`, `title` and `judge` are three flat `Option<String>` keys on
`ProviderConfig`, next to `aux` — flat rather than a `[provider.roles]` table because the settings
catalogue is derived from the struct, and a nested table is excluded from it by design.

- **Resolution is `own → aux → the run's route`**, done once in `Config::chain`, which returns
  `Chain { approver, title, judge }` as `Option<NamedRoute>` beside `aux` and `delegate`. A pin
  collapses all five onto the pinned route, for the reason the pin exists: this run's text may not
  go anywhere else.
- **Each role gets its own provider**, built from its own route config by the same `role_route`
  closure the aux provider uses — so a role's `reasoning_effort`, `timeout_secs`, `max_retries`
  and usage counter are its route's (`#799`, `#830`, `#558`).
- **`Agent::approver_provider` / `title_provider` / `judge_provider`** answer with the role's
  provider, else `aux`. A hand-built agent has no role routes and behaves exactly as before.
- **The call sites are the five jobs the issue named**: `Judge::new` (approvals) reads the approver,
  `upgrade_title` and the spawned task read the title route, and the compaction judgement,
  `goal_after_turn` and `until_reached` read the judge route.
- **`[provider] aux` is not dead**: it is the fallback for all three and the compaction summary's
  own route. `Config::aux_is_shadowed` reports the one case where nothing falls back to it (all
  three keys set), and `config check` prints that note in text and in `--json`.
- **A route may not carry any of them** — `validate_routes` refuses `fallback`, `aux`, `approver`,
  `title`, `judge`, `delegate` and `route` inside a `[[provider.route]]`, because a role inside a
  route is a role per attempt rather than a decision.
- Shape v6: `CONFIG_VERSION`, `starter-v6.keys`, and the three keys are in `ABSENT_BY_DEFAULT`
  (written commented in the starter), `KNOWN_WHEN_EMPTY` and the settings catalogue's `about`.

## The loaders' report (#505)

Every manifest, skill and context warning this build produced went to stderr and nowhere else: the
CLI printed it at startup, `doctor` could show it, and a person using the dashboard saw none of it —
not a broken skill, not a manifest that failed to parse, not an over-budget skills index (`#350`
assumed a surface that did not exist).

`problems::collect(cfg, env)` is that surface's answer, and it is deliberately a *collection* rather
than a second implementation: the plugin problems are the ones `plugins::load` produced, the broken
skills are the ones `skills::discover` marked (with their own reasons), the context notes are
`context_files`' own. A problem no loader produced cannot appear.

- **It is a re-read, not a cache.** The loaders are file walks with no process spawning, so `GET
  /api/problems` runs them per call — which is what makes a fixed skill disappear without a restart.
- **`checked` is part of the answer.** "Nothing to fix" over zero directories is a different
  statement from "nothing to fix" over four, so the report also lists the plugin directories and
  skills roots it searched and the things that loaded. An empty list is then visibly a search that
  found nothing.
- **A config that did not load is its own field.** It is the loudest problem of all and it is not
  the loaders': it stopped them running. The endpoint answers with it rather than 500-ing, and the
  pane puts that line above the table.
- **The pane** (`#problemspane`) is a plain table — from, what, where — with the count on the
  sidebar button so a broken skill is visible without opening anything, and a refresh button. It is
  behind the same login as every other route.

## A picture keeps both its facts (#499)

A picture rides in every later request of the session, so a 2 MiB ceiling on what goes on the wire
([`message::MAX_PICTURE_BYTES`]) is right. Applying that ceiling to the *file someone attached* was
not: an 18 MB photo could not enter the conversation at all. The two facts — a small payload and
the original file — do not conflict, so both are kept.

- **Attach** accepts up to 32 MiB ([`message::MAX_UPLOAD_BYTES`]); the wire limit is applied to what
  is *sent*, not to what is *accepted*.
- **The store** (`attachments::Store`) writes the upload byte-for-byte under
  `<workspace>/attachments/<session>/<sha256[:16]>-<name>.<ext>`: mode 0600 in a 0700 directory, the
  hash in the name so a re-sent file costs a touch and two sessions' copies stay distinct. The
  original is never modified — the test compares the stored bytes with the upload. `keep_file`
  (`#1349`) is the same write without the picture half: no size probe, no working copy, and the
  extension taken from the name or, when it has none, from the type — `.bin` when the type is one
  this build cannot name, because a wrong extension is worse than a dull one.
- **The working copy** is derived beside it (`…-2048.png`) when the upload is over
  [`attachments::COPY_TARGET_BYTES`] (1.5 MiB, so the base64 has headroom). Shrunk to a 2048 px
  longest edge and then by quality, because resolution is what a model reads; PNG stays PNG
  (re-encoding a screenshot as JPEG rings around text, which is what the model was asked about) and
  JPEG stays JPEG at q88. Under the target there is one file and no second one: the original *is*
  the working copy (`Stored::resized == false`), which is the screenshot case.
- **Where the folder is**: `[attachments] dir`, else `<workspace>/attachments` (`#1349`). It used to
  be `<state_dir>/attachments`, which nothing but the agent could reach: the file pane, the terminal
  and every file tool refused it, so a person could attach a PDF and then not open, download,
  replace or even see it. The default is now the folder the workspace pane lists.
  `Config::store_root` is the one place the base is decided — `[tools] workspace_root`, else
  `<home>/workspace` — and a relative `dir` is joined to it (`#1360`). `#1338`'s rule was that a
  relative path must never follow the process's cwd, because the gateway starts in `$HOME` and a
  shell starts wherever the person stood; it anchored the path at the Eclipse home, which was right
  while the store lived under `state/` and wrong the moment it moved into the workspace.
  `Store::ensure_root` creates the folder before the first attachment and writes a `.gitignore`
  holding `*` beside the session directories, so a project's `git status` does not list the store;
  `config::ensure_layout` plants `workspace/attachments`, and no longer `state/attachments`.
- **Where the shrink comes from**: `magick`/`convert`, else `python3` with Pillow, else `ffmpeg`,
  probed once per `Store` and named in the refusal when none is installed. A missing helper never
  loses the original — the file is already on disk by the time the copy is attempted.
- **Settling happens in `run_checked`**, before the user message is stored, so the stored turn
  carries the copy and the *history* is small too — this is the point of doing it there rather than
  at request time. Every front comes through there, the dashboard included: `POST /api/chat` builds
  its pictures with `ImagePart::from_data_url` and hands them to the run as `RunOptions::images`, so
  a dashboard attach is settled by the same call as a CLI or gateway one. A picture *under* the
  target is settled there too (`#1338`): `keep` writes it, the turn carries the line naming its
  path, and the base64 in the session store is a copy of a file that exists rather than the only
  copy of a picture the transcript says is on disk. What the store never does is accept a file
  over `MAX_UPLOAD_BYTES` (32 MiB); the wire limit is applied to what is sent.
- **The message says both facts**: one line naming the copy as a copy, the original's path, its
  size in bytes and its pixel dimensions, so `read_file` or `shell` can reach the real thing.
- **The budget** (`[attachments] max_total_bytes`, 2 GiB) is least-recently-used across sessions:
  prune the oldest files first, and only refuse the attach when pruning cannot free enough — with a
  sentence that names the budget. `sessions delete` removes the session's directory.

## `/goal`: a standing goal, judged after every turn (#172)

A loop re-sends a prompt on a clock; a goal is a sentence about what the work is *for*, and after
every turn a small model reads the turn and answers one of three words. Nothing else about the
agent changes, and nothing about it lives in the runtime's loop: **the goal is a row**, and
`run_checked` reads it at the end of a turn.

- `goals` (one row per session, `PRIMARY KEY session_id` with `ON DELETE CASCADE`) holds the text,
  the optional gate, the budget and the turns used, the state (`active` / `paused` / `done` /
  `blocked` / `stopped`), the last note and a `garbage` flag. `goal_turns` holds one row per
  judgement — turn number, verdict, the judge's own line, when. Setting a goal writes its session
  row and the goal in one transaction, and clearing it deletes the goal and its judgements in one,
  so a goal cannot appear with no session behind it and a cleared goal cannot leave its judgements
  to be inherited by the next one.
- **The judgement happens in the runtime**, at the end of `run_checked`, so the CLI, the interface
  and the gateway cannot disagree: one aux call per judged turn, carrying the goal's sentence and
  the reply (redacted, head and tail of it bounded) — not the transcript.
- **`done` is checked against the gate**, when the goal has one: the command runs through the same
  `shell` tool the run has — same policy, same sandbox, and the run's own approver, so a gate that
  would destroy something asks whoever is driving the front and is refused where nobody can be
  asked (`#1058`) — and a non-zero exit turns the verdict back into `continue`, with a note saying
  so. A gate is a command, not an opinion.
- **Garbage is continue once, then a stop** — never "done". A judge that answers what it likes
  costs one turn and then `blocked`s the goal, which is the safe direction for an unattended loop.
- **The budget ends it out loud**: the last allowed turn writes `budget ran out after N turn(s)`.
- **The continuation is the front's**: `Agent::goal_continuation` answers "does this session owe a
  turn", and the front submits it through its own run entry — `submit` in the interface, the turn
  boundary in `--plain`, and the gateway's sweeper in the dashboard, which therefore carries a goal
  with the tab closed. Pausing or clearing writes a row, so the next read in any process stops.

## `/loop`: one record, and whoever is driving it (#173)

Cron and `/loop` are the same parser and opposite ownership. A cron job is its own session on the
systemd timer; a loop is *this* session, so every tick's request carries what the last one produced
— same session id, same store, and history costs nothing. `loops::parse` reuses `cron::Schedule`
for the grammar and adds one form people actually type: a bare interval (`2m`, `90s`, `1h`),
which is `every 2m` through the same parser, so the one-minute floor and the overflow refusal are
cron's own sentences.

**The state is a file per session**: `<root>/state/loops/<session>.json`, `State` with the prompt,
the interval as `Schedule::describe()` words (re-parsed on load, so the file cannot hold an
interval the parser would refuse), `times`/`until`, `fired`/`skipped`, `next_due_ms` and the owner
(`Cli` or `Gateway` plus a pid). One loop per session: two timers into one conversation is a race
with a nicer name, and `manage` refuses the second with the readout of the first.

**Who owns the timer is a fact about the process**, and each front answers it differently:

| Front | Timer | Consequence |
|---|---|---|
| full-screen interface | `UiEvent::Tick`, every tenth tick (≈1 s), only when nothing is running | keeps ticking while nobody types |
| dashboard | `loops_gateway::spawn` — a sweeper with the server, 5 s poll, one task per tick | keeps ticking with the tab closed |
| plain REPL (`--plain`) | a look at the top of each turn | ticks between turns, never mid-typing: the line editor owns the keyboard, and a tick printed over a half-typed line is worse than one that waits |

A loop whose process exits simply stops. `State::owner_alive` (`kill(pid, 0)`) is what makes the
readout say so instead of counting down to a tick nobody will send.

**A tick that lands on a busy session is dropped, not queued.** The test is the run's own lock:
`SessionStore::is_busy` is one `flock` attempt with no wait, and `run_checked` takes the same file
lock for the length of a turn. So a tick that cannot take it has landed on a running turn — the
record gets `skipped` and the next tick still fires on schedule, counted from this one rather than
from the one before, so a long run does not owe a backlog. `--times` counts ticks that ran, not
ticks that were dropped.

**A tick that could not start is a failed tick, and on a one-shot it is the last one.** The record
is written as `Outcome::Failed` — counted towards `MAX_CONSECUTIVE_FAILURES` and re-armed — except
on a `Schedule::Once`, which has no next moment to be armed for: re-armed it would sit `Running` at
the past `Once` instant and be re-fired every five seconds until three failures ended it. So the
one-shot is ended with the reason in `note` instead (`#2150`). A turn that *ran* on a one-shot whose
record then failed to write is ended the same way (`#1684`).

**`--until` is one yes/no call on the aux route** (`Agent::until_reached`), made after the tick's
record is saved and asked in `loops::until_prompt`'s words. Three answers, not two: `yes`,
`no`, and *unreadable* — which keeps the loop going and is recorded, because ending a loop on a
model's rambling is the failure this mode must not have. The reply is redacted before it leaves.

**A tick in the dashboard has nobody listening to its stream**, so it runs with a sink that drops
its events (the turn lands in the store; the page shows it on the next load) and under
`Unattended`, which refuses every call that would have needed a card. Allowing would turn a
scheduled prompt into unattended consent to run anything the model chose; parking would hold the
run open until the server stopped.

## One command table

`eclipse-core/src/commands.rs` holds `COMMANDS`: name, aliases, argument hint, one line of help, and which
interface (`fronts: &[Front]`, where `Front` is `Repl | Tui | Web`) has the command. Before it, the
set lived in the REPL's `match`, the TUI's `match` and two hand-written `/help` strings, and had
already drifted (four commands in one help text, seven in the other). Now `/help`, Tab completion,
the TUI menu and the parser's idea of what exists all read the table.

**It lives in `eclipse-core`, not in a front end (#254).** There are three front ends now, and the
dashboard parses the same lines the terminal does; a table the server cannot read is a table the
browser has to copy, and this repository has already paid for that lesson once. `eclipse-cli` and
`eclipse-web` both `use eclipse_core::commands`.

**`fronts` is a list, not a `Both`.** With two fronts, `Front::Both` meant "everything". With three
it would have meant "not the web" — a reading nobody would guess and a bug waiting for the fourth
front. `&[Tui, Repl, Web]` says what it means, and the order is widest-first because it is only ever
read by `unavailable_in`'s sentence: `/bg` from the dashboard is "only in the full-screen interface
and the plain REPL (run eclipse without --plain)", naming both places rather than picking one.

`parse(line, front)` is the parser both interfaces call first: it resolves the word through
`lookup` and returns `Run(command, args)`, `Elsewhere(command)` (a real command this interface
does not have: `/cancel` from the REPL is "only in the full-screen interface" rather than
"unknown"), or
`Unknown`. A command given text it takes no argument for is `Unknown`, as it was before.

**Why dispatch stays a `match` and is not a table of closures.** The handlers need different
things: the REPL prints and mutates one `Option<String>`; the TUI posts notes into `App` and
returns a `Command` for its loop to act on, because opening a picker or calling the endpoint is
I/O the key handler must not do. A closure table needs one context type that fits both, and that
type would be the thing that drifts. So each front end keeps a `match` on the *canonical* name
(aliases are resolved by `lookup` first), and a test holds it to the table instead:

- *every command the table gives a front end is handled there* — iterate `COMMANDS`, dispatch each
  name and alias, assert the result is not "unknown" (and, for a command the other interface
  owns, that it is refused with "only in");
- *the dispatch runs nothing the table does not list* — dispatch near-misses (`/ne`, `/news`,
  `/NEW`, `/new now`, `/`, a bare word) and assert each is refused. Because `parse` gates
  the `match`, an arm for a word that is not in the table is unreachable rather than active; the
  test cannot see a dead arm, which is harmless: it can never run.

Adding a command is therefore one row in `COMMANDS` and one arm in each front end that claims it;
forgetting the arm fails the first test.

**Availability.** `/clear`, `/resume` (`/sessions`) and `/model` are terminal verbs: `/clear` and
`/resume` are `[Tui]` (the plain REPL has no screen to clear and no stored-session list to open),
`/model` is `[Tui, Web]` because the dashboard has the picker, and plain-text versions of the other
two are a separate change. `matching`, `complete` and `help` filter by front, so each interface
lists, offers and completes only what it has.

### The two verbs that replace their own process

`/restart` and `/upgrade` (`#1612`, `#1613`) are the only commands whose work kills the process that
would answer them, and that fact decides their whole shape. Four pieces, each with one owner:

- **`eclipse_core::maintenance`** holds the shared part: `Verb`, the cost line, `session_dirs` /
  `live_runs` (the `#376` walk, moved here so `/restart`'s count and `eclipse upgrade`'s guard cannot
  disagree), the unit name and argv, the marker, and `queue`. One entry point, called by all four
  fronts.
- **The marker, `<state>/maintenance.last`**, is written by whichever binary is *about to restart the
  gateway* — `gateway_cli::restart` and `upgrade::after_the_binaries`, both through
  `note_before_restart`, which reads the verb, front, chat and bot from the environment the unit
  carries (`ECLIPSE_MAINTENANCE_*`). The unit runs an existing command (`eclipse gateway restart`,
  `eclipse upgrade --wait-for-idle 300`), so no new flag is needed for the common case, and a person
  typing the same command leaves no verb in the environment and gets no message in a chat.
  `take_marker` is the reader: it always removes the file, and returns `Some` only while the version
  matches the running build and the age is inside `MAX_AGE_SECS` (600). A marker from another build
  is what would announce a version this gateway is not running. `upgrade::after_the_binaries` writes
  it only once `is-active` says the unit is up and immediately before the restart, and takes it back
  with `clear_maintenance` if the restart fails: a marker for a restart that never happened would be
  announced by the next start inside the ten-minute window (`#2083`).
- **The detach**: `systemd-run --user --unit=eclipse-<verb>-<short> --collect -- <bin> …`. `setsid`
  and `nohup` do not escape a cgroup kill, and the gateway is a user unit, so a child of it dies
  with the unit it is supposed to replace. There is no fallback: a box with no `systemd-run` or no
  user manager gets a sentence, because a `--system` unit needs root and is the owner's decision.
  `queue` writes `maintenance.pending` before the spawn and removes it if the spawn fails, so a
  request that never became a unit does not look queued; `queued_already` refuses a second request
  while that unit is `active`/`activating` (one unit, one version). The marker is written whole to a
  unique temporary name and hard-linked into place, and the reader drops one that parses as
  nothing: a crash or a full disk mid-write used to leave a file that blocked every later
  `/restart` and `/upgrade` until it was deleted by hand (`#1937`).
- **The environment rides the argv, never the spawn** (`#1829`): `systemd-run` builds a transient
  unit's environment from the *manager*, so `Command::env` on the `systemd-run` process reaches
  nothing. `detach_argv` therefore emits one `--setenv=NAME=VALUE` per pair `detach_env` returns —
  the verb, the front, the state directory and, when there is one, the chat and the bot. Put them
  after `--` and they are arguments to the binary instead. This is worth its own paragraph because
  the failure was silent and total: the detached binary found no verb, wrote no marker, and the
  chat that asked for a `/restart` or an `/upgrade` never got the line it was promised — while every
  unit test of `note_before_restart` stayed green, because they fill in the environment themselves
  and the handover to systemd is the seam no test crossed.
- **The ordering**, which is the feature. Nothing queues while a person is being asked:
  - *Dashboard*: `verb::serve` mints a token and returns it in the `notice` frame
    (`{"confirm": {"token", "verb"}}`). Only `POST /api/maintenance/:token` queues, and it spends the
    token first, so the request that asks can never act and a card cannot be pressed twice.
  - *Telegram*: the card is `CardKind::Maintenance`, the press is the consent, and the queue rides
    `Pressed::after` — a future `serve_press` awaits *after* `editMessageText`, never before it.
    This is not the maintenance card's own rule but the lane's (`#1770`): every card's side effect
    — a gate's answer, a model switch, a filing — is `after` work, and `deliver_press` runs it only
    when the message took the sentence reporting it. A card is a claim about what happened, and a
    claim that outlives the thing it describes is worse than no card: it invites a second press.
  - *Terminals*: the typed line is the consent and the process doing the asking is not the one being
    replaced, so the answer cannot be lost; the TUI hands both verbs to `spawn_report` (a
    `systemd-run` fork, or `upgrade --check` over the network) rather than blocking the loop.

`eclipse upgrade` gained one flag for this: `--wait-for-idle <secs>`. The ordinary guard
(`no_run_in_progress`) refuses on the first live lock, which is right for a person at a prompt and
wrong inside a detached unit where the refusal reaches nobody. The detached upgrade waits instead —
bounded, and it never overrides a lock: the lock is what keeps a session from being written by two
processes. Both channels make that dispatch: `upgrade::run` on the source channel and
`release::wait_or_refuse` on the release channel, at the pre-fetch check *and* the re-check before the
swap — a release-channel `/upgrade` used to bail on the first held session while the source channel
waited (`#2050`).

The "back" line is `eclipse_gateway::telegram::announce_maintenance`, called once on startup: it
spends the marker, and only a marker whose front is `telegram` (with a bot and chat) produces a
message. The dashboard needs no line — the page notices the dropped stream, paints
`the gateway is restarting`, polls `/healthz` and reconnects itself, which is also why the page keeps
`gatewayRestarting` so the end of the dead stream does not wipe the line that explains the wait.

**The dashboard parses the same lines (`#254`).** `chat()` runs `parse(&message, Front::Web)` before
the agent sees anything, and `eclipse-web/src/verb.rs` answers what the table serves. Three
outcomes, each of them the table's own:

- `Run` — executed, and the answer is one `notice` on the same SSE stream a turn uses, followed by
  `done`, so the page has one transport and the composer returns to idle by the path it already
  has. No run is started: no session lock, no chat slot, no tokens, nothing written to the store.
  The page defers the echo of a `/` line until that answer arrives, so a refused command is not
  drawn as a question the model was asked.
- `Elsewhere` — a real verb this surface does not have, refused with `unavailable_in`'s sentence.
  `/bg` used to be a hardcoded refusal inside `chat()`; it is this arm now, which is why it says
  "the full-screen interface and the plain REPL" rather than something invented for the browser.
- `Unknown` — a line starting with `/` is refused with `unknown command; try /help`, the terminal's
  sentence, because the two surfaces answering differently about the same keystroke was the split
  this closes. Anything else is a prompt, exactly as before.

`/yolo` **is** served here (`#285`), and only because the page can now show it: `Yolo`'s promise is
approvals off *visibly*, and the stats row carries a `YOLO` chip in the alert colour with the
sentence as its tooltip, drawn from the server's state rather than the tab's. The verb declares
`Front::Web` in the same table the terminal reads, so its row and its help sentence cannot drift
from the terminal's.

**The menu is the table, served (`#282`).** `GET /api/commands` answers `COMMANDS` filtered to
`Front::Web`, in table order. The page fetches it once, keeps it, and filters by prefix as the word
is typed — so a verb added to the table appears in the menu, a verb that stops being served here
disappears, and the page spells no command name of its own (a test asserts the absence). `label` is
the table's spelling, so `/set <key> <value>` shows its shape; completing a row puts `name` in the
line plus a space when the command takes an argument, because the placeholders are help rather than
syntax to type. `↑`/`↓` walk, `Tab` or `Enter` completes, `Escape` closes and leaves the line alone —
a `/` line is also a legitimate prompt — and a word nothing matches says so on screen instead of
vanishing, because the server is still going to answer it.

**Settings is a window, and it is a view.** The settings button opens a `<dialog>`: sections down
the left, one row per key on the right, a filter over the key *and* the description. The page holds
no key and no legal value — `kind` picks the control (a boolean is a toggle, `list` is one item per
line, a closed set is a `<select>` over `choices`), `about` is the sentence, `is_default` disables
`reset`, and `applies` decides whether the row says "the next run uses it" or, in the alert colour,
"needs a dashboard restart". Every write goes through `POST /api/settings` and the row is redrawn
from the answer — which is the file, re-read — never from what was typed, and a refusal appears
beside the field it came from rather than in a footer. `reset` sends `{"value": null}`. It is a
second view of one writer, never a second writer: the same route the composer's `/set` calls. That
writer takes one lock per process (`AppState::config_writes`, `#399`) around the whole read-edit-write:
a setting is a rewrite of the entire file, so two overlapping writes both read text the other had not
written yet and the later one silently drops the earlier one's key.

**An attachment is folded into the text, and the server does not read files (`#239`).** `POST
/api/chat` takes `attachments: [{kind, name, value}]`, and `compose_attachments` turns them into
blocks under the person's words — nothing else in the run changes, so a turn with a file is still
one request, one `run_cancellable_with`, one stored user message. The kinds are four: `text` is a
file the page read (a `File` object, which is bytes and not a path), `path` and `url` are
*references* spelled into the message, deliberately, because `tools::confine` and `fetch` are the
implementations of those rules and a web route that read a path itself would be a second, weaker
one, and `image` is the one kind that is neither a reference nor text — it travels as the message's
own part (`#346`), with a one-line block saying so in its place, and `audio` (`#648`) is decoded
and transcribed via `compose_turn` against `[audio] transcribe` into a labelled transcript block
(`transcript of <file>, written by <model>`) persisted on the user message (or refused by name with
400 when `[audio] transcribe` is unset). `file` (`#1349`) is the fifth kind and the only one the
server writes: the page sends the bytes once as a data URL, `compose_turn` decodes them under
`MAX_FILE_BYTES`, `Store::keep_file` puts them on disk and the turn carries one line with the name,
the type, the size and the path — never the bytes, because a 20 MB video inlined as base64 is 27 MB
of text re-sent with every later turn. `MAX_TURN_FILE_BYTES` bounds the turn's files as a whole; the
body limit (`CHAT_BODY_LIMIT`) carries room for them. Any unknown kind is still refused by name
rather than accepted and dropped. Two caps — `MAX_ATTACHMENT_CHARS` (64 KiB per item) and
`MAX_ATTACHED_CHARS`
(192 KiB per turn) — and every refusal is a 400 with a sentence naming the item, because each is
something the page could have caught. The turn's cap counts the blocks a reference or a stored file
produces, not only inlined text: a `path`, `url` or `file` line is characters the model is sent, and
before `#2033`/`#2034` those arms left `added` alone. A `file` is decoded and its note composed from
`Store::plan_file`, which answers the path `keep_file` will use; the bytes are written only after
every item of the turn has passed, so a turn refused for a later chip or for the cap leaves no
orphan spending the quota its own refusal was about. A command line carrying an attachment is refused instead of
run: the verb answers and
the chip would vanish, and a chip that disappears is worse than one that is refused.

**There is no `!command` in the browser, and the refusal is the feature.** `bang::Surface` has no
`Web` variant (`#283`): a bang exists on the promise that a person is typing *and watching*, and the
dashboard is one shared token, one machine, and whoever holds the token. `chat()` therefore asks
`verb::bang_refusal` before the verb table, and a leading `!` — after indentation, `!!x` included,
which is `bang::parse`'s rule — answers with one `refusal` row and starts nothing. Forwarding the
line, which is what an unhandled message does, would be the worse bug: `!ls` would become a prompt the
model may answer by calling `shell`, so the person approves a command they thought they had typed.
The absence lives in two places on purpose — the enum and the refusal — so that adding the surface is
a decision somebody makes rather than one that arrives in a patch.

**A command needs no model.** The parse runs before the agent is looked for, so `/help`, `/settings`
and `/set` answer in a dashboard started without a provider — which is exactly when someone wants to
read the keys back — and the verbs that do need one refuse in their own words instead of the handler
answering 503 before the line is read.

**One implementation per verb.** `POST /api/model`, `/api/reasoning` and `/api/settings` were each
a handler that did the work; each is now `apply_model` / `apply_reasoning_on` / `apply_setting`, with
the route as a thin wrapper over it and the composer's verb calling the same function. That is what
makes `/model gemma` in the composer and a pick in the stats row one thing rather than two that
happen to agree. `/reasoning` takes the `&Agent` it acts on (`#1525`) and the caller resolves it with
`verb::conversation_agent`, so on a lane the verb changes the agent answering *that front* rather
than the dashboard's own — the same rule `/compress` already followed (`#1494`).

**Completion.** `complete(line, front)` answers only while the command word is being typed (the
line starts with `/` and has no whitespace); anything else is `None`, which is what keeps Tab out
of prose. `Command::spelling(prefix)` chooses the name unless only an alias starts with the
prefix (`/qu` becomes `/quit`, not `/exit`), and `fill` adds a space after a command that takes an
argument.

- **REPL.** `repl::CommandHelper` is a `rustyline` `Helper` whose `Completer` returns
  `complete`'s answer as `Pair`s (only with the cursor at the end of the line), with
  `CompletionType::List` and `completion_show_all_if_ambiguous`, so several candidates are
  listed at once rather than cycled. `rustyline` draws nothing more than that list, and a Tab
  with no candidate rings the bell. The non-TTY reader has no editor and is untouched.
- **TUI.** `App.menu: Option<Menu>` (`items`, `cursor`, `move_by`/`current` like `Picker`). `act`
  checks, in order, an approval, the session picker, then the menu, so the menu never opens over
  either (`open_menu` refuses while one is up). A single typed `/` that makes the line exactly
  `/` opens it; Tab on `/prefix` fills a unique match or opens it on several; `Paste` events go
  through `insert_str`, which never opens it. While it is open it takes `↑ ↓ k j ⇧Tab Tab Enter
  Esc`, a character (append, then re-filter) and Backspace; any other key closes it and falls
  through to the line's usual handling, so it cannot trap a key. Enter accepts then falls
  through into the ordinary Enter path, which is why running from the menu is *exactly* typing
  the command. `view::menu` draws up to `LIST_ROWS = 7` rows above the **rule** (`… N more` for
  the rest, on the line under the rows beside the keys), in a box that is `LIST_CHROME + rows` tall
  and never reaches the composer; every line is truncated to the width (`#726`).
- **Not done: argument completion** (`/model <name>`, a session id). It is where completion stops
  being cheap — the candidates need the endpoint or the store, which the key handler may not
  call — and `complete` returning `None` after the command word is the deliberate edge.

## One catalogue of settings, and one writer

`Config::settings()` walks the loaded config and returns a `Setting` per key: the dotted path, the
section, the value in TOML, the default it would fall back to, whether it holds a secret, and when it
applies (now, the next run, the next process). It is a projection of the config, not a second table —
which is what makes `config check`, `config set`, `/settings`, `/set`, `POST /api/settings` and
`doctor` incapable of disagreeing about what exists.

**Two tables of words live beside it.** `about(path)` gives every key one line — what it does — and
`choices(path)` gives a closed set the values it accepts (`cli.approval`: `ask`/`auto`; a tool's
policy: `deny`/`ask`/`allow`; `update.check`: `daily`/`weekly`/`off`; `update.track`: `release`,
the one long-lived branch). They are here rather than in the
page because all three surfaces have to say the same thing, and a doc comment is not a value at
runtime. `Setting::about` and `Setting::choices` are filled from them in one loop after the rows are
built, so a row cannot be explained by one surface and blank in another. A test walks the catalogue
and refuses a key with no description.

**A word-spelled default is not a type.** `agent.max_iterations` serialises its off value as
`"unlimited"`, which is right for `config show` and wrong as a description of the key: the kind was
inferred from how the default prints, so the key read as a string and `config set
agent.max_iterations 40` refused a whole number. `word_default` names the exception, `set_in_text`
accepts either spelling for it, and the catalogue reports `Integer`.

Two rules hold the writer:

- **Read the text, edit the text, prove the result.** `config::set_in_text` edits the document
  (creating the section or the key if needed) and re-parses the result; `save_config_text` writes it
  atomically. A value the loader would reject never reaches the disk, and comments survive because
  nothing is re-serialised. `unset_in_text` comments the line out instead of deleting it.
- **A name is proved too.** A key that no reader in this build names is refused with the closest
  names that are read, so a typo is a message rather than a key that sits in the file doing nothing.

`is_secret_key` decides what is redacted in `config show` and null in `POST /api/settings`. It matches
credentials — `_key`, `_token`, `_secret`, `_password` and friends — and *not* a count that happens to
contain the word: `context.window_tokens` is a number, and hiding it taught nobody anything.

## The setup record: what the wizard asked, and what answered (`#1726`)

`eclipse setup` has always probed its connections — the provider's `GET /models`, SearXNG's test
query, the transcription endpoint with a one-second silent clip, a second named machine — and said
the failures out loud. What it did not do was remember them: the answers lived in the scrollback of
one run, so nothing afterwards could tell a person that the file and the machines had drifted apart.

`eclipse_core::setup_record` is that memory. One JSON file, `<state>/setup.json` (`state_dir_for`,
so a profile's record lives under `profiles/<name>/state/` and a `--config` elsewhere still writes
to the home's state directory):

```json
{"version":1,"at_ms":1797097062803,"probes":[
  {"connection":"provider","url":"http://127.0.0.1:8080/v1","model":null,
   "answered":false,"detail":"… Connection refused (os error 111) …","at_ms":1797097062803}]}
```

- **`connection` is the merge key**: `provider`, `search`, `audio`, or `route:<name>`. A second run
  replaces the entry it probed and leaves the rest — a run that only changed the search URL must not
  erase what the provider said last week. `answered: false` is a real answer and is kept, with the
  reason the probe gave.
- **A state file, not a config key** (the decision in `TODO.md`). This is bookkeeping nobody would
  set by hand, so it must not move `CONFIG_VERSION` and must not need a migration. It is also not a
  cache of a fact about a live machine: it records what was true at setup time, and every sentence
  built from it names the day.
- **The file is written under a lock, whole** (`#2007`). `merge_and_write` holds an advisory `flock`
  on `<state>/setup.json.lock` across read → merge → write, so two `setup` runs side by side — one
  probing `search`, one `audio` — both survive instead of the later one replacing a record that held
  only its own answers. The kernel drops the lock when the handle closes, so a run killed mid-write
  leaves no record locked.
- **A file from a newer build is left alone** (`#2114`). `merge_and_write` reads the `version` on
  disk before it merges; a version above this build's is refused as `io::ErrorKind::Unsupported` and
  nothing is written, so an older binary cannot replace a newer record with a `version: 1` file
  holding only its own probes. `setup` prints that refusal as one line, like any other write failure.
- **The file is written after the config loads**, from the probes the run actually made, so a
  cancelled run (nothing written) and a config that failed its read-back (rolled back) leave no
  record claiming either. A failure writing it is one printed line and never fails an install that
  already wrote its config.
- **What drift means.** Three comparisons, and no fourth: `Some(url)` equal and answered (silence);
  equal and recorded as not answering (the provider is a `warn`, since every turn needs it, a tool is
  a `note`); a different address (a `note`: the record is stale, the file is what runs); or no
  address for that connection any more (a `note`). `config check` prints them as notes/warns and as
  `{"kind":"setup-drift"}` rows under `--json`; `doctor` gets one row per drift in the `setup` area.
  **It never probes**: `config check` is a local, instant report, and the run is the authority on
  whether an endpoint answers now. That is why the recorded failure reads "nothing has re-checked
  since" rather than claiming a present state.
- **`[vision]` is not a recorded connection.** It is `mode`, `route` and `allow_cloud` — no URL of
  its own — so "probing vision" would mean sending a picture somewhere. `doctor`'s `check_vision`
  owns that row, and `setup` records the route it points at as a route like any other.

## The program's own documentation, as a tool (`#1729`)

`crates/eclipse-core/src/tools_docs.rs`, registered unconditionally with no `Policy` key. The shape
decision is D1 in `docs/TODO.md`: a **tool**, because an index is prose about prose and nothing can
check it, while a tool can resolve a citation and refuse a claim the line does not support.

- **`search`** scans the prose halves for the query's terms (lowercased, stop-words dropped, every
  term required, a heading that carries a term scoring double) and prints
  `path:line · heading` with the line under it. Ranking happens **before** the page is cut, for the
  reason `#1728` records about a ranking done inside a page: a page chosen by file order means the
  answer is whatever `USER.md` happens to say.
- **`check`** is the half that makes this a tool. Each citation is `{path, line, quote}`, and the
  quote is compared against the cited lines with whitespace squeezed per line — so a quote copied
  out of a wrapped paragraph still matches — after which: `holds`; or the words are somewhere else,
  reported as `those words are at line N`; or the file does not have them at all, or has no such
  line, or the path is not in the tree. Any of the last four is a **flag**, and the answer's first
  line says how many citations do not hold. `end_line` covers a quote that spans a sentence. A
  citation with no `quote` is read aloud and counted as unchecked, never as a pass.
- **`index`** names the two halves the way `doctor` does, from one function: `sources(env)`, and it
  is a page like every other answer: `cap_lines` measures the sentence that says the index was cut
  before it prints the rows, so a tree with thousands of files cannot make `index` — or `check` over
  a long citation list — answer past `max_output_bytes` (`#1764`).
- **What `check` is not.** It checks the citation, not the inference. A quote that holds is a
  sentence the tree does not contradict; whether the mechanism the answer asserts follows from it
  is the reader's judgement. Describing this as a fact-checker would be the mistake `#1710` names.
- **The prose is not compiled in.** An `include_str!` of `../../../docs/USER.md` would be a second
  and un-editable copy of 1.1 MB of prose, and it would fail `cargo package` rather than the gate:
  cargo refuses a file above the package root, so `eclipse-core` would not publish. The two halves
  are therefore read from disk — `<config>/docs/` (written by `config docs`, plus the markdown when
  an install or a person puts it there) and the checkout `install.json` records — and a release
  install, which has no checkout, answers from the manual alone and says so.
- **Confinement.** This is the one reader rooted outside the workspace's read roots, so the only
  thing keeping it to the tree is `resolve`: a citation with `..`, an absolute path or a drive
  prefix is refused before a path is joined, and a path is only served when it resolves inside one
  of the roots — canonicalised on both sides, because `is_file()` follows a symlink and a link
  placed inside a root used to name a file outside it (`#1763`). A `docs/NAME` citation resolves against the install's docs first and the checkout's
  second, and a later root's identically-named file is skipped — otherwise a search could print a
  citation that `check` then resolves against another file.

## The browser, as a client for someone else's engine (`#1725`)

`crates/eclipse-core/src/tools_browser.rs`: five tools (`browser_navigate`, `browser_click`,
`browser_type`, `browser_read`, `browser_screenshot`), one endpoint, one policy key
(`[tools] browser`). The shape decision is 23 in `docs/TODO.md`, and it is the same one `[search]`
carries: a client for a container the operator runs. Nothing is bundled, nothing is installed, and
an empty `[browser] url` registers no tool at all — the model is never told a browser exists.

- **The transport is CDP over a websocket.** `/json/version` gives the browser-level socket,
  `Target.getTargets` finds a page, `Target.attachToTarget {flatten: true}` gives a `sessionId`, and
  every page command carries it — so one socket drives one page in a browser that may have several.
  A browser with no page target (its last tab was closed) gets `Target.createTarget {about:blank}`
  rather than a sentence telling the person to open one.
- **One connection per call.** `Session::open` from each verb, dropped at the end. Nothing is held
  between calls: no lock, no reconnect state, no socket to leak when a run is cancelled. What
  persists is the *page*, because the browser keeps it.
- **The configured host wins.** `/json/version` builds `webSocketDebuggerUrl` from the `Host` header
  it was asked with, so a container answers `ws://localhost:9222/…` or `ws://<container-name>:…` —
  true of the container, false from anywhere else. `Endpoint::socket` keeps the printed *path* and
  the configured *scheme and host*, and `https` upgrades to `wss`. That is one rule with one test
  (`the_socket_takes_its_host_from_the_config_and_its_path_from_the_browser`), and it is why a
  Traefik-fronted endpoint works with nothing extra.
- **Reading is a `Runtime.evaluate`, and every string is escaped into it.** Selectors and typed text
  go through `serde_json::to_string` before they are pasted into a script literal, so a selector
  cannot leave the expression it was quoted into. That is the whole of the injection surface: CDP's
  `Runtime.evaluate` is the protocol, not a shortcut.
- **`input` and `change`, through the element's own setter.** Setting `.value` directly leaves a
  framework's state untouched and the form unsubmittable; going through
  `Object.getOwnPropertyDescriptor(<the element's own prototype>, 'value').set` and then dispatching
  both events is what makes a React/Vue form really filled in. The prototype is chosen only for an
  `<input>` or a `<textarea>` (`#1755`): reaching for `HTMLInputElement.prototype` on anything else
  made `slot.set` always truthy, so a `contenteditable` div threw `Illegal invocation` instead of
  falling through to `textContent`. `submit` calls `form.requestSubmit()` and falls back to Enter
  key events.
- **One deadline per exchange, not per frame.** `Session::call` reads frames in a loop that drops
  events until its own answer arrives; timing each `next()` separately let a page that emits CDP
  events or pings faster than `timeout_secs` restart the clock forever and hang the turn (`#1754`).
  The deadline is taken before the loop and every read is measured against it, like `wait_event`.
- **A read is capped in the page, and its notice is inside the budget.** `browser_read` slices
  `outerHTML`/`innerText` inside the evaluated script at the tool's own byte budget, so a 40 MB DOM
  is never serialised over the socket (`#1756`); blank runs are collapsed in one pass, and the
  truncation notice is measured before the cut is chosen so the answer never exceeds
  `tools.max_output_bytes` — the leftover count is bytes, and says so.
- **A navigation is vetted before the transport is opened (`#1753`).** The browser is a second way
  out of this process, and it used to take any address: `file:` read the container's own files,
  `data:` took a document nothing vetted, and a link-local address reached what `fetch` refuses.
  `Browser::vet` runs before `Driver::open`, refuses every scheme but `http(s)`, and then applies
  `fetch`'s policy — `netguard::check_url_host` and `resolve_public`, so a host resolving to any
  private address is refused and an IP literal is refused by spelling. `[browser] allow_local`
  (`false` by default) lifts the *host* half and nothing else, because the operator who turns it on
  did so for the LAN dashboards this browser exists for. Redirects and subresources inside the page
  are still the browser's to follow; this is a policy for the address the model names.
- **A navigation is detected by the *failure* of an evaluate, not by a promise.** A click that
  navigates destroys the execution context that would have answered `document.readyState`, so
  `after_action` treats a refused evaluate and a `readyState !== "complete"` as the same signal: wait
  for `Page.loadEventFired` (bounded by `timeout_secs`), then describe the page. `describe` retries
  three times 120 ms apart, because a freshly created context refuses the first evaluate often
  enough to matter.
- **A screenshot is a picture on the same path as every other picture.** `Page.captureScreenshot` →
  base64 → `attachments::kind` for the type → `attachments::Store::keep` under the run's session
  (so it is pruned by the attachment ceiling like everything else) → `ImagePart::from_bytes` on the
  result. The text carries `Stored::note`, the same sentence a user-message attachment prints, so
  two mechanisms cannot describe one file differently. Past `message::MAX_PICTURE_BYTES` it is
  refused rather than shrunk, the rule `#1288` set for `view_image`.
- **`Page.enable` is best-effort.** It is what makes the load event arrive; a backend that refuses
  it still gets working verbs, with the wait falling back to "the page said it was still loading".
- **A second transport, because Firefox is not Chrome (`#1749`).** camoufox runs `-juggler-pipe` and
  publishes no DevTools port at all, so `[browser] url` pointed at it answered `404 Cannot GET
  /json/version` — the gap that issue was filed about. Its own HTTP API has one endpoint per verb
  (`POST /tabs/{tab}/navigate`, `/click`, `/type`, `/evaluate`, `GET /screenshot`), which is a
  *different* protocol rather than a CDP variant, so it lives in `camofox.rs` beside the websocket
  client instead of behind a translation layer.
- **Which backend is discovered, not configured.** `Driver::open` asks `/json/version` first (a
  debugging socket means CDP) and `/health` second (`engine: camoufox`). There is no `backend` key:
  the address already names one browser, and a second way to say it is a way to be wrong — whoever
  moved a container would have to remember to move the key too. An endpoint that is neither gets one
  sentence naming both protocols (`not_a_browser`), each probe reduced to its first clause so the
  answer is a diagnosis rather than two dumps.
- **`read` and `describe` run the same scripts on both transports.** camoufox's accessibility
  snapshot carries stable element refs, which CSS selectors do not, and a model that learned
  `selector` on one backend and `ref` on the other would be learning two dialects of one tool. So
  reads go through `/evaluate`, and `read_script`, `render_read` and `describe_text` are shared
  functions — the difference that remains is where the bytes come from. `click` and `type` do use
  camoufox's own endpoints, because those are trusted Playwright input events, which is the point of
  the container; `type` sends `clear: true`, so a fill replaces a value instead of appending to it.
- **A stopped browser is started by the call that wanted it.** camoufox answers `/health` with
  `browserRunning: false` until something `POST`s `/start`. A tool whose first answer is "run `curl
  -X POST /start`" sends a model hunting for a shell it does not have, so `Camofox::open` starts it
  and waits, bounded by `START_BUDGET` — while `probe`, the dial `config check` makes, reports the
  state and changes nothing.
- **Its tabs are keyed by a fixed identity.** `userId` and `sessionKey` are `eclipse`, so a navigate
  and a read are about the same tab: `open` takes the tab whose `listItemId` is ours, or the first
  the container lists, or creates one. Nothing is held between calls, the rule the CDP path already
  follows.
- **The probe is two `GET`s, and it names the backend.** `probe` is what `eclipse config check`
  calls and what `doctor` deliberately does not: doctor names the address and stays instant, because
  a row that dialled a container would make an instant report wait on a machine that is down. The
  distinction is written where the code is (`doctor::check_browser`), not only here.
- **One `[tools] browser` key for five tools.** Decided, not assumed: the question a person answers
  is whether an agent may drive their logged-in browser, and five keys would be five ways to
  half-enable one capability (`type` without `click` is a browser that cannot log in).

## `doctor`: probes, findings, and the repairs that are safe

`eclipse_core::doctor::check` returns `Vec<Finding>`, each with a level (`ok`, `note`, `warn`,
`problem`), an area, a sentence, the command that fixes it, and optionally a `Repair` the tool may
apply unasked:

| Repair | Applied when |
| --- | --- |
| `MakeDir` | a state, session or memory directory an install is supposed to have is missing |
| `Chmod(_, 0o600)` | a file holding a secret or the session database is readable by others |
| `ClearLocks(paths)` | every `<session>.lock` whose `flock` is free: its holder died and the kernel released it |
| `DisablePlugin(name)` | `[plugins] enabled` names a plugin whose directory is not on disk |

**A lock file with no holder is the normal state of a session that is not running.** Every session
leaves one behind and nothing removes it, so `#497` turned a per-file warning into one aggregate
finding: a `note` when every lock names a session the store has, a `warn` when one names a session it
does not (nothing will ever resume it, and `--fix` clears it), and one `warn` per lock a process is
**holding** — that is a session in use right now, which is what a lock is for. The sentence still
names the `flock` probe and never a liveness test (`#327`).

Everything else is a human decision and is only described. The probes are the agent's own code paths
— `plugins::load`, `skills::discover`, `SessionStore::open`, `Sandbox::status` — because a doctor with
a second opinion about what loads reports green while the run fails.

`--fix` applies, prints what it did, and then **re-reads the config** before printing the summary: a
report of the state that motivated a repair is a report of a state that no longer exists. `check`
takes an `EnvFn` and a config, never the process environment directly, so a test can point it at a
temporary `HOME`.

Two absences are deliberate. A config that does not parse is a finding, not a repair target. And
there is no `[skills] disabled` list to repair a broken skill into — adding one for the doctor's
benefit would be a config key with a single reader.

## The terminal keeps the pointer

0.5.2 turned mouse reporting on to buy the wheel, and the change it paid with was everything else
the pointer is for: with reporting on, the terminal sends the press to the program and keeps neither
its selection nor its right-click menu, so both had to be rebuilt here — a selection over the lines
the pane drew, a button-2 menu, and `tui/clipboard.rs` reaching for `wl-copy`/`xclip`/`xsel` with
OSC 52 behind it. On a machine with none of those tools that is what people got: a copy that
reported "copied 41 character(s) via osc 52" (a send, so unverifiable, and refused in silence by
plenty of terminals) and a paste that said "no clipboard tool found". Meanwhile the terminal, which
had been perfectly capable of both, was locked out of its own window.

So mouse reporting is never enabled, and there is no selection, no context menu and no clipboard in
this program. The terminal keeps all three, which means it keeps the keys for them too:
`Ctrl+Shift+C`, `Ctrl+Shift+V`, `Ctrl+Shift+Insert`, middle-click, the right-click menu — whatever the
terminal binds them to are what they are, and none of them reaches Eclipse. (The menus that remain
here are the ones that were always the interface's: the `/` command list and the model and session
pickers.) The one thing the interface does take is the *result* of a paste, through bracketed paste,
because that is the only door a terminal's own paste can come through and the only one that can say
"this is one block, not forty Enter keys".

`tests/native_terminal.rs` holds the line: it reads the `tui/` sources and fails if any of them
names mouse reporting or a clipboard tool again. A handler is invisible to a behavioural test until
the day it comes back, and the day it comes back is the day the terminal loses its selection.

## `/yolo`: one switch, read once per turn (#226)

`yolo::Yolo` is an `Arc<AtomicBool>` cloned into both front ends and into `bg::Spawner`. It
starts at `allow_all(cli.yes, &cfg)` — the decision `--yes` and `[cli] approval = "auto"` already
made — and `/yolo` is the only thing that changes it afterwards.

The whole point is *where* it is read. `Gate` (the REPL) and the `approver` trait object (the
interface) are chosen at the top of a turn, so a flag read there applies to the next turn rather
than to the next process; that is the difference from `--yes`, which is read once when the
session opens. The spawner reads the same flag when it builds a child's argv, so a `/bg` typed
after `/yolo on` inherits `--yes` and one typed after `/yolo off` does not — the flag is the
switch, not a copy of its value.

Nothing is written. There is no config key for the toggle and `settings_cli` is not involved: a
mode you forgot about must not become what tomorrow's session starts with, and a file is exactly
where a forgotten mode survives. The tests assert the file is byte-identical after a toggle, and
that a *fresh* process with the same config parks the same call again.

On screen, twice, because two things are true: the launch panel's `approvals` fact is the state at
startup (drawn once, and the only warning a `--yes` run gets before its first tool call), and the
readout — `Status::line` in the plain REPL, the bar in the interface — carries the live value,
in the accent colour, only while it is on. `ask` is the ordinary answer and stays undressed.

`/yolo` is refused by `cron add`: a stored line runs with nobody at a composer, so the mode could
not be turned off, and "every approval pre-answered" is not something a job's log can show.

`Style::coloured()` exists for the one test that asserts an escape sequence: `plain()` cannot
carry colour and `for_stdout()` drops it in a pipe, which is where the tests run.

## `/profile`: one struct, four answers (#228)

`config::Where` is `profile` (the `Option`, so `default` is the absence of a directory), `config`
(the base file this process actually read), `overlay` (the profile's own `config.toml` when it has
one — read *after* the base, so it wins, and the file `config set --profile` writes), `home`
(`ECLIPSE_HOME` or `~/.eclipse`) and `sessions` (`[sessions] dir`, else `<state>/sessions`).
Naming only the base under `--profile lab` would be the exact confusion the verb exists to end, and
naming only the overlay would disagree with the header `/settings` prints, so both are said and
which of them wins is said with them. `Config::where_am_i(env, loaded)` fills it from
`home_root`, `config_path` and `sessions_dir` — the functions the loader, `doctor` and `/settings`
already read — and `profiles_cli::one` / `::list` only render. That is the whole design: a verb
whose job is to say where sessions are written is worth nothing if it is the one place that
derives the answer a second time, so the test builds a config with `[sessions] dir = "~/elsewhere"`
and asserts on `cfg.sessions_dir`, `doctor::check`'s own finding text and `settings_cli::table`'s
header, all containing the same path.

`Where` is built **once** per front door — in `repl()`, and before `tui::Setup` — from the `Config`
that door already loaded, which is why `Setup` and `App` carry a `place` rather than the raw
`config_path` the way `/settings` has to. `eclipse profiles list` calls `profiles_cli::list`, and
`/profile list` calls the same function with the same argument; the renderer is plain text with no
`Style`, because a transcript block is styled by the renderer that draws it.

`/profile <name>` is `ReplStep::Refused` in the plain REPL and a `NoteKind::Warn` in the interface —
a refusal, not an answer — because a profile is a config file, a home and a store, and this session
cannot change all three under one transcript. The command takes `Args::Unshown` (so Tab offers
`/profile` and nothing else); the three words it accepts are `""`, `list` and a name it refuses.

## `/bg`: work that outlives the prompt (#225)

**Two verbs, one registry, and the registry is a directory.** `eclipse_core::tasks` owns the file
format; `eclipse-cli/src/bg.rs` owns the one thing a library cannot do — spawn a second `eclipse`.
`<state>/tasks/<session>.json` is written by the *parent* the moment the child is spawned (state
`starting`, with the child's pid) and by the *child* at start and after each turn, plus
`<session>.log` for its stdout and stderr. The parent writes first on purpose: `/tasks` typed on the
next line has to have a row, and a task that is invisible for its first hundred milliseconds is one
somebody asks about twice.

**The state is read through the pid, never believed from the file.** `Task::state_now` answers
`Died` for a stored `running`/`starting` whose process is gone — the case the whole feature is about,
because `kill -9` writes no final line. Liveness is `kill(pid, 0)` (with `EPERM` counting as alive),
**plus** the kernel's start time for that pid from `/proc/<pid>/stat` field 22, so a recycled pid
cannot resurrect an old entry, **plus** the process state: a zombie has exited and is `died` too.
Only `running` and `starting` are pid-dependent; everything else is what the child wrote on its way
out and stays true forever.

**Detached, and stopped by a signal.** The child is spawned with `setsid` through `pre_exec`, so
`SIGINT` from the composer's terminal never reaches it — which means `SIGTERM` is the only way to
stop one, and `TaskRun::follow_signals` turns it into the *same* `Cancel` a `^C` sets. The run then
ends at its next boundary with `Error::Cancelled`, the session keeps the question it wrote and no
reply, and the entry says `stopped`. The handler is installed **before** the entry says `running`,
or a `kill` arriving in that window would leave a row claiming to be alive behind a dead process.

**`--task <id>` is the whole of "this is a task".** `/bg` chooses the session id, prints it, and
spawns `<this binary> run <prompt> -s <id> --task <id>`, carrying `--config`, `--profile`,
`--route`, `--model`, `--yes` and `--no-mcp` as flags rather than leaving them to the environment,
because "same policy as this prompt" is the promise. A hidden flag on `Cmd::Run`, not a second
verb: the child is the ordinary run path, with its sink also writing the row
(`eclipse_core::tasks::Tracker`, which writes each distinct `last` line once). `run_prompt` takes a
`TurnSpec` — gate, shape, turn and task — because four arguments that only make sense together had
grown past clippy's limit, and one struct is cheaper than an `#[allow]`.

**Nobody is at the keyboard of a task**, so a run started with `--task` uses `Gate::Nobody`: the
calls are recorded and the run parks, and the entry says `waiting` with the command that resolves it
(`eclipse approve <id>`). `--yes` still wins, because it is the user answering in advance.

**Both front ends, one rule each.** The TUI's `/tasks` is a `PickerKind::Tasks` list — the same
picker `/resume` uses, with `Open ` as the verb and the state where a `pinned` would be; `enter`
resumes that session (reading a transcript is safe while a run is writing it). The REPL prints
`Registry::report()` and takes `/tasks <n|id-prefix>`, refusing a task that is still running because
continuing it would wait on the session lock the task holds. Since `#723` the rows `/tasks` lists are
also the panel's **second section** — `background`, above the composer, in both fronts — so there is
one row shape and one set of state words, not a panel and then a table that says the same thing. A live row prints the pid (`pid 4242`)
because that is the handle for stopping a run; a settled one does not, since the number may belong
to anything by then. `/bg` is refused by `eclipse run`,
`eclipse cron add`, the gateway's `/v1` and the dashboard's `/api/chat` — all four through
`tasks::bg_prompt` + `tasks::bg_refusal`, so the sentence cannot drift.

## The panel above the composer: five sections, one budget (#723, #1166)

`#657` built the region above the prompt for the plan and gave it the rule that makes it a read-out
rather than a second transcript. `#723` made it the one home for everything else a run is doing:
background runs, the words waiting for the run, and the children it delegated. `#1166` added the one
kind of fired work that still had no home there — the flare runs — and gave a row of fired work a
stop control, in both fronts.

**One module builds it, both fronts draw it.** `eclipse-core/src/panel.rs` is the single definition:

- `Kind` is `Plan | Background | Flare | Queued | Delegates`, and `ORDER` is that list — the order is
  fixed, not by recency, because a panel that reorders itself is a panel nobody learns to read. The
  flare section sits beside the background one: both are fired work, and "what did I set going" is
  one question.
- `sections(plan, tasks, queued, children, flares, scope)` returns the sections with content, in
  `ORDER`, and nothing for an empty one. `sections_whole` is the same stack with the plan whole: the
  terminal's region lists three steps and counts the rest (thirteen rows, five sections), the page's
  section is bounded by CSS and lists them all, and `/activity` promises every row.
- **A plan with nothing left is not a section (`#1337`).** `plan_section` asks `Plan::is_finished`
  — every step `done` or `cancelled`, or no steps at all — not `items.is_empty()`. Its rows were
  `plan.active()`, so a finished plan drew a header (`plan 5/5`) with no rows under it, above the
  composer, for the rest of the session, in the served page and in `/activity` alike. `Counts::plan`
  asks the same question, so the numbers cannot outlive the section they describe; `Plan::progress`
  itself is untouched, because `/plan` is a record and a read-out is not.
- A `Section` is `{ kind, header, rows, news }`. **The header is the existing words and nothing
  invented**: `Plan::summary` (`plan 3/8 · next #550`), `tasks::State::word` counted by state
  (`background · 2 running · 1 died`), the queued count, `describe_children`'s `failed`
  (`delegates · 3 · 1 failed`), and the flare ledger's own states (`flares · 2 · 1 running ·
  1 failed`). `#2431` adds one more count in the same words — `· K at its budget` for a child that
  stopped at its iteration cap, whose row reads `at budget` rather than `failed`. `news` is what
  opens a section without a keystroke: a `died` or `failed` task, a
  failed or cancelled flare run, a failed child, a message still waiting.
- `Scope` (`#1183`, `#1191`) is whose rows a panel may draw and whose failures are news. Both
  fronts draw one session's panel — the terminal's for the session on screen, the page's for the
  session the URL names — so both pass `Scope::Session(Option<&str>)`, and `None` (a session that
  does not exist yet) owns nothing. `Scope::All` says "every row this panel draws is its own", and
  only a genuinely box-wide caller may pass it: passing it for the page was the bug `#1191` fixed,
  because the ledger is the whole machine's and the page is not. The flare rows are `session::flare_runs_for`, the same
  rule in SQL (`state = 'running' OR parent = ?`) — `parent` is the session that fired the run,
  since `flare_runs` has no `session_id` and a run's children are sessions of their own. A run still
  going is drawn from anywhere (that is `#1166`'s argument, and it is about a run that has not
  finished); a finished run is drawn only for the session that fired it, and only that session's
  failure opens the section. A session that does not exist yet owns nothing, which is what makes a
  new screen clean.
- A `PanelRow` is **cells, not a formatted line** — `[session, state, age, last]`,
  `[route, session, tokens]`, `[mark, step]`, `[text]`, `[run, state, jobs, routes, tokens]` — plus
  the `session` it opens (`background`, `delegates`), the `run` it can be cancelled (`flares`; a run
  is not a session, its children are), `bad` for the news row, and `current` for the step being done
  or the run that is still going. The terminal pads the columns; the page joins them; neither
  re-parses a string to find out which cell is which.
- `Section::stop_of(row)` is the one reader of "what would stop this row": `Kind::Flare` answers the
  run id, `Kind::Background` the session, the other three answer `None`, and so does a row that has
  stopped moving (`current`, which is the registry's `alive` and the ledger's "still running") — so a
  plan step, a child, a task that died and a run that finished never grow a control that could do
  nothing. The page spends it on
  `POST /api/flares/<run>/cancel` or `POST /api/tasks/<session>/kill`, the same routes the Flares and
  Tasks panes use; the terminal spends it as `/cancel <run|session>`, which tries the ledger's
  `cancel_flare_run` first and the task registry's `stop` second. A flare cancel is a **request**
  (`cancel_requested` is a column a running run polls, `CANCEL_POLL` 200 ms), so the row reads
  `cancelled` only once the run writes that state — a button that said it first would be lying about
  a child still reading files.
- `counts(...)` answers the five numbers (`plan` as `(finished, total)`) from the same five sources,
  and both fronts show *these* — the page computes none of its own, which is what makes "the same
  five counts in the interface and in the page" a fact rather than a hope.
- `stack(sections, open, budget)` is the one height budget. Every section keeps its header while any
  header is drawn; rows are then handed out one at a time — **news first**, then fixed order, so no
  section starves another and a `died` task is named on a tight frame; whole sections are dropped
  only when the headers themselves do not fit, and `hidden` becomes `+N more in /activity`.

**The terminal's share** is `panel_budget`: a third of the live region with a floor of six lines.
At `LIVE_HEIGHT` (13) that is six rows for the stack; at the thirty rows the geometry is specified
at, ten — which leaves the transcript seventeen, more than the third it must keep, with the rule,
the composer and the readout still on screen.

**Nothing in the region takes a key.** `Stack` is drawn from state and the only way a section opens
is a command (`/activity <section>`, and `/tasks` for `background`) or news of its own. `/activity`
alone prints `panel::render_text` — every section, every row — and is what the `+N` line names. The
sections whose rows are sessions (`background`, `delegates`) open a picker (`PickerKind::Tasks`,
`PickerKind::Children`) and `enter` resumes that session, which is why a child is reachable: it is a
session `sessions list` already shows, written by `begin_subagent` before the child runs.

**The rows are stored, so a reload and a reopened session agree.** `delegate` writes each finished
child to `child_runs` (`parent, n, route, session_id, prompt_tokens, completion_tokens, iterations,
failed, partial, at_ms`) at the same point it fills the run's in-memory ledger — `Store::children(parent)`
reads them, `GET /api/sessions/:id/children` serves them, and the panel's fourth section draws them.
A child that is still in flight has a session row but no row here: this is the record of how it
*ended*.

**The page** is served with the panel already in the document (`{{PANEL}}`, from the same functions,
for the `?session=` the URL names) and repaints it from `GET /api/sessions/:id/activity`
(`{counts, sections}`) when a session opens, after a `plan` result, after a run reads a queued
message (`steered`), when a turn ends, and on a three-second clock while a run is in flight — a
background run's state changes with no event to carry it. The queued section reads the live run's
own `Steer` queue (`waiting()`), so the words leave the list at the moment the run drains it; the
terminal does the same on every repaint. Neither front keeps a copy of the count.

## A job the agent schedules goes through `Draft` (#370)

`cronjob_manage add` built a `Job` by hand, which skipped every check `Draft::to_job` makes for
`cron add` and the dashboard's form: the schedule was parsed, but a `workdir` typo went into the
file to be discovered by the tick, and `args[..].as_str()` turned a wrong-typed field into "not
set" without a word. It builds a `Draft` now, so there is one answer to "is this a job".

Two checks the tool has and the human path does not, because its approval prompt is the last human
gate before a recurring run in which every `ask` tool is auto-approved: `workdir` and `deliver` are
confined to the run's workspace (`tools::confine`, the call `write_file` makes — the job's own tools
are rooted at that directory), and a path beginning `~` is **refused** rather than resolved, because
the tick expands `~` against its own home and a check here would approve one directory while the
job ran in another. `describe_call` carries the clipped prompt, `workdir`, `deliver`, `route` and
the skill count: a gate that shows only `name (schedule)` is not a gate on what will happen.

That card is the only human gate in a flow that ends in a recurring, unattended run, so it renders
every field that makes a job a command — `script`, `monitor`, `context_from`, `continuity` — with the
argv shown whole, and the same `Draft` refuses what a later load would only skip: `continuity` must be
a boolean, and `monitor = []` is refused, because a monitor with nothing to read is a gate that can
only fail every tick (`#1274`, `#1299`). `context_from` is checked against `load(root)` before the
block is written; the reference rule lived in `build_job`, which runs on the next load, so
`cronjob_manage add` could append a block that made the next `cron list`, tick and dashboard fail
until somebody edited `jobs.toml` by hand (`#1290`).

**A monitor's reading is data.** It is up to 8 KiB of whatever an endpoint returned or an argv
printed, pasted into a prompt in a lane where every `ask` tool is auto-approved, so a body that
changed could write the next run's instructions. Both readings are fenced in one block whose tag no
body carries (lengthened until neither contains it, so a body cannot close the block it is quoted in)
and labelled as untrusted data under an "Untrusted data" heading instead of a bare rule; a monitor
that failed to answer is fenced the same way (`#1289`). The fingerprint is taken over the whole body
while 8 KiB is what the run log shows: the reading used to be cropped to 256 KiB before it was
hashed, so a change past that produced the same fingerprint and the job was recorded "skipped,
unchanged" for ever. When the two excerpts are identical while the fingerprint moved, the note says
the change is outside the shown window (`#1291`).

## `/retry` is `resume`, not a second run (#224)

`drive` appends the user row only when `!opts.resume`, so a retry built from the store's last user
message asks the same question again without adding a second copy — that one flag is the whole of
the store's half. The decision (which row, and the refusals) lives in `retry::target`, which both
front ends call, so the wording cannot drift between them; the TUI reaches it through
`Command::Retry` and the REPL through `ReplStep::Retry`, and both then run the ordinary
submit/`run_prompt` path with `Sent::Again` / `Turn::Again`. A retry whose result was reported by a
second code path would be a quieter bug than the one it fixes.

The newest **user** row is the question, not the newest row: a turn that died mid-tools leaves
results and a partial reply behind, and the question to send again is the one that started it.

## Why recall is not a default

`hooks::DEFAULT_ORDER` is `["redact-secrets"]`. `recall-sessions` is shipped, tested and available,
and deliberately not in it.

The argument for having it on was that a tool only helps a model that suspects it should look, so
knowing before you answer beats searching. The argument against is what actually happened: the
hook runs a full-text query built from the *first prompt* of a new session, so a new topic arrives
with the previous topic's three sessions stapled to it — a recency-weighted guess, chosen by
keyword overlap, presented as context. An LLM does not treat that as a maybe; it anchors. And the
first prompt is the worst possible query, because the user has not said enough yet.

So the archive is reached the way every other durable store is: by a tool the model may call, with
a query the model writes, at the moment it decides the answer needs history. `session_search`
already exists and already reads the same store, including the compiled handoffs that cite rows.

A search writes its own call row and answer row into the session it is searching, so a store that
returns every match makes the tool find itself first — and the top hit is then the search that just
ran (`#498`). `SessionStore::search` drops both shapes (`is_own_tail`: the `assistant` row carrying
a `session_search` call, and the `tool` row whose `tool_call_id` names it), skips do not count
against the limit, and a page that held nothing but them widens the read rather than answering "no
match" about a transcript that matches.

A read is paged, not one answer: `before_message_id` reads the `limit` rows immediately before a
row, exclusive, and the heading of every page names the row the next page starts from
(`before_message_id=<seq of the first row shown>`). `seq` is dense within a session, so a row number
is a position and the store needs no cursor column. The newest-rows shape names the page behind it
for the same reason — the place a conversation is left is where walking back begins — and a page
that lands on the first row answers `nothing older than #N` rather than an empty window.

**The byte budget is the whole page, its own notices included (`#1778`–`#1782`, `#1764`).** A tool
answer has one ceiling, `[tools] max_output_bytes`, and it used to be enforced against the rows
alone: the sentence that explains a cut was appended after the room had been spent, so a capped
read came back over its own cap and the registry trimmed the tail — the notice itself, which is the
one line the reader needed. Each page now pays for its explanation before it spends a row.
`SessionSearchTool::render` reserves `more_notice(n)` before measuring the first row and counts the
notice against `budget`; `render_body` caps a row **once, whole**, so the tool calls appended after
the prose cannot grow past the `cap` their caller counted; `page_back` sizes the slice backwards from
the newest row, which is why a page's heading names rows it printed and its `older` link names the
first row it did not; `tools_search`'s `page_room` subtracts the notices a page cannot drop
(`cap_notice`, `stopped_notice`) from `max_bytes` and `with_notices` adds the optional ones —
"more may remain", the skip counts, the file counter — only while they fit; `tools_docs`'
`index` and `check` end on a line through `cap_lines`, which measures its own notice first, and
`search` reserves its widest `more line(s) answer it` sentence — the one with `` raise `limit` ``
in it — before the first row is measured, so the shorter form it may print instead cannot be the
one that took the answer over. The registry's `[output truncated]` is the failure mode all of this
exists to keep out of the answer.

`window_for_budget` sizes a read-around to the budget instead (`#1728`): it starts at
`default_window` rows either side, then grows older-first while the rows still fit, measuring each
candidate with `row_len` — which counts a message bigger than the read as the whole read, so the
window never promises a row the render then refuses to show.
An explicit `window` bypasses it and is read exactly. `render` shows rows **whole** now, where it
used to cut every row at half the budget: with the window sized to the budget, a fixed half only
ever truncated rows that had room, and a tail row cut at what happened to be left read like the end
of the row rather than the end of the page. The one exception is the first row of a read, which is
cut to fit — a single message bigger than the whole budget still has to be readable.

For the archive shape, `search()` ranks before it caps (`#1728`). Rank is `sessions.origin` —
`bot:`, `flare:` and `subagent:` are automation, everything else is a conversation — so the ranking
needs no column and no flag. The page it ranks has to be wider than the page it shows: when the first
answer held nothing but automation rows and the page was full, the read widens ×4 up to
`DEMOTION_PAGE_CAP` (200), the shape `#498` gives the tool's own tail. The listing behind the ranking
is `list_all_with_archived`, not `list_with_archived`, so a bot's conversation gets its name and its
rank rather than a bare id.

The three-row cap is keyed by `lineage_root` (`#1728`), which walks `origin`: a `subagent:<parent>`
child's root is its parent (up to eight levels, for a delegate that delegates), and a
`flare:<run>:<n>` worker's root is the run. So a parent and the children it started share one budget
and the parent's own rows are the ones it is spent on. The cap is a listing rule only — the store,
`sessions search` and a named search are per row.

The hook stays implemented because "put the team's last three sessions in front of me" is a real
want for a standup bot. Naming it in `order` turns it on; `describe()` prints it as
`- recall-sessions @ on_completion_call (off)` so `eclipse config show` answers the question
without reading code. A `[hooks.recall-sessions]` table with the hook *not* in `order` is a parse
error rather than a silent no-op, which is why the starter documents its knobs in the comment and
configures nothing.

## An external memory bank (`#802`)

`[memory] backend = "file" | "hindsight"`, and `file` is byte for byte what every earlier build did:
`MEMORY.md`, one budget, no network. `hindsight` adds a second layer — a bank on this machine or this
LAN — and changes nothing about the first: `MEMORY.md` is still discovered, still budgeted, still
injected, still printed by `context show`. The split is the whole design. The identity layer is small,
verbatim and always present; the archive is large, searched on demand and absent until a tool call
asks for it. An ambient recall would anchor a fresh topic on last week's, which is why
`recall-sessions` ships off and why nothing here injects.

**Four decisions worth being able to find later.**

- **The bank's keys are flat, `bank_*`, inside `[memory]`.** The first cut had `[memory.hindsight]`,
  which is the shape a reader expects — and the settings catalogue cannot express it:
  `the_catalogue_is_derived_from_the_config_itself` holds every path to exactly one dot, because
  `place_line` edits one key inside one section and the dashboard's settings form is built from the
  same list. Teaching the catalogue to descend is a change to every surface; prefixing six keys is a
  change to one. `config set memory.bank_url …` works, so the exception never has to exist.
- **Redaction lives inside `Bank::retain`, not at its call sites.** A retain is the largest egress
  the program makes, and a step every caller must remember is a step one caller will forget.
  `[hooks.redact-secrets] allow` deliberately does not reach this path: an exemption is a promise
  about a file staying local, and this call is the one place that promise cannot hold.
- **A failed retain is recorded, never returned.** `retain_and_record` writes `state/memory-retain.json`
  — one attempt, overwritten, `ok` and the sentence that came back — and `problems::collect` and
  `doctor` read it. A run that answered must not fail because the memory server was down, and a
  spawn-and-forget would lose the failure entirely on a one-shot CLI, which is why the call is
  awaited at settle with the bank's own timeout and the `retain = "settled"` opt-in. `#1344`: a front
  whose process outlives the answer sets `RunOptions::retain_in_background` and the write becomes a
  task of its own — the dashboard and the gateway do, because their stream/response is dropped the
  moment the reader goes away, and that drop cancels the run. Awaiting it there meant a turn that
  looked hung for the bank's 7–16 s, and a tab closed after the answer cancelled a request the bank
  had already received: one live case finished storing 0.4 s after the record said "nothing was
  sent". The report is written by whichever task ran the write, so the record is now true; the CLI
  and cron keep the await, because the process ends with the turn and a detached write would die
  with it.
- **The await is an acceptance, not an extraction** (`#1591`). `Bank::retain` sends `async` in its
  body — `true` by default, `[memory] bank_retain_async` — so the call returns when the bank has
  taken the document, which is milliseconds, instead of when its model has finished turning it into
  facts, which is where the 10 s–3 min went. The synchronous form was the whole of a turn's visible
  latency against a live bank: one answered exchange accepted in 0.02 s and extracted in 14.1 s. What
  the report can honestly say changed with it: `RetainReport::items` is *accepted*, `operation` is
  the id the bank named, and `line()` says the bank is extracting rather than that it wrote. A
  bank that answers synchronously names no operation, and the old sentence stays for it. The
  consequence to keep in mind is recall freshness: a settled turn's facts are not queryable the
  instant the next turn starts, so a per-turn recall can miss the exchange that just happened.
- **The document id is a fingerprint of the content** (`memory_bank::fingerprint`, FNV-1a). A resumed
  run that re-sends the same exchange names the same document, so the bank consolidates instead of
  filing it twice; an id that changed per attempt would defeat its own dedup.

**The write reports, and a task that outlives the run is why there are two sinks** (`#1485`). Every
front that draws a turn got a second half of the settle: `AgentEvent::Retain` carries `None` when the
bank is handed its copy and `Some(RetainReport)` when it answers, with the same `items` and `ok` the
state file keeps. The start is emitted through the run's own `on_event`, which is a borrowed
`&dyn Fn`; the finish *cannot* be, because with `retain_in_background` the write is a `tokio::spawn`
that outlives the run, and a borrow cannot go with it. So `RunOptions::retain_events` is a
`RetainSink` — the same closure, owned in an `Arc` — and only the fronts that background the write
set it: the dashboard (feeding its SSE channel), the Telegram lane (feeding the progress block), and
nobody else, because `eclipse run` waits for its retain and the OpenAI route has no surface to draw
on. `Debug` is written by hand for `RetainSink` since a closure is not printable and `RunOptions`
prints itself.

**The recall is paid for at the end of one turn and read at the start of the next** (`#1486`). A
synchronous recall would put a cross-encoder rerank in front of every answer — 5–10 s on this box —
so the work is split. `run_cancellable_with` queues it when the run settles: `Agent::queue_recall`
spawns a task holding its own `Bank` clone and writes the facts into `Agent::prefetched`, an
`Arc<Mutex<HashMap<session, Prefetched>>>` (an `Arc` because the task outlives the run, a map because
two conversations must not read each other's). `drive` takes the entry once, before the loop, and
merges `memory_bank::render_recall` into that run's system message — never into the transcript,
because it describes the turn and not the conversation. Three consequences are deliberate rather
than incidental: the count a front draws describes the *previous* message — the one-turn staleness
is the price of not waiting, and the block itself says "for the previous message" rather than
pretending otherwise; an entry older than
`RECALL_FRESH` (15 min) is dropped, since a recall of a question nobody is asking any more is worse
than none; and an empty result is stored as nothing at all, so a bank with no opinion produces no
line and no heading. `AgentEvent::Recalled { facts }` is emitted only when something was merged, and
carries what *went into the prompt* rather than what the bank returned — a budget can hold facts
back. The TUI draws it as a note and not as an `Activity`, because by the time it is read the
archive has already answered.

**A front that answers first must not be held by the block either** (`#1485`). Telegram's progress
message was settled before the answer went out (`#1170`), which is right for a turn with nothing
behind it and wrong for one with a write: the block's last line is the write's, and the write takes
tens of seconds. So the lane waits only when no write started — it watches the sink for a `Retain`
event — and otherwise hands the block to its own task, bounded by `PROGRESS_RETAIN_TAIL`, which edits
the message where it sits when the bank answers. An edit does not notify, so the line costs no second
ping. On the page the same fact moves two other things: `done` frees the composer rather than the
response closing (the write can keep the stream open), and the end of the stream clears only the
run's own in-flight words (`thinking…`, `retaining…`, a wait for an approval), leaving the write's
flashed count to its own timer. `done` clears those in-flight words too, so a run that has answered
does not leave `thinking…` on the line the banker then writes over.

**One verb writes to the bank, and the call line says which.** `present::call`'s `memory` arm gives
each of the four bank verbs its own phrase — `Recalling facts`, with the query appended and trimmed
exactly as the `question` arm does it; `Reflecting over memory`; `Noting it down`; `Listing what the
bank holds` — while an absent or unknown `action` keeps the older `Updating memory (…)` text, which
is what an `add` used to draw and what a future verb falls back to. Since `#1584` `patch` and `remove`
reach `MEMORY.md` through the same arm on a banked profile, so they draw that fallback rather than
`Noting it down`: the verb is editing the file, not retaining to the bank. The face is not part of it: `tools::icon`
already maps `memory | recall` to 🧠, so this is one arm in core and the four surfaces that draw a
call line (Telegram's progress block, the dashboard transcript through `calls.rs`, the TUI, the
worker plugin's log) inherit the words without a change of their own. That is the reason the mapping
lives in `present.rs` and not in any front.

**The probe is not the client.** `doctor` is a synchronous report over a config that may be broken,
so `memory_bank::probe` is one HTTP/1.1 status line over a `TcpStream` with the caller's timeout: it
asks `/health/ready`, then the bank id itself, because a 404 on the second is the one answer that
names the bank rather than the host. An `https` bank is answered by the connect alone — a
hand-written TLS handshake for a status code is not worth the code, and the run is the authority on
whether a TLS bank serves.

## A timeout is a silence budget, not a deadline

`provider.timeout_secs` is applied as reqwest's `connect_timeout` plus a per-read idle timeout, and
**never** as `.timeout()` on the client. `.timeout()` bounds the whole request including the body,
which turns "give up if the endpoint is dead" into "cut the reply off after N seconds" — and a
reasoning model on a local GPU produces 12 000 tokens in two minutes, so the two readings differ by
exactly one working feature.

Three places read the budget, and all three are per-read:

- `send`, wrapped in `tokio::time::timeout(self.idle, …)` — a server that accepts the connection
  and says nothing;
- the streaming loop's `resp.chunk()` — each chunk, so a reply that keeps arriving is never cut;
- `read_json_reply_timed`'s chunk loop, for a server that ignored `stream: true`. Reading the whole
  body with `resp.text()` under one timeout put the wall clock back, which is how the second door
  was found: the test that streams through `chat` failed after the first fix.

Silence is reported as silence — `the endpoint sent nothing for 120 s mid-reply` — because the
message is what a person acts on, and "the connection dropped" sends them to look at the network.

## Risk, and why the prompt is not about tools

`risk::danger(command) -> Option<&'static str>` is the single place that decides whether a shell
call stops for a person. It returns the *reason*, which the approval prompt prints: "destructive"
alone tells nobody where to look.

It is a word classifier, not a shell parser — a parser here would be a second implementation of
bash to get wrong, and a false positive costs one question while a false negative costs a
directory. Two rules make it usable:

- **Segment, not command.** A pipeline runs every segment, so each segment's first word is checked;
  `cat x | xargs /bin/rm` is caught, `echo done; rm -rf out` is caught, and a path does not hide a
  name because the last component is what is compared.
- **Program position only.** A word is a program at the start of a segment and nowhere else, so
  `grep -rn 'rm -rf' docs/` mentions the pattern without running it. What counts as the start is
  past `VAR=value`, past the wrappers (`nohup`, `time`, `env`, `nice`, `xargs`), and past the
  shell's own keywords (`do`, `then`, `else`, `elif`, `while`, `until`, `if`, `{`, `}`, `!`) — a
  loop is where `rm` actually runs, and `for f in *.o; do rm "$f"; done` was read as `for`, `do`,
  `done`. Every backslash and every quote is stripped before the name is compared — `\rm` escapes
  an alias, `'rm'` and `"rm"` are quotes, and `r\m`, `r''m` and `e\nv` are mid-word spellings of
  the same names — because the shell runs the same program either way (`#1942`).
- **A shell is followed into its `-c`.** `bash -c "rm -rf ./target"` deletes the directory exactly
  as the bare command does, and it is the spelling a model reaches for as soon as there is a pipe,
  so the words after a `-c`-style flag are read as a command line of their own — up to
  `SHELL_DEPTH` layers, and with the quoting trimmed so `"rm` reads as `rm`. Combined flags
  (`-lc`, `-ic`) and a flag glued to its payload (`-c"rm -rf x"`) count too. A shell given a file
  (`bash script.sh`) is **not** followed: that is a file, and reading it is the parser this module
  refuses to be. Following it is scoped to `-c` on purpose — flagging every `bash` would put a
  prompt in front of `bash -c "ls"` and teach the answer that a real `rm` then arrives on.

Two wrapper shapes hid their command behind an operand of their own. `flock FILE -c CMD` puts the
file between the wrapper and its command flag, and the walk used to stop at the first non-flag word,
so `flock /tmp/l -c 'rm -rf build'` — the documented spelling of `flock` — read as `flock`.
`chroot NEWROOT CMD` is the harder shape, because the program after the root can be a name this
classifier cannot resolve (`chroot / x rm -rf build`), so every word after the root is classified as
a candidate program (`#1281`). One unnecessary question is the price of not missing a delete behind
two bare words. `chroot` is found past the same prefixes as any other program, so `env -i chroot /
x rm -rf build`, `nice -n 5 chroot …` and `do chroot …` hide nothing (`#1943`).

The wrapper walk is a loop rather than a fixed sequence, because a wrapper's own words are not all
in front of the program. `flock /tmp/l -w 5 rm …` puts flags after the operand (`#1915`),
`env FOO=bar -u HOME rm …` puts an assignment before them (`#1914`), and a bundled short flag is
several flags to the wrapper — `flock -nc`, `env -iS`, `env -iu`, `xargs -0n` read as clusters, with
a value flag ending the cluster: the rest of the token after it is its attached value, so
`timeout -k5s 10 rm …` is `-k 5s` and the `10` is the duration, not a second value (`#1915`,
`#2058`). A flag is read with the shell's quotes and backslashes off, because `nice \-n 5 rm …` and
`env '-S' 'rm -rf build'` are the same words to it (`#2057`). So the flags walk and the operand walk
repeat until neither moves. Each miss was a destructive command behind a wrapper that read as
harmless. A flag whose argument is optional and attached only — `xargs -e`/`--eof`/`--replace`,
`env --block-signal`/`--default-signal`/`--ignore-signal` — is a boolean to the walk (`#2173`,
`#2174`): it takes no separate word, so the word after it is the program rather than its value.

Whole-command shapes catch what a program name cannot: `git push --force`, `curl … | sh`,
`of=/dev/sda`, `chmod -R 777 /`, `-delete`/`--delete` wherever it appears (`find . -delete` and
`rsync -a --delete` were unremarked while only `find / -delete` was named), and a forced refspec —
`git push origin +main` is `-f` spelled another way, and matched none of the flag shapes. The
refspec is read per segment, after a `git` in the *same* one, so an earlier `echo push &&` does not
send the search into the wrong half of the command (`#2059`).
Deliberately absent: `cargo`, `npm`, `git status`, and a plain
`>` redirect — building, inspecting and writing inside the workspace are the job, and redirect
targets are what `shell_isolate = "fs"` is for.

`write_file` and `patch` default to `Policy::Allow` because `confine()` already refuses every path
outside the workspace and the scripts directory. Ask-on-top-of-refusal was a prompt nobody needed,
and its cost was the habit of answering `y`. `[tools] shell_ask = "always"` keeps the old
ask-about-everything mode for a machine where that is the point.

## Checkpoints: the net under every edit (#897)

`crates/eclipse-core/src/checkpoints.rs`, plus one call site in
[`ToolRegistry::dispatch_scoped`](crates/eclipse-core/src/tools.rs) and the `eclipse checkpoints`
verbs in `checkpoints_cli.rs`.

**Not a tool, on purpose.** The model is never given a verb to take a snapshot and is never told
one was taken. A safety property that depends on the model's cooperation is not a safety property;
this one has to hold when the model is wrong, which is the only time it matters. The trigger sits
beside the approval gate for the same reason the gate does — under the model, not inside it.

**Where it fires.** `dispatch_scoped`, after the approval gate and before
`entry.tool.call_scoped`. That is the one place every call passes, so no tool can forget it, and a
`Decision::Deny` or `Defer` never reaches it. The set is `write_file`, `patch`, and `shell` when
and only when [`crate::risk::danger`] returns `Some` — the existing classifier, not a second list
that would drift from the one driving the prompts.

**The store.** `state/checkpoints/store` is one bare-ish git repository driven by `--git-dir`,
`--work-tree` and `GIT_INDEX_FILE`, so every project shares an object database and git deduplicates
blobs across projects and snapshots. Per project, keyed by `sha256(canonical dir)[:16]`: history at
`refs/eclipse/<hash>`, a record under `projects/`, an advisory lock under `locks/`, and the
agent-write ledger under `ledgers/`. The project's own `.git` is never read or written.

**Two locks, deliberately.** `ProjectLock` is per project so two workspaces still snapshot in
parallel; `StoreLock` is per *store* and covers the operations git does across projects. A snapshot
holds it shared from `read-tree` to `update-ref`, while the sweep's `gc --prune=now` takes it
non-blocking exclusive — so a gc cannot delete blobs a snapshot has written but no ref names yet; it
steps aside with a warning instead of queueing behind a slow snapshot. A first `init` takes it
exclusive, so two processes cannot race `info/exclude` into existence and stage `.env` before it
lands: a store counts as built when `HEAD` **and** `info/exclude` exist, and the exclude file is
written last through a temp name and a rename, so it doubles as the completion marker. The project
record under `projects/` is replaced the same way — best effort, but never half a file.

**A failed git is not an answer.** Every call is judged by its exit status as well as its spawn
result, with the command and its stderr in the message: `diff-index --quiet` keeps its documented
three-way reading (0 same, 1 differ, anything else an error), and `read-tree`, `ls-files` and
`rm --cached` have to succeed rather than merely run. The same rule is what keeps an oversize
untracked file out of a rollback: `restore` stages with the `oversize_paths` exclusion `take`
computes, because a blob written into the store is not removed by unstaging it afterwards.

**Why the ref is rewritten when it shrinks.** A snapshot's parent commit is part of its hash, so a
linear chain cannot lose its oldest entries in place: pointing the ref at an ancestor makes
everything *newer* than that ancestor unreachable, which kept the oldest snapshots and orphaned the
newest — including the one the sweep had just taken. `prune` therefore writes the kept suffix again
as a fresh chain, oldest first, reusing the original trees, and preserves each commit's date so
`retention_days` still reads the truth. `max_snapshots` per project, `retention_days` and the
store's size cap all go through that one primitive.

**The unit is a working directory.** A snapshot of a single file is cheap and useless: what a person
wants back is the project the edit was part of. `workdir_for` walks up to the nearest marker
(`.git`, `Cargo.toml`, `pyproject.toml`, …); `/`, `$HOME` and its ancestors are refused as too
broad, so a file in an unmarked directory never turns the home directory into a "project".

**What keeps it cheap.** `new_turn()` clears the per-round dedup at the top of each iteration
(`runtime.rs`, next to the tool gate), so five `patch` calls in one directory in one reply cost one
snapshot. A snapshot stages into a throwaway index seeded from the ref tip and compares with
`diff-index --cached --quiet`: no change, no commit, no cost. `info/exclude` holds the exclusions so
`git add` never reads build output, dependency trees, VCS metadata, media, `.env*` or caches; a
directory over 50,000 files is declined, and a file over `max_file_size_mb` is excluded from the
pathspec *before* `git add` reads it — unstaging it afterwards would leave its blob in the object
store, which is the disk the cap exists to save. The per-project cap runs after every snapshot (one
`log`), and the store-wide sweep — retention, size cap, `gc` — is throttled by
`min_interval_hours`. A rollback's own `before rollback` snapshot defers that prune and sweep until
its `git checkout` is done (`#2225`), so the snapshot being restored cannot be the one the prune
drops.

**Why the agent-write ledger exists.** A safe restore has to tell "the agent's content" from "what
the person typed afterwards", and no file can answer that on its own. After a landed call,
`record_agent_write` stores the sha256 of what the tool wrote; `restore` in safe mode rewrites only
paths whose current hash still matches, and names the ones it skipped. An empty ledger (a store with
no recorded writes) falls back to restoring the tree, because the question has no answer there. A
symlink hashes as its target *string*, not the bytes behind it, so a link and the file it points at
cannot be mistaken for one another. The ledger write and the ref update both happen under one
`flock` per project, so two runs — or two threads of one run — cannot interleave either.

**Why a throwaway index per snapshot.** A long-lived per-project index drifts as soon as an
exclusion changes, and a stale index stages nothing while reporting success — the failure mode that
looks like "the net is on and there is nothing to catch". `read-tree <tip>` into a fresh index also
makes the no-change comparison honest.

**Reading one file back — and the bug that lived in it (`#1611`).** `Checkpoints::diff` answers
"what does this snapshot say about this path", for the checkpoints verbs and now for the surfaces.
Because the store deliberately keeps no index, `git diff <commit>` against an empty one reports
*every file the commit holds* as deleted; the first rewrite drawn in a chat would have been the whole
file in red, with the new copy as a second hunk. It `read-tree`s into a throwaway index first now —
the same trick a snapshot uses, for the same reason. `before_write` is the narrow question built on
it, asked *before* a write runs: `Absent` when the newest snapshot does not hold the path, `Diff`
with the store's own unified diff when it does, `Unknown` when there is no snapshot to ask (a first
turn, a disabled store, a path outside the project). Those three are not interchangeable — "nothing
was there" and "something was there" are different rows, and only the store can tell them apart.

**An empty store is an answer (`#1611`).** `take` stages the *whole project*, so a store with no
snapshot in it staged nothing when this call's own capture ran — and a file the store would have
staged, that is not there now, was not there then. Reading that as `Absent` is what lets the first
write in a fresh project draw `+394 −0` instead of a sentence; the reading it cannot make is a path
`excluded` skips (a `*.so`, a `.env`), which stays `Unknown` because such a file could have been
there all along. The test that pinned the old reading asserted the bug for a day: a suite can agree
with the code and both be wrong, which is why the surfaced behaviour is photographed from a real
run rather than inferred from green.

**The exclusion that is easy to miss.** The store lives under `state/`, which is inside
`~/.eclipse` — so a workspace that is the home directory itself would stage the previous snapshot's
packfiles into the next one and grow by its own size every time. `add_args` adds `:(exclude)` for
the checkpoint base whenever it lies inside the directory being snapshotted.

**Shape.** `[checkpoints]` is a new section, so `CONFIG_VERSION` moved 6 → 7 and
`tests/fixtures/starter-v7.keys` records the shape. `config migrate` adds the section at the
shipped defaults; `enabled = false` leaves no store and no branch behind.

## The interface: the one terminal mode it needs

The interface is an **inline viewport**, not a full-screen one: `init_with_options` with
`Viewport::Inline(LIVE_HEIGHT)` puts the terminal in raw mode and leaves the screen where it is. The
transcript is *printed* above that region as it finishes, into the terminal's ordinary scrollback —
the same place a command's output goes — and the live region holds only the turn still being written
plus the composer and the readout.

**The region is thirteen rows, and four numbers follow from it** (`#726`): region `13`, a list
box's chrome `LIST_CHROME = 3` (top border carrying the title and the count, the line under the rows
carrying the filter or the count of what did not fit plus the keys, and the bottom border), the
floor `LIST_ROWS = 7`, and the page's own bounds — `max-height: 45vh` for the model list, `280px`
for the command menu, which is where its ten-ish rows come from and is not part of this arithmetic.
The menu is not modal, so it gets `13 − 3 − 3 = 7` rows above the rule, the composer and the
readout; the picker owns the keyboard and may cover that band, so it gets `13 − 3 = 10` rows and
never shows fewer than seven. A list's rows are names first — every name a frame can hold — and
every row left over buys one detail line, top-down, which is why a five-model list is five rows and
a seven-route list in the same frame is seven names and three endpoints. That is what makes the wheel real: a notch scrolls the terminal's
history, because the history is the terminal's.

**`insert_before` scrolls a region; it never clears the viewport** (`#2570`). That call is what puts
a finished block into the scrollback above the thirteen-row region, and ratatui's default fallback
ends every insert with `Terminal::clear()` (`ClearType::AfterCursor` over the whole region) and a
blocking cursor query — so the bottom of the screen blanked and was repainted on every committed
block and every tail hand-over. The workspace dependency enables ratatui's `scrolling-regions`
feature (`Cargo.toml`), which routes the call to `insert_before_scrolling_regions`: `DECSTBM` sets
the rows above the region, `SU`/`SD` scrolls them, and the viewport is touched only by
`terminal.draw`. The pty test in `tests/cli.rs` asserts the run emits a scroll region and no
`ESC[J`.

**Tracing records do not go to the screen while the interface is up** (`#2566`). `main` installs
one subscriber for the process and its writer is `tracelog::Sink`: stderr normally, and
`<state>/log/tui.log` while `tui::run` holds the `ScreenGuard` from `tracelog::own_screen`
(dropped when the interface leaves, so an error line after exit still reaches the terminal).
Without it the default filter's `warn` records and `eclipse_core::runtime`'s `route pick: …` info
line were written onto the frame — ratatui only emits diffs against its back buffer, so the text
sat there until something else repainted those rows.

One terminal mode is enabled and one is deliberately not:

- **Without bracketed paste**, every newline inside a paste arrives as `Enter`, and `Enter` submits —
  a paste with a blank line in it becomes a queue of submitted prompts, each refused while a run is
  in flight. `EnableBracketedPaste` delivers `Event::Paste(text)` once, which is also the only way
  the terminal's own paste — `Ctrl+Shift+V`, `Ctrl+Shift+Insert`, right-click → Paste, whatever the
  terminal binds — can reach the composer.
- **Mouse reporting stays off** on purpose. It is the one switch that would take the terminal's
  selection, its menu and its clipboard away and make them this program's problem again; see
  [The terminal keeps the pointer](#the-terminal-keeps-the-pointer).

Printing and drawing cannot both be true of the same cell, so the transcript is append-only:
`view::finished_blocks` says where the finished lines end — the last block is held back while it is
still being written, because a line that is still growing would be printed once and then disagree
with the next frame — and `paint` prints everything between `line_offset_of(printed)` and
`line_offset_of(finished)` with `insert_before`, once. Nothing is ever reprinted, which is also why
there are no scroll keys left: the transcript above the composer is the terminal's, and its own keys
move through it. ↑/↓ are the **prompt history** again, which is what they were before any of this.

**The composer's height is the wrap, not a constant** (`#1302`). The line is soft-wrapped at the
pane width in cells — `prompt_rows`, the same cell arithmetic as `prompt_window`, because counting
`char`s is what put the cursor in the wrong place on wide characters (`#409`) — and the layout is
asked for that many rows (`Constraint::Length`), with the transcript above it holding `Min(0)`, so
the rows come out of the conversation on screen instead of off the bottom of it. The cap is
`min(10, frame / 3)`: ten is the largest share of a screen a prompt should ever have (a third of
thirty rows), and a third is the most it may take of a short one — in the thirteen-row inline
region that third is four rows, so the ten only binds on a taller frame. Past the cap the composer
scrolls inside itself (`top = cursor_row + 1 - visible`), which is why the cursor's row is the one
always kept, and why no newline is ever inserted: `Enter` still submits exactly what was typed. No
character is dropped or duplicated by the wrap, so the drawn rows and the line are the same text.

**A long answer is handed over while it streams** (`#837`). A reply is the one block that can grow
past the region: reasoning is folded to one summary row, and a tool call is a handful of lines.
It used to stay whole in the region until it finished, which meant a thirty-line answer was cropped to
the window's last nine rows for the whole run — the screen did not move, the head of the answer could
not be reached, and the moment the turn ended the finished block arrived in one jump. Now `paint`
gives the front of the still-growing answer to the scrollback as it arrives: `view::tail_chunk` cuts
the text at the line that will start the window (`view::wrap_spans`, the same walk `wrap` uses, so a
cut cannot disagree with the wrapping), prints it with the rule and the name in the first chunk only,
and records how many characters went. The region draws `text[tail_chars..]` and no head. When the
reply finishes, what is left of it is printed and only then does the block count as finished, so the
ordinary range starts after it.

The hand-over is measured in **characters**, not lines, and that is what makes it safe next to the
block watermark: characters survive a resize, and the printed chunk keeps the wrapping it was printed
at — the same bargain a shell's output makes. A short answer never triggers it (nothing is printed
part-way and then again whole), and `App::forget_tail` clears the count wherever the watermark moves.

**The watermark is a block count, not a line count** (`App::printed`), and that is the difference
between a place and a number. Two things change the height of what is already in the scrollback: `^T`
and a resize. A line count then points into a transcript rearranged around it — the printer starts
`N` lines into a list that has moved, so it prints again what was already printed (the duplicate
answer under a rule) and, once the count swings back, skips lines nobody saw. A block boundary does
not move, because blocks are never reordered; the boundary is turned into this frame's line offset at
print time and at draw time from the same function, so the printer and the window cannot disagree
about where history ends.

That alone would still let a `^T` change the height *behind* the boundary, so the fold state is
frozen too: `App::fold` records, per block, the `show_thinking` it was printed at, and
`App::freeze_printed` fills it in on the way out. `App::fold_for` renders a printed block at that
frozen state and only the unprinted tail follows the live flag — the same rule the code already
applied to a block that is still streaming ("a line that is still growing would be printed once and
then disagree with the next frame"), extended to "a block that has been printed is final". The
The consequence is honest and documented for the user: `^T` cannot open a block that is already in the
scrollback, because a terminal has no way to rewrite it. What it does instead is the one thing the
medium allows — `act` sets `App::echo` to the last printed, frozen-folded reasoning block that has
text, and `paint` appends `view::reasoning_echo` for it: a rule, a label, the
whole block, a rule. A copy, never a rewrite, and it sits after the transcript where an append
belongs. The block's own tail carries the difference — `^T shows it all` while it is still on
screen, `^T prints it below` once it is history — so the line never promises something the next
keypress will not do.

Reasoning is folded by default (`App::show_thinking` starts `false`), which is why the echo is not
an edge case: every block is printed folded unless the reader opened it first.

The watermark belongs to *this* transcript, so `App::clear_transcript` resets it to zero and drops
the frozen fold states whenever the list is replaced — `/clear`, `Ctrl+L`, `/new` and `/resume` all
go through it. Left to grow, it made a new session invisible: the painter took `skip(N)` of a list
shorter than `N`, so nothing new reached the scrollback until the new turn was longer than the old
session.

`App::take_paste` decides what a paste becomes: one line and under `PASTE_INLINE_LIMIT` characters
goes into the composer, anything else becomes a numbered chip (`[Pasted #1: 4 line(s), 96 chars]`)
with the text held in `App::pastes`. `expand_pastes` substitutes the chips back on submit, so the
model receives what was pasted, and `backspace` deletes a chip whole — a paste is one thing a person
put there. The mode is unset in `Terminal::drop` before `ratatui::restore()`, or the shell prompt
after the interface would paste escape sequences.

## The interface (`tui/`)

Two interfaces over one agent. `tui/` is the drawn one, used when stdin and stdout are
both terminals; `repl.rs` is the line-based one, used for pipes, scripts and `--plain`. They
share `status.rs` for the numbers and `commands.rs` for the slash commands, and every test drives
the REPL — so the TUI can be rebuilt without touching what CI verifies.

**Threads, not awaits.** The TUI thread owns the terminal and blocks on a channel; a second
thread reads crossterm events into that channel; each run is a task on the tokio runtime
reporting through the same channel. The reason is the composer: if the interface awaited the
model, a 30-second reply would freeze keystrokes. Instead the loop wakes on any of

| event | source |
|---|---|
| `Key` / `Paste` | the reader thread (`event::poll` with a 90 ms timeout) |
| `Agent(AgentEvent)` | the run's `on_event` callback, forwarded verbatim |
| `Done(Ok(id) \| Err(msg))` | the run returning |
| `Approval { tool, summary, reply }` | [`UiApprover`], parked inside `Approver::approve` |
| `ApprovalExpired(tool)` | [`UiApprover`], when the card's `[cli] approval_timeout_secs` runs out unanswered — the modal comes off the frame |
| `Question { asked, reply }` | [`UiApprover`], parked inside `Approver::ask` |
| `Store(session, read)` | a blocking store read the loop asked for: the plan, the children, the flare rows |
| `Tick` | the reader thread, when nothing happened |

`Tick` exists so the spinner turns and the elapsed time moves while idle-drawing is
otherwise suppressed: a repaint happens on any event, but on a tick only while something is
in flight. That keeps a static screen from burning CPU.

**Approvals are a channel, not a prompt.** `UiApprover` sends the request to the loop with a
`oneshot::Sender<bool>` and awaits the receiver; the loop shows a modal, and `y`/`n`/`esc`
sends the answer. The runtime thinks it is talking to any other `Approver`. A keypress that
is not an answer is swallowed while the modal is up — a stray keystroke must never approve a
shell command.

**Two kinds of card, one frame (`#1067`).** An approval and a `question` both own the keyboard,
so `App::offer_approval` and `App::offer_question` put a card up only when neither is showing and
queue it in `pending_approvals` or `pending_questions` otherwise; `show_next_card` drains the
approvals first, because a call is waiting on that answer. A queued card keeps its `oneshot`
sender, so the gate it belongs to stays parked for a person instead of resolving on a dropped
channel — and a dropped card resolves as `Decision::Defer`, never as `Answered::timed_out()`,
which is reserved for an expiry that actually happened.

**Layout is computed, not delegated.** `view.rs` wraps each block to the current width and
then windows the result, because the scroll offset depends on how many lines the transcript
occupies — which depends on the width. `Paragraph::scroll` cannot know that, so the wrapping
lives in `view::wrap` (tested: long words are cut, existing newlines survive) and the window
is a `skip`/`take` over the finished lines. `follow` pins the view to the tail until the
reader scrolls up with `⇧↑`/`PageUp`.

**An edit is the one block that draws more than its row (`#656`).** `patch` returns a unified
diff, and before this the TUI drew one line per call, the REPL flattened the hunk with `clip`, and
the dashboard put it in a `<pre>`. The parse lives in `eclipse_core::diff` and the three renderers
only choose colour and a cap: `view.rs` draws up to `app::DIFF_ROWS` tinted rows under the call
line (green add, red remove, dim context, and `⋯ N more line(s)` for the rest), `ui.rs` prints the
same rows to stderr uncut by `clip` (the `+`/`-` column stays when there is no colour), and the
dashboard is handed the parsed rows beside the result (`calls::change`) and paints them in a fold.
The one-line rule still holds for every other tool; the test that says so names the exception in
its own words rather than being deleted.

**The split that keeps it honest.** `app.rs` holds state and reacts to events and keys; it
does no I/O, which is why the transcript logic has unit tests: deltas growing one reply, a
tool result closing the *oldest* running call of that name (so a failure stays attached to
the call that caused it), a refused second submit while a run is in flight, an approval
owning the keyboard, `⌃D` quitting only on an empty line. `view.rs` is pure drawing.

Double-width glyphs are the trap here: a CJK character or an emoji — `電`, `⚡` — occupies two
cells, so anything measuring width by `chars().count()` will misalign. The bar's `█`, `░` and `│`
and the cache field's `↺` are all one cell each, which is what `unicode-width` reports for them.
The readout is composed from spans and padded with a computed gap instead of being right-aligned
by a widget, and the verification harness renders the screen through a small VT parser that
respects wide characters.

## Usage, timing and what the CLI shows

The provider reports what a request cost; the CLI renders it. Two layers, deliberately
separate so the dashboard can show the same numbers later without the CLI doing the maths.

**`usage.rs`** parses a response body (or a stream's final chunk) into a `TurnUsage`:

| Field | Source |
|---|---|
| `prompt_tokens` | `usage.prompt_tokens`, else `timings.prompt_n + timings.cache_n` |
| `completion_tokens` | `usage.completion_tokens`, else `timings.predicted_n` |
| `total_tokens` | `usage.total_tokens`, else prompt + completion |
| `cached_tokens` | `usage.prompt_tokens_details.cached_tokens`, else `timings.cache_n` |
| `prompt_ms` / `completion_ms` | `timings.prompt_ms` / `timings.predicted_ms` (prefill / decode) |
| `latency_ms` | measured around the request by the provider |
| `ttft_ms` | measured in the runtime, at the first streamed delta |

Two details that are easy to get wrong, and are covered by tests:

- **llama.cpp's `prompt_n` excludes the cached prefix.** The prompt is `prompt_n + cache_n`;
  reporting `prompt_n` alone understates the context by however much the cache saved.
- **`usage` wins over `timings`** where both are present, field by field — a server that
  reports both is not asked to agree with itself.

Nothing is inferred. A server that reports nothing yields `TurnUsage::default()`, and the CLI
prints `--` for each unknown field rather than `0`, which would read as "this turn was free".

**Where it travels.** `ChatProvider::take_usage()` on the trait (default `None`) lets
`OpenAiProvider` keep the last call's `TurnUsage` in a `Mutex` and hand it over without
changing the trait's return type for every provider. The stream accumulator keeps whatever
`usage`/`timings` chunks arrive into one body, so the streaming and non-streaming paths feed
the same parser. The runtime then emits `AgentEvent::TurnStats { usage, context_tokens,
budget_tokens, reading, report }` once per request — `context_tokens` is the estimate of the prompt
it actually assembled after trimming, which is the only number that reflects trimming. `#2517`:
`reading` is `Agent::context_reading`'s own `Reading` for that request and `report` is
`Agent::reasoning_report()`, both built on the run's task (the session pin in scope), so the web
`stats` frame and the stored cost row paint the run's route, window and effort — never a reading
taken before the run started on the lane's route. The web surface maps it to an SSE `stats` event;
the CLI intercepts it before the printer (the status line owns it) and folds it into a `Status`.

**The bar's arithmetic lives in `eclipse_core::contextbar`**, not in either front end (#264).
`short_tokens`, `bar`, `bar_marked` and a `Reading { used, denominator, marker }` with
`pieces(width)` / `text(width)` produce `ctx 12.3K/328K ██░░░░░░│░░ 4%`. `Reading::new` is the only
place that decides what the denominator is, so the three surfaces cannot drift: `Agent::
context_reading(used)` builds one from `context_window()` — the route's own
`provider.window_tokens`, else `[context] window_tokens`, when a person stated one, else the model's
advertised window (`#2171`, `#2438`) — and `context_budget()` (the *tripwire*,
which is a mark inside the bar and never its end). The dashboard used to divide by the rail — the
only number its `stats` event carried — so it drew `30.0K/279K` beside a terminal drawing
`30.0K/328K`, and the rail's own share of the window was drawn nowhere. `Reading::pieces` exists for
the two surfaces that colour: they take the numbers, the bar and the percentage and style them, and
no surface computes a percentage of its own. No denominator is `ctx 12.3K tokens · no budget` in
words, never a guess.

**`Status::effort` is the dial's answer, copied once per turn** (#264). `Dial::in_force_report(default)`
gives an `InForce { label, in_force, session, by_default, resolved }` — the `default` argument is
the route's declared default (`Reasoning::declared_default`, `#276`), so a file that says nothing
over a profile that declares `medium` reports `medium (this backend's default; config.toml sets
nothing)` instead of a level-less shrug. `Agent::reasoning_report()` and the full-screen
`App::effort_report()` both build it through `reasoning::report_for(dial, control, base_url)`,
which fills `resolved` from `describe_effort`, the provider profile's own sentence. The address is
an argument because it decides which off switch a route sends: a local Ollama is given
`{"think": false}` where the cloud takes `reasoning_effort: "none"`, and a report built without it
named the cloud's field for both (`#2103`). The plain REPL
refreshes it at the top of each turn and paints `effort high` (amber only while `session`);
`App::refresh_effort` does the same on every paint in the TUI, but re-asks the profile *only* when
the level, the origin or the override bit moved — the resolution clones a provider profile and the
tick is eleven frames a second. Nothing reads `[provider] reasoning_effort` for display: it stops
being the answer the first time `/reasoning` runs, which is exactly the state that used to be
invisible. `not sent` (`reasoning::NOT_SENT`) is the label when the next request carries no
reasoning field at all — an off-switch-only model, a model that does not reason, a backend nobody
described — and in that case `InForce::sentence()` prints the backend's reason alone, because
"not sent · on this backend: not sent: nothing asked" is one contradiction too many.

**`status.rs` (CLI) is pure formatting** over that data: `short_duration`, `budget_line`,
`Status::line`, `Status::detail`, `Panel::render`. All take a `Style`, so they are tested without a
terminal and render identically when colour is off. Two rules held in tests: the bar clamps instead
of overflowing (an over-budget prompt fills it), and a sub-cell fill shows a one-eighth block
because a real 0.2% must not look like zero.

Both the panel and the readout are gated on `Style::tty`, not on colour: piping the CLI into
a file keeps producing exactly the answer and nothing else, even with `NO_COLOR` unset.

## Security model

The threat model is a single trusted user on a machine they control, talking to a model
that may be wrong, manipulated by content it reads, or malicious. The controls are
policy gating (human approval), workspace confinement for file tools, limits on shell and
fetch, and a loopback-only dashboard. **They reduce risk; they are not a sandbox.**

### Tool policy

Each built-in tool has `deny`, `ask` or `allow` (`[tools]`). `deny`: not advertised and
dispatch refuses ("disabled by policy"). `ask`: the front-end `Approver` is consulted
with a one-line summary; a negative answer returns "the user declined to run" to the
model. `allow`: runs directly. Defaults: `read_file`, `search_files`, `write_file` and `patch` are
`allow` in `ToolsConfig::default()` — the workspace boundary, not a prompt, is what keeps them
honest — though the starter `config.toml` every install is written from (`SHIPPED_SPELLING`) answers
`ask` for `write_file` and `patch`, so a shipped install asks before it writes; `shell`, `fetch`,
`script`, `execute_code`, `delegate` and `memory` are `ask` (`memory` only asks when its write
is tainted; see below). The dashboard approver and the CLI approver both decline on anything but
an explicit approval (see below).

`plan` is the one built-in with **no key**: nothing in `ToolsConfig` names it and
`ToolRegistry` registers it unconditionally. Every other tool has a key because every other tool
does something to the machine; a plan writes one row in the store the session already owns — no
file, no network, no process — so a gate would have nothing to refuse, and a new `Policy` field is
exactly what `#586`'s family of preset bugs invites (a preset that forgot the key would silently
disable the list). `PlanTool::needs_approval` still answers `false` explicitly, so the registry's
question has one answer rather than a default.

### Argument types at the dispatch seam (`#1461`)

`argtypes.rs` repairs a call's argument types once, inside `ToolRegistry::dispatch_scoped`, on the
parsed `Value` and guided by the schema the tool publishes (`Tool::parameters`) — never by a guess
about the value. It runs **before** the `before_tool` hooks and before the approval gate, so the
payload a guard plugin reads and the `Pending.args` row a resumed run replays are the arguments the
call will actually run with. The rewrite is deliberately narrow: `"true"`/`"false"` in any casing,
`"yes"`/`"no"`, `"on"`/`"off"`, `"1"`/`"0"` and the integers `1`/`0` become a bool, a decimal
integer string becomes a number, and a string that *is* a JSON array or object becomes that
container for a field declared as one. **Anything ambiguous keeps its original value**, so the
tool's own check is the one that complains and names the field — `argtypes::bool_arg` — because a
pass that guessed would fix a silent `false` by introducing a silent rewrite in the other direction.
A value already of the right type is untouched, so a correctly-typed call behaves exactly as before.

### Memory taint (`#482`)

Because `MEMORY.md` is loaded into every later system prompt of the session, `memory` is
registered with `[tools] memory = "ask"` (the default) and `MemoryTool::needs_approval` gates
mutations (`add`, `patch`, `remove`) on **verbatim overlap** with tool results from the current
user turn (`TurnResults` in `tools_memory.rs`, cleared once at the start of `Agent::drive`):

- **Normalisation and 40-character rule.** Both the candidate text and each
  non-`memory` tool output from the current turn are normalised by stripping leading reader
  line-number prefixes (`^\s*\d+[|:]\s*`) and collapsing whitespace runs to a single space. The
  candidate text is every string field `patch` and `remove` write — `text` and the harness's
  `new_string` for the replacement, `old` and `old_string` for the entry being changed, because a
  name the verbs read is a name the gate has to read too (`#1917`). Any
  contiguous run of `>= 40` characters (`MEMORY_TAINT_MIN_RUN`) that appears verbatim in a tool
  result from the turn taints the call; `describe_call` then names the source tool, a 60-character
  clip of that result, and the overlapping span so the person approving can inspect it. A denied
  write fails before `MemoryTool::call` runs, leaving `MEMORY.md` byte-identical.
- **Window.** Only the current user turn's tool outputs count. Once the turn completes,
  `TurnResults` is cleared for the next turn.
- **Override and honest limit.** Setting `[tools] memory = "allow"` skips the taint gate
  entirely (and `"deny"` removes the tool). This is a verbatim copy detector, not an intent
  classifier: **paraphrase escapes it**, and that trade-off is deliberate so normal model prose
  never prompts.

### One root, and why not XDG

`config.rs::home_root` is `$ECLIPSE_HOME` or `~/.eclipse`, and *everything* derives from it:
`config_dir` returns the root itself, `state_dir` returns `<root>/state`, `profile_dir` returns
`<root>/profiles/<name>`, `state_dir_for` returns a profile's own `state/` (beside its config, not
inside the root's), and `memory_dir` returns `<root>/memory`. `--config` still moves the file
without moving what it is read from, which is why `config_path` is separate from `config_dir`.

XDG is deliberately not consulted, not even as a fallback. The XDG split is right for a desktop
application sharing a machine with other applications; an agent is one thing a person owns,
moves, backs up and deletes, and the property that matters is `tar`-the-directory. Honouring XDG
"when it is set" would be the worst of both: two roots, chosen by an environment variable nobody
remembers exporting. `ECLIPSE_HOME` is the one way to move it.

The memory files are the only semantic change: `AGENT.md`, `USER.md` and `MEMORY.md` used to sit
beside `config.toml` and are now in `memory/`. `context_files::Sources` takes one directory for
all three, so "where the agent's memory lives" has one answer instead of two.

`migrate.rs` moves an older install. Two properties make it safe to run automatically on the
first command after an upgrade: `plan()` is pure — `eclipse migrate --dry-run` prints exactly what
the automatic pass will do, because it is the same plan — and every step is a `rename` that skips
when the destination exists. It moves a fixed list of known entries and leaves anything else
where it is, naming it; a directory still holding something unknown is kept and said so, because
an empty leftover `~/.config/eclipse` is the confusion this exists to end while a non-empty one
is somebody's file.

`install.sh` installs into `<root>/bin` and symlinks `~/.local/bin/eclipse` there. The symlink
exists so PATH keeps working without a second location to remember; it is only overwritten if it
is already a symlink, and `--uninstall` takes it back only when it points into the root.

### The tool bridge (`script`, `execute_code`)

`tools_bridge.rs` listens on a Unix socket in a per-run 0700 directory under the temp directory,
exports the path as `ECLIPSE_TOOL_SOCKET`, and answers one JSON line per connection:
`{"name": …, "arguments": {…}}` in, `{"ok": true, "output": …}` or `{"ok": false, "error": …}` out.
`eclipse tool <name> '{json}'` is the client, so a program in any language reaches it — `curl
--unix-socket` would do in a pinch.

The point is that **a call through the bridge is a call**: it goes to `dispatch_scoped`, so the
named tool faces `disabled`, its policy, the hooks, the approval prompt on its own `describe_call`,
and the output cap. The bridge is a transport; the only thing it adds is that the caller is a
program. `call_id` is `None`, because call ids belong to model-issued calls and a hook matching
on them must not confuse a script's call with the model's.

Waiting is a `select!`, not a spawn: `Bridge::wait_serving` awaits both `listener.accept()` and
`child.wait()`, serving each request inline. That keeps the registry and the run scope *borrowed*
for the duration — no `Arc` back into the registry, no reference cycle. The stdout/stderr readers
are their own tasks (`tools::spawn`), so a child that fills one pipe cannot stop serving its own
requests.

`tools::spawn` is the split of `run_to_completion` into "start it" and "wait for it": one place
decides that a child gets no stdin, piped output, its own process group and `kill_on_drop`, and
both the plain wait and the bridged wait start there. Timeout, group kill and output formatting
are shared the same way, because `script`, `execute_code` and `shell` must not drift apart in what
limits they promise.

`path_with` puts *this* `eclipse`'s directory on the child's `PATH` first, before the inherited
`PATH` and the scripts directory (which is last, `#427`). Without it, a program can only call the
bridge if `eclipse` happens to be installed where the running binary is — true for an `install.sh`
install and false for `target/debug`, which is how this was found: a real model tried
`eclipse tool patch`, got "command not found", and fell back to one tool call per file.

`execute_code` runs the program from the **workspace**, unlike `script`, which runs from its own
directory. A script addresses its neighbours; inline code addresses the user's project, and a
program that quietly wrote `notes.txt` into a config directory would be a surprise. The file
itself is created `0700` with `O_CREAT|O_EXCL` so nobody else can read it while it exists, and it
is removed whether the run succeeded or not. Line one is the shebang — the one for `language`, or
the code's own when that names an interpreter this tool runs — and a flag set on that line is
written through `env -S`, because the kernel hands everything after the interpreter to it as a
single argument.

### Deferral: `tool_search`, `tool_describe`, `tool_call`

`[tools] deferred` marks an entry `deferred`; the descriptor keeps reporting it, `advertised`
becomes false, and `specs()` leaves it out of the request. Nothing else about it changes — the
policy, the source and the call path are the same, which is the whole design: deferral is a
statement about the *prompt*, not about permission.

`ToolRegistry::defer` runs where `disable` does — after everything is registered, because a
plugin tool has no name until plugins have loaded — and registers the three tools that reach the
deferred ones, **only if something was actually deferred**. A config that defers nothing pays no
tokens for three tools with nothing to reach.

**A pattern matches a name or a source** (`#351`). MCP tools keep the name the server published
(the `#373` rule), so they cannot be deferred by name; the only way to say "every MCP tool" is to
match the source label — `builtin`, `plugin:<name>`, `plugin:mcp:<server>` — which is what
`plugin:mcp:*` does, and that is the shipped default in `config::default_deferred`. A *source*
filter that matches nothing is a filter over an empty set, not a typo, so `defer` exempts a pattern
carrying a `:` from the unknown report — `plugin:mcp:*` on a box with no MCP server must not warn
on every run — while `note_*` or `shellish` matching nothing is still reported as a mistake. The cost is visible
on the other side: `doctor`'s `tools` check builds the same registry through
`runtime::registry_for`, sums `name + description + parameters` per source, and warns once a source
other than the built-ins adds more than 4000 chars or the total passes twenty tools — the built-ins
are the baseline this build is designed around, so a stock install prints the number as an `ok` and
nothing else.

**A `defer-heavy` set, and why it is two lists and not one** (`#2714`). The schema block is the
largest thing in a fresh request — 7.67x the whole system prompt on a stock install (22 tools,
29,900 bytes on the wire against 3,896 chars of prompt) — and `eclipse tools list` now prints a
`BYTES` column so "defer this one" is a decision a person can make instead of a guess.
`eclipse context show` prints the total. What that column buys is a list you paste into
`[tools] deferred`; what it must **not** be is one list, because a stock install does not have most
of the tools a loaded box does — measured on an empty `ECLIPSE_HOME`, 15 of the author's 24 heavy
tools are absent.

- **Stock list** (present in every install; 7 tools, measured −14,240 of 31,220 bytes = −45.6%
  before the three deferral tools' own 1,814 bytes, −39.8% after):
  `cronjob_manage`, `flares`, `docs`, `session_search`, `skill_manage`, `script`, `plan`.
- **Plugin list** (added only where the plugin is installed): `generate_music`, `generate_video`,
  `generate_image`, `speak`, the five `browser_*`, the three `worker_*`, `transcribe`,
  `transcribe_file`, `audio_understand`.

The per-turn tools stay advertised: `read_file`, `shell`, `write_file`, `patch`, `search_files`,
`execute_code`, `fetch`, `memory`, `skill_view`, `skill_search`, `view_image`, `diagnostics`,
`process`, plus `web_search` where a plugin provides it, and the three deferral tools. A wrong
defer costs one extra `tool_search` turn, which is why the starting set avoids what a working turn
leans on. This is a **config list the operator edits, never a forced default**: a box whose plugin
lane *is* the work must not have `generate_video` hidden, and deferring touches no part of the
trust model — `tools.rs::defer` sets `deferred = true` on an entry that keeps everything else.

`tool_call` dispatches through `ToolRegistry::dispatch_scoped`, the same funnel the loop uses:
`disabled`, `deny`, `before_tool` hooks, the approval prompt on the *inner* tool's
`describe_call`, `call_scoped`, the output cap, `after_tool`. It gets the registry from
`CallScope`, which `dispatch_scoped` fills in with `&self`; the alternative — a tool holding an
`Arc<ToolRegistry>` that owns the tool — is a reference cycle in the place where a leak would
keep every plugin alive. It refuses `tool_call` as a target, the one name that would nest
without bound.

Search is keyword over whole words: the query is split into words (camelCase read as its own
words, so `llm__GetDateTime` answers "time") and stop words are dropped unless a tool *name* uses
the word — "off" is grammar in "turn off the lights" and the whole verb in
`intent__HassTurnOff`. Four tiers: whole query in the name; every query word in the name; every
query word across the combined name, description and parameter descriptions; and *some* query
words. Within every tier,
matches are ranked by inverse-document-frequency score, with a name match counting three times, and
ties broken by tool name. The fourth tier exists because of an
observed failure: asked for "edit file", a tool whose description says "text file" matched
nothing, and a model that gets nothing concludes there is nothing. A listing shows the first
sentence, capped at 100 characters — it is for scanning, not reading.

### `patch`: one or more edits, atomically

`patch` is the same side effect as `write_file` with a smaller blast radius: it takes either a
single `old_string`/`new_string` pair or an `edits: [{old_string, new_string, replace_all?}, ...]`
array (`#3242`) and applies all non-overlapping hunks in one atomic write, one format pass, and one
LSP sync. It exists because the alternative — re-emitting a whole file to change a line, or
spending N sequential turns and N `rustfmt` passes on one file — wastes output tokens and risks
drifting anchors between hunks.

Four rules, in `tools_patch.rs`:

- **All or nothing, no overlaps.** Every edit is matched and validated against the original file
  before a single byte is written: more than one match without `replace_all` is an error naming the
  line numbers, a missing or overlapping edit names the failing edit index, and zero bytes touch
  disk so there is never a half-applied patch. "Several" (`replace_all`) is counted leftmost-first
  and non-overlapping, like `str::matches`: a needle of repeated lines that would match again
  inside the match before it (`x\nx\n` in `x\nx\nx\n`) is one match, not two — and the walk that
  applies them can never meet a hit that begins before the one it just applied (`#367`).
- **Exact first, then indentation-blind.** When the verbatim match fails, the text is looked for
  line by line with `trim()` on both sides — a model re-indenting a block it quoted from a read
  is the commonest near miss. The span is cut to the needle's shape, so a needle without a
  trailing newline does not swallow the file's newline and cannot join two lines. The result
  says the match was relaxed.
- **Combined byte cap before allocation.** `MAX_BYTES` (4 MiB) bounds both the input file and the
  combined spliced output across all hunks before allocating (`#843`, `#3242`).
- **Written through `replace_file`**, the temp-and-rename helper, so a crash mid-write leaves the
  old file.

`skill_manage patch` calls the same `hits()` and `splice()`: two tools that edit text must not
end up forgiving different things. It also reads the harness spellings (`old_string`/`new_string`)
beside its own (`#1833`), because one harness that asks for a different name on each patch surface
teaches a model to retry a refused call forever — and `str_arg` now says *which* field and *which*
kind it wanted, so a number where a string belonged is not reported as a field that is missing.
An error that names the wrong problem is worse than a bare one: it sends the model to the place
that is already right.

### Workspace confinement (`read_file`, `search_files`, `write_file`, `patch`)

`confine` joins the requested path to the workspace root, normalises it lexically (so
`..` is resolved), finds the **deepest existing ancestor** with `symlink_metadata`,
canonicalises it (resolving symlinks) and requires the result to lie under the
canonical workspace root. This rejects `..` traversal, absolute paths outside the
workspace, symlinks that point out, and **dangling symlinks** (writing through a
symlink whose target does not exist yet). `read_file` additionally requires a regular
file, valid UTF-8, and reads at most `max_output_bytes` (+1 byte to detect truncation).
`write_file` creates missing parent directories and writes the content; there is **no cap
on content size**.

`write_file` has **one extra root**, the scripts directory, so the agent can write the
programs the `script` tool runs. A path is tried against the workspace first; failing that, if
it lies lexically inside the scripts directory (as configured or as canonicalised), the
directory is created if it does not exist and the path is confined against the directory's own
canonical form, with the same `..`, symlink and dangling-symlink rules. Anything else is
refused with a message naming **both** roots. This is not a hole in the workspace: the
directory is the user's own config directory, and the approval prompt for such a write says
"(scripts directory)". `read_file` has no such root, because the agent can read a script with
`shell`. `write_file` does not set the executable bit; the agent runs `chmod +x`.

`search_files` is confined by the same function and for the same reason, once per call: a
`path` argument goes through `confine`, so a walk cannot start outside the workspace, and the walk
itself **does not follow symlinks** — `confine` already refuses a path that leaves, but a walk that
follows links can leave and come back, and "the file is in the workspace" is worth keeping a
property of the path rather than of what it points at. Inside the walk it is bounded three ways,
each reported in the answer rather than applied silently: `limit` matches (50) or files (100),
with `offset` paging; `MAX_ENTRIES` (50 000) directory entries; `MAX_FILE_BYTES` (2 MiB) and a NUL
sniff on the first 8 KiB per file. The output is stopped inside the tool at `max_output_bytes`
minus a margin, so a page ends on a whole match and says which cap it hit instead of being cut
mid-line by the registry's truncation.

The matcher is `regex-automata`'s `meta::Regex` — the engine the `regex` crate wraps, already in
the tree as a transitive dependency, so the tool costs no new code to build. Patterns are applied
**one line at a time**: `(?m)` and a pattern spanning two lines do nothing, which is documented in
the tool's own description rather than left to be discovered.

Confinement is a check-then-use: a time-of-check/time-of-use window exists if something
else swaps a path component for a symlink between the check and the open. This is not
mitigated and not tested.

### `shell`

- `#2407`: a command whose output says it wanted a password (`a password is required`, `a terminal is required`, `no tty present`, ...) raises a masked secret prompt through `Approver::ask_secret` (TUI, dashboard card, Telegram reply, REPL raw mode; unattended runs decline with a sentence). An answered secret is held in memory, keyed by the run's session id, and fed to the retry's stdin; a `sudo` at a command position is rewritten to `sudo -S -p ''` (and `-n` dropped). The secret never enters the transcript, the session store, a tool result or a log. A deferred prompt returns `ToolError::Deferred`; a decline keeps the original output plus the refusal sentence.
- Runs in the workspace root with stdin closed (null). `childenv::scrub` calls
  `cmd.clear_env()` and copies back only its allow-list — `PATH` (widened by
  `loginpath::path_floor`), `HOME`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `TMPDIR`, `TMP`,
  `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ` — so nothing of Eclipse's own environment, the provider
  key above all, reaches the child. On top of that it is given `ECLIPSE_SCRIPTS_DIR` and the
  scripts directory last on `PATH` (see below for the allowlist exception).
- **`cwd`** (optional): the directory to run in. It is resolved (relative to the workspace
  root, symlinks followed) and accepted only if it is a directory inside the canonical
  workspace root, inside the canonical scripts directory, or inside the canonical directory of
  a skill that loads, found at call time through the same roots as the prompt index. A broken
  skill's directory does not count. Anything else is refused with the `cwd` given, what it
  resolved to, and why. This exists so a skill's own `bash scripts/backup.sh` runs as written;
  it is **not** a sandbox, because the command itself can `cd` anywhere the user can, which is
  what `ask` and the allowlist are for.
- **Scripts on `PATH`**: the scripts directory is put last on `PATH` and named in
  `ECLIPSE_SCRIPTS_DIR`, so a script the agent wrote is a bare command *unless* a real command
  has the same name (`#427`). When
  `shell_allowlist` is set the directory is **not** put on `PATH`, only in the variable: the
  allowlist resolves its program through `PATH`, and a script named `git` would otherwise run
  in place of the allowed one. The allowlist constrains `shell` only; `script` has its own
  policy.
- **No allowlist** (default): `sh -c <command>`; anything the user can do.
- **Allowlist** (`tools.shell_allowlist`): the command is rejected if it contains any of
  `` ; & | < > $ ` \n ( ) \ " ' * ? ``; otherwise the first whitespace-separated token
  must equal an allowlist entry exactly and the program is executed **directly** (no
  shell, resolved through `PATH`). Arguments are unrestricted, and `#2665`/`#2676`: `git` and `find`
  are not allowed entries at all — `git` runs hooks or script files from the tree
  (`Refusal::RunsHooks`) and `find` runs its arguments, or a flag's value, as a command
  (`Refusal::Launcher`), so `#2609` refuses both **at load**. An entry that names a
  program whose flags are a command — an interpreter (`python3`), a launcher (`env`, `xargs`,
  `find`, `sudo`), a package manager (`npm`, `cargo`), a hook runner or a destructive tool — is
  **refused at load** by `tools_allowlist::check_list`. Nothing inspects the arguments: this is
  the cheap half that closes the outright hole, not a shell parser (`risk.rs` reasons out why
  this tree will not write a second bash).
- **Timeout** (`shell_timeout_secs`): on Unix the child is started in its **own process
  group**; on timeout the group gets `SIGTERM`, a 2-second grace period, then `SIGKILL`.
  A guard also `SIGKILL`s the group if the run is cancelled/dropped. A child that calls
  `setsid`/`setpgid` to leave the group escapes. On non-Unix targets only the direct
  child is killed. A per-call `timeout` (whole seconds) shortens the ceiling and is capped by it;
  a wrong type or zero is refused. A steered message during a foreground `shell` call stops the
  child the same way and returns what it printed so far (`#2378`).
- **Background jobs** (`#2378`): `background: true` starts the command in its own process group
  outside any per-call cgroup, drains its output through the same bounded `Drain`, and records it
  in a per-registry `ProcessTable`; the call returns a job id (`p1`, `p2`, …). The `process` tool
  (`list`, `status`, `wait`, `kill`) reads that table, and `kill` sends `SIGKILL` to the group and
  every descendant. The table lives for the Eclipse process; a restart drops it. Jobs are not
  attached to a turn's cgroup, so `shell_isolate` still wraps their launch but `cgroup.kill` on a
  foreground call returning does not reach them.
- **Output cap**: stdout and stderr are each capped at `max_output_bytes`; when the cap is
  hit the reader pipe is dropped, so a child that keeps writing gets `SIGPIPE`. Result
  format: `exit code: N`, `stdout:`, `stderr:`, with `[truncated]` notes.
- **The drain cannot outlive the call** (`#368`). Reading ends at pipe EOF, and EOF is when the
  *last* holder of the write end closes it — so a background process the command started
  (`sleep 1000 &`) kept a returned child's drain open for as long as it lived, and the turn with
  it. The output of a finished child is complete the moment it is reaped, so a still-quiet pipe
  after half a second is abandoned: what was read is returned with a sentence saying so, and the
  reader is dropped, which closes our end. Under `shell_isolate = "process"` the namespace usually
  ends the holder first, which is why the stall only showed where bubblewrap was missing.
- `[tools] shell_isolate` decides what a command can touch and consume: `off` (a plain process,
  no cgroup), `process` (the default — a private PID namespace plus a per-call cgroup v2,
  filesystem unchanged) or `fs` (the same namespace and cgroup plus `/` read-only, a fresh `/tmp`,
  the workspace and scripts directory writable, `shell_isolate_hide` emptied — or, for a file,
  bound over with a zero-byte file — and the network optional — bubblewrap, refused if it is
  missing).
  Hides are resolved before they are compared with the workspace, so a symlinked home cannot make
  a hide erase it, and a hide that cannot be applied is reported rather than dropped in silence
  (#552). A hidden *file* is bound over with an empty file rather than `/dev/null`: bubblewrap
  remounts that bind `ro,nosuid,nodev`, and a character device on a `nodev` mount answers `EACCES`
  on `open` instead of reading as `EOF` — so the device made a hidden file fail to open, which
  breaks the programs the hide exists to starve (`git` for `~/.git-credentials`, `eclipse` itself
  for its `.env`) rather than leaving them with nothing (#903). `doctor` warns when a hide covers a
  file the binary reads at startup, because an agent-run `eclipse` then starts without those values
  and reports a missing key rather than a hidden file.
- **Per-call cgroups v2 (`cgroup.rs`, `#242`)**: probed once at startup inside `Sandbox::new`
  (checking `/sys/fs/cgroup/cgroup.controllers`, `/proc/self/cgroup`, writable `cgroup.procs` at
  the LCA, delegated `memory` and `pids`, and a temporary leaf with writable `memory.max`,
  `pids.max`, `cgroup.kill` and `cgroup.procs`). When available, each `shell`, `script`,
  `execute_code` and `!command` invocation creates a leaf directory (`eclipse-call-<pid>-<seq>`),
  writes `memory.max` (`[tools] shell_memory_max_mb`, default 4096 MiB, clamped to the current
  scope's own `memory.max` when placed under a shared ancestor), `memory.swap.max = 0`
  (best-effort so swap cannot mask OOM), `memory.oom.group = 1` (best-effort so the whole call
  cgroup dies atomically), and `pids.max` (`[tools] shell_pids_max`, default 512, clamped the
  same way). A `pre_exec` hook writes `"0"` to the already-opened `O_CLOEXEC` `cgroup.procs`
  descriptor before `execve`, so ceilings hold from the first instruction with no spawn race. On
  exit, `Running::finish` reads `memory.events` (`oom_kill`, `oom_group_kill`) and `pids.events`
  (`max`) before writing `"1"` to `cgroup.kill`, waiting for `cgroup.events` `populated 0`, and
  removing the leaf directory — so any double-forked daemon reparented to init is gone by PID
  before the call returns, and any hit ceiling is named in the tool result. Timeouts and dropped
  futures likewise stop the call with `cgroup.kill` instead of walking `/proc`. Without a
  writable cgroup v2 hierarchy (or on non-Linux hosts), execution falls back to the process-group
  and `/proc` descendant walk, no memory/pids ceilings are enforced, and the result carries one
  sentence naming the missing mechanism. Still not a complete sandbox: there is no CPU quota or
  seccomp filter. One `Sandbox` value is built per registry and handed to every tool that starts a
  process — `shell`, `script` and `execute_code` — so `plan()`, `refusal()` and `enter_cgroup()`
  live in one place (#550).

### `fetch` and SSRF classification

- Only `http`/`https` URLs. The host is vetted by `netguard`:
  - IP literals (v4 or v6) and `localhost`/`*.localhost` are rejected outright;
  - the name is resolved (with a timeout) and **every** resulting address must be public,
    otherwise the request is refused;
  - the vetted addresses are **pinned** into the HTTP client (`resolve_to_addrs`), so
    the connection cannot be re-resolved to a different address (DNS rebinding between
    check and connect).
- Blocked IPv4: `0/8`, `127/8`, `10/8`, `172.16/12`, `192.168/16`, `169.254/16`,
  `100.64/10`, `192.0.0.0/24`, documentation ranges, `198.18/15`, multicast and `240/4`
  and up. Blocked IPv6: unspecified, loopback, IPv4-mapped (judged by the embedded IPv4),
  IPv4-compatible `::/96`, NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`), 6to4 `2002::/16`,
  Teredo `2001::/32`, documentation `2001:db8::/32` and `3fff::/20`, ULA `fc00::/7`,
  link-local `fe80::/10`, site-local `fec0::/10`, multicast. There is no allow-list
  override.
- **Redirects are not followed** (`redirect::Policy::none()`). A `location:` line is
  reported in the result and the model has to request the new URL, which goes through the
  same checks.
- Timeout `fetch_timeout_secs`. Body read bounded: `max_output_bytes`, or up to 8× that
  for HTML that will be converted (so the visible text is not starved by markup); the
  final output is truncated to `max_output_bytes` with `[response body truncated]`.
- Output format: `status: ...`, optional `location: ...`, optional `note: ...`, blank
  line, body. HTML is converted when `fetch_html = text` (or per-call `"raw": false`) and
  the response is HTML (content-type `text/html`/`application/xhtml…`, or the body starts
  with `<!doctype html`/`<html` unless the content-type says json/image/audio/video);
  `"raw": true` returns the markup. A note `HTML converted to approximate plain text` is
  added on conversion.
- `html` conversion: drops `script`, `style`, `template`, `svg`, `noscript` content and
  comments; decodes named and numeric entities; block elements become paragraphs, `li`
  becomes `- `, `br`/`tr` become line breaks, `pre` is preserved; links become
  `text (href)` except for `#`, `javascript:` and label-equals-href links. No JS, no CSS,
  tables are flattened. Malformed HTML is tolerated, not repaired.
- A `cfg(test)`-only hook (`allow_internal`) lets tests hit loopback servers; it is not
  compiled into normal builds.
- It is classification of what the *model* asks for, nothing more: no content scanning,
  no allow-list, and the fetched text goes straight back into the model context, so a
  hostile page can attempt prompt injection (the approval prompt for `fetch` is the
  mitigation).
- **No proxy, by construction.** `http.rs` calls `.no_proxy()` on both of the clients it builds
  (`get`'s and a redirect hop's), so `HTTP_PROXY`/`HTTPS_PROXY` in the environment is never
  consulted: the connection goes to the addresses `netguard` classified and `resolve_to_addrs`
  pinned, which is what the IP pinning describes.

### `web_search`: a client for an instance you already run (`#644`)

- One `GET <url>/search?q=…&format=json&pageno=1&safesearch=N`, plus `categories` and
  `time_range` when the section or the call sets them. No key, no engine of its own, no public
  fallback: the feature is a client for a self-hoster's SearXNG, not a search backend.
- **Reach is `Anywhere`.** The URL is the user's config, not a model-chosen target — the same
  reason the update notice may point at a LAN mirror. The model chooses the query only. `fetch`
  stays `Public` because there the model does choose the URL.
- The tool is registered only when `[search] url` is non-empty. A URL that does not parse is a
  problem for `doctor` and the dashboard's problems pane, never a start-up failure.
- An answer is rows: `N. title`, the URL, the snippet, `published …` when the engine sent one; a
  hit with no URL is dropped. Rows go through the registry's output cap and the `redact-secrets`
  hook like every other result.
- A non-2xx is an error naming `[search] url` and the URL; a 403 adds the sentence about
  `format=json` and `search.formats`. A zero-result answer says `no results for "…"` and names the
  instance, because an empty list is a fact about the query, not about the instance. The URL those
  sentences name is redacted by the same `config::redact_url` rule `[browser]` follows (`#2177`):
  `[search] url` may carry basic-auth userinfo or a secret-named query parameter, and the tool
  description quotes the address too.
- `probe(base, timeout)` is the same request `setup` and `eclipse doctor` make, so the three
  cannot disagree about what "the instance answers" means. `doctor --offline` skips it.
- **No `web_extract`.** `fetch` already turns a page into text, has a policy and a timeout, and a
  result URL is exactly what it takes; a second tool would be a second implementation of the same
  `GET`. The tool's description says "read one with `fetch`" instead.

### Provider requests

Every provider call is bounded by `provider.timeout_secs` (default 120 s) as a *silence budget*:
a connect timeout and a per-read idle timeout, so a stream that stalls that long fails and a reply
that keeps arriving is never cut. The API key is sent only as a bearer header to the configured
`base_url` and is redacted in `Debug`/`config show` (the code has no logging layer). Every failure
message names the address through `printable_url`, and the deepest cause with it: a configured URL
can carry a credential in its userinfo or in a secret-named query parameter, reqwest's own sentence
prints the whole address, and the paths where it surfaces are the ones nobody chose — a body that
drops mid-read, a stream that drops after its headers (`#1700`, `#1789`).
Error bodies from the provider are truncated before being shown: a non-2xx body (`HttpFailure`)
keeps 600 characters, and an unreadable 2xx (`Response`) keeps 300.

### CLI approvals

`TtyApprover` writes `? Allow <tool>: <summary> [y/N]` to stderr and reads one line from
stdin; only `y`/`yes` approve, and end-of-input declines. `-y` swaps in `AllowAll`.
Untested: what happens to an `ask` tool when stdin is not a terminal beyond "EOF
declines" (a pipe whose next line happens to be `y` would approve). Tool names, arguments
and results are passed through `sanitize` before being printed so model output cannot
inject terminal escape sequences — including the `approve --list` rows, which are the text a person
reads immediately before typing `--all`: a newline in a path would otherwise print a second,
invented row, and an escape sequence would redraw the screen (`#588`).

## Install marker, upgrade and the update notice

**The marker.** `install.sh` writes `<state>/install.json` (atomically, after the binaries are in
place; `--dry-run` only says it would):

```json
{"channel":"source","prefix":"/home/u/.local","workspace":"/home/u/eclipse",
 "commit":"<git rev-parse HEAD>","installed_at":"2026-01-01T00:00:00Z","build":"release",
 "version":"0.2.0"}
```

`channel` is `source` for a checkout and `release` for an unpacked tarball, and the script
decides by what is in its own directory: two executables beside it and no `Cargo.toml` is a
release tarball (it installs those binaries, reads `VERSION`, skips cargo). `prefix` is where the
binaries went. **`workspace` is recorded rather than derived from the prefix**, because the two
are unrelated: `--prefix` says where binaries live, not where the sources are, and guessing a
checkout from a binary path is how an updater pulls into the wrong repository. `commit` is HEAD
of the checkout, or `null`: only when the script's directory *is* the top of a git work tree (a
tarball unpacked inside someone else's repository must not record that repository's HEAD), and
always `null` for `release`. `build` (`release`/`debug`) lets an upgrade reinstall the profile
that was installed. `version` is what `--version` prints without the `v`, written by both
channels: it is the field a release install compares a tag against. The state directory is the
plain one, never a profile's: an install belongs to the machine user. `--uninstall` removes the
marker, the cache and the `.old` copies with the binaries; `--purge` removes the state directory
anyway.
`InstallMarker::load` returns `None` for a missing file (a state the caller explains) and an
`Error::Parse` naming the path for a file that is there but not understood.

**Why `upgrade` does not call `install.sh --no-build`.** `--no-build` skips cargo and installs
whatever is in `target/`; after `git pull` that is the *old* build, so it would reinstall the
old version and call it an upgrade. `upgrade` runs `install.sh --upgrade --prefix P [--debug]`
instead: it builds (`--locked`), then installs, under `set -e`, so a failed build leaves the
old binaries untouched. `--upgrade` additionally skips creating a config (otherwise an absent
`config.toml`, for instance with `ECLIPSE_CONFIG` pointing elsewhere, would make the script run
`config init`) and the PATH/next-step hints, and rewrites the marker.

**The path** (`upgrade::run`). `load_marker` turns the marker into a record or a refusal that
names the path, and the binary under `<prefix>/bin` has to exist before either channel does
anything. A `release` record is handed to `release::run` and never touches git. A `source` record
needs `workspace` and an `install.sh` in it
(`locate_checkout`). Then, in order: not a git checkout; **dirty tree** (`git status --porcelain
-z --untracked-files=no`; files named; for `--check` a stderr warning instead); **held lock**;
**the branch** (`followed_branch`): `git rev-parse --abbrev-ref HEAD` must equal `main`, the one
branch the one track names, and the refusal names what it found, what it follows and the command
that switches — the ref comes
from `[update] track`, never from `@{u}`, so a checkout parked on a feature branch (which has an
upstream of its own) cannot become an update channel nobody chose; `--dry-run` **fetches** (a
read — the same GET `--check` makes) and says it did, names the commits it would take
(`git log --oneline -n 20 HEAD..origin/<branch>`, capped and counted), then prints the
`merge --ff-only origin/<branch>` and `install.sh` lines it would run and stops — nothing that
changes anything runs and the checkout does not move (`#3018`: it used to print `fetch` in the
plan and not make it, so it could not say what was new); `git
fetch`; the ref has to exist (`rev-parse --verify origin/<branch>^{commit}`, refused by name when
the remote carries no such branch or is not called `origin`); the list; `merge --ff-only
origin/<branch>` (only if the checkout is behind, and named explicitly so it does not depend on the
branch's upstream being configured); `install.sh --upgrade`. The
list is capped at 20 and always prefixed with the true count. "Current" means nothing to pull
*and* the marker's commit equals HEAD, so a pulled-but-not-rebuilt checkout (a failed build, a
manual `git pull`) still counts as behind, and the list then runs from the installed commit.
Git is the only process it starts besides `install.sh`; there is no `git2`.

**The held-run check is a lock, not a snapshot** (`#3018`). `no_run_in_progress` asked once, so a
run that started a moment later was not stopped and the binary it was running from was replaced
underneath it. The upgrade now holds an `UpgradeLock` (`.upgrade.lock`, one per sessions
directory) for the whole swap, and a run about to pin its session asks
`session::upgrade_in_progress` — the same question from the other side, so neither can slip
through the other's check. It is a dot-name, so `validate_id` refuses it and `held_locks` never
reads it as a run; the guard unlinks its own file on drop and the OS releases the `flock` if the
upgrade dies, so a crash cannot leave runs permanently refused.

**The release channel** (`release::run`). Same entry point, different question: `update::fetch_release`
asks `[update] releases` (default `api.github.com/.../releases/latest`) with the same `http::get`
SSRF policy as the notice — `Reach::Public` for the built-in URL, `Reach::Anywhere` for a URL the
user wrote. `parse_release` reads `tag_name`, `html_url` and the assets, and picks the one whose
name ends `-x86_64-unknown-linux-gnu.tar.gz` plus `SHA256SUMS`; the URLs come from the answer
rather than from a template, which is what makes a mirror a mirror. A release with no Linux asset
is refused with the asset names it does carry, and so is one whose tarball name is not a single
plain file name: the name is joined onto the work directory and the fetch creates that path before
the digest is read, so `../`, a separator or an absolute path would write outside it (`#1061`).
The check is `update::is_one_file_name`, asked at parse time and again in `release::download`.

Then four checks, in this order, each of which leaves the install untouched when it fails:

1. **SHA256.** `sha256sum` (coreutils, through `Runner`) against the digest `SHA256SUMS` gives for
   that exact file name. A mismatch prints both digests. The digest is not computed in-process:
   hand-written hash code is one more thing to get wrong, and a missing `sha256sum` is a named
   error rather than a silent skip.
2. **Shape.** `tar -xzf` under `<state>/upgrade-<pid>/`, then the single directory it must contain,
   then all three binaries (`eclipse`, `eclipse-web`, `eclipse-gateway`) at its top level — checked
   before any of them is copied.
3. **Identity.** The *unpacked* `eclipse --version` must print `eclipse <the tag's version>`. This
   is the check that catches a wrong-platform or truncated tarball, and the one that would catch a
   mirror serving something else under the right name.
4. **Swap.** Every binary is copied to a staging name beside its target (`.eclipse.new`), then each
   is `rename`d over its target — atomic on one filesystem, so no moment has no binary. Every
   `<name>.old` is taken *before the first rename*, not as each target is reached, so a backup that
   cannot be kept is a refusal while the install is still whole rather than a swap already under way
   with nothing to put back; and it makes "did this target exist" a fact about the install rather
   than about a `.old` an earlier upgrade left lying there. Replacing is three renames and cannot be
   atomic across them, so a failure there puts the install back before returning: a target that was
   there is restored by renaming `<name>.old` over it, and a target the swap *introduced* is removed
   — it was not in this install before, and leaving it is a mixed set with an extra binary. If that
   undo also fails, the error names the binary still carrying the new version instead of reporting a
   clean rollback that did not happen.

The record is rewritten last, atomically, with `version` set and `workspace`/`commit` null, and it is
the commit point: a record that cannot be written takes the swap back with it. An upgrade that died
before this line is still reported as the version it replaced; an upgrade whose *record* failed with
the new binaries already in place would be reported as up to date for ever, which is the one state
nothing on the next run can see. The record it replaces is copied to `install.json.old` before the
swap, beside the binaries' `.old` copies, because a rollback that restores the files but not the
record leaves an install whose marker names the version it no longer runs — and `upgrade` then
answers "already up to date" for that version for ever. The scratch tree
is removed on both paths (the failed download is deliberately left for inspection). `--check`
asks the question and stops; `--dry-run` asks it (it must, to know the tag) and then prints the
plan without fetching an asset. An up-to-date install answers "already up to date" for both and
stops there: the config migration that an ordinary run performs when no binary moves does not run
behind a plan's back (`#601`).

The skills a release tarball ships are copied into `<prefix>/skills` and a name that is already there
is left alone, so that copy is staged beside its destination and renamed only when the tree is whole:
one killed half-way used to leave the directory that the skip test then honoured on every later
upgrade, and a skill a release shipped was never installed again (`#1298`).

**No runtime inside the runtime.** The download and the release question run on a
current-thread runtime of their own, on a scoped thread, so `release::run` stays synchronous
inside the `#[tokio::main]` that called it. `eclipse upgrade` is a batch command that starts
nothing else, so the cost of blocking one thread is a non-issue; building a second `block_on`
inside the existing runtime is what would panic.

**Majors ask.** A tag whose major differs from the installed one prints the pair and the release
page and wants a `y`; with no TTY it refuses instead of assuming. That refusal is what keeps a
cron-driven upgrade from silently crossing a breaking change.

**The lock.** A run holds a per-session advisory `flock` on `<sessions>/<id>.lock` for its
duration (`Agent::run`). `session::held_locks(dir)` probes each `*.lock` with a non-blocking
*shared* `flock` (never creating a file, never waiting) and reports the ones that refuse, with
the holder pid from the file. `upgrade` scans the configured sessions directory, `<home>/state/sessions`
and every `<home>/profiles/*/state/sessions` — a profile keeps its own `state/` beside its config,
so the scan starts from the **root**, not from the default profile's state directory (`#376`).
"this workspace" is read as "this install, any profile", since a binary is shared by all of them. A config that fails to parse only narrows
that list; it never stops an upgrade. Non-unix builds report none. The probe is a snapshot: a
run that starts a moment later is not stopped.

**The notice** (`update::Check`). `Check::start` makes no request when `[update] check = "off"`,
or there is no marker, or the marker cannot answer for its own channel (`Installed::of`: a commit
for `source`, a version for `release`). Otherwise it reads `<state>/update.json`
(`checked_at` — the last *attempt*, so a down server is not retried until the period is up —
`latest`, and `notified`), returns the notice line if the cached `latest` is news and has not
been shown (recording `notified` first: once per commit), and, if the cache is due, spawns the
refresh in the background. `Check::finish` lets it land, bounded by `RELEASE_TIMEOUT` (20 s, the
slowest of the two questions). So the line comes from
an earlier run's answer and a run never waits on the network for it. "News" is `latest !=
installed` unless the recorded checkout has `latest` as an ancestor of the installed commit
(`git merge-base --is-ancestor`), so an install ahead of the public branch is not told to
update backwards. A `release` install compares versions instead: `latest` holds the tag the last
answer named (`v0.3.0`), and news means `Version::parse(latest) > installed`. A cached value that
is not a version — a commit id from before the install was a release, a captive portal — is not
news, not an error. The request is `http::get` with a 2 s limit: `Reach::Public` (full SSRF
vetting) for the built-in GitHub URL; `Reach::Anywhere` for a user-set `[update] remote`, which
the user named and may be a LAN host. Which built-in URL is `latest_question`'s one decision:
`commits/main` for the one track `release`, and a set
`remote` wins over it — that function is the only place the track becomes a URL. That is also
the one place the tool does network I/O that
is not a provider call or a tool: `Fetch` calls the same function. The answer is parsed as a
bare 40/64-hex body or JSON with `sha` (`Accept: application/vnd.github.sha` returns the
former); anything else is a failed check and is not cached. Failures are never printed. A private
repository answers `404` to this unauthenticated `GET`, so a private `[update] remote` stays
silent — one failed attempt per period, never a retry per run. The default URL is the public
repository and answers normally. `upgrade --check` is the way to know: it runs `git fetch` in
the checkout with the user's credentials, and it does not go through this URL.

**The badge** (`update::behind`, `update::Watch`). The notice is an event and `notified` is what
keeps it to one line per answer; a badge is a comparison, so it is not gated by anything but
`latest` vs `installed` — the same two rules (the ancestor check for `source`, `Version` ordering
for `release`: build metadata after `+` is dropped from the whole tag before the `-` is read, so
`0.24.5+build-1` is `0.24.5`, and a dot-separated candidate segment that is all digits compares as
a number, so `rc.10` is after `rc.2` — `#1073`), factored out into `behind(marker, cache) ->
Option<Behind>` so the CLI, the
dashboard and the gateway cannot disagree. `Behind` carries both numbers as a reader would write
them (`0.2.0` / `v0.3.0` for a release, two seven-character commits for a source install) and
`line()` renders `↑ 0.3.0 available · eclipse upgrade`. `Watch` is the state directory plus the
`[update]` section; `read()` is the badge and `snapshot(now)` is the dashboard's JSON, which
reports `behind: false` when the cached answer is older than `STALE_AFTER_SECS` (a week) even if
the comparison still says otherwise — a surface that cannot refresh what it shows must stop
claiming it. `check = "off"` short-circuits both before any file is opened, so a cached answer
from before the switch cannot bring the badge back. The TUI holds a `Watch` and re-reads it once
a second on its tick, which is how an answer that lands a second into the run reaches the screen;
the REPL reads it at startup and on `/status`; the dashboard reads it per request. Nothing is
cached in memory, because two small file reads are cheaper than a staleness bug.

**The gateway's tick** (`update::refresh`) is the same question from a long-lived process: if
`is_due`, record the attempt (`checked_at` before the request, so a down server or a killed
process does not make the next tick ask again), ask, and write `latest` into the cache every
reader already reads. It returns `Outcome::{NotDue, Current, Behind, Failed}` so the caller can
log without re-reading, and it never installs anything. Because it writes the same `update.json`
as `Check`, a CLI run right after a gateway tick does not ask.

## The gateway (`eclipse-gateway`)

A separate crate and binary: `eclipse-web` is a library (router, `AppState`, startup) plus a
thin dashboard binary; `eclipse-gateway` depends on that library, serves the dashboard's
routes unmodified, and merges its own on top. One pid, one unit (`eclipse-gateway.service`,
`Restart=always`), and two credentials with different jobs: `web.auth_token` for machines, a
username and password for people.

### The dashboard's sign-in (`#266`)

The dashboard used to have one credential: a 64-character token pasted into a box labelled
"Token". That is a key, not a login — no user, nothing to say who signed in, nothing a password
manager can fill, and one string to share between two people and `/v1`. So `eclipse_core::auth`
adds the human door, and the token stays as the machine one.

**`Credentials` is one enum, and both halves are checked the same way.**

```rust
pub enum Credentials {
    Password { user: String, hash: Stored },  // ECLIPSE_WEB_USER + ECLIPSE_WEB_PASSWORD_HASH
    Token,                                     // no hash: the migration case, still signable
}
```

`resolve(lookup)` takes a closure rather than reading the environment itself, so the caller
decides the order — process environment first, then `.env`, the same precedence the config loader
uses for `${ECLIPSE_WEB_AUTH_TOKEN}`. `check(user, secret, token)` treats `secret` as the password in
one variant and the token in the other, which is why the login handler has no branch: an install
that has not set a password is not a second code path, it is the same path with one fewer
credential.

**Both halves are computed before either is looked at.** The username is compared with
`token::constant_time_eq` and the password is derived in full; then `user_ok & pass_ok` — `&`, not
`&&`. Short-circuiting here would make an unknown username measurably cheaper than a wrong
password, and the fastest way to enumerate valid usernames would be a stopwatch. `check` also
returns false for an empty secret before doing anything, because a hash that somehow matches the
empty string is not a sign-in.

**The hash carries its parameters.** `pbkdf2-sha256$600000$<salt-hex>$<digest-hex>`:

- **600,000 rounds** of PBKDF2-HMAC-SHA256 — the OWASP figure for this construction. The point is
  not that SHA-256 is weak; it is that a password is low-entropy and the defence is making each
  guess expensive. A stolen `.env` with a single-round hash is a wordlist away from the password.
- **The number is in the string**, and `verify` uses the *stored* count, so raising `ITERATIONS`
  later is a re-run of `eclipse web passwd` for new hashes and does nothing to old ones. Nothing to
  migrate, no flag day.
- **A fresh 16-byte salt from `getrandom`** per hash, so two people with the same password do not
  have the same line in the file.
- **Strict parsing, by name.** Wrong field count, an unknown scheme, non-numeric or absurd
  iterations (outside 1,000–100,000,000), an empty salt, a digest that is not 32 bytes, non-hex —
  each is a distinct error string. A lenient parser would turn a typo in `.env` into "wrong
  password" on every attempt, which is the least debuggable failure a login has.

**Why `ring`.** It is already in the tree through `rustls`, it resolves as a direct dependency
under `cargo build --offline` (nothing new is fetchable here), and `ring::pbkdf2::verify` compares
in constant time. `getrandom` was already a dependency of `core::token`.

**Failure modes are chosen, not inherited.** Three states and what each does:

| `.env` | Behaviour |
|--------|-----------|
| no hash | `Credentials::Token` — the token form, exactly as before. **This is the migration path** and it must keep working until somebody runs the verb. |
| hash, no user (or the reverse) | startup fails, naming the missing variable and the verb |
| hash that does not parse | startup fails with the parser's own reason — **never** a silent fallback to the token |

The last row is the one worth defending: a dashboard that downgraded itself to a shared token
because of a typo would be a security decision taken by accident. `eclipse doctor` reports the
middle states as well — a `warn` naming the verb while the token is still the only door (warn and
not note, because `doctor` only prints a `fix:` line from `warn` up), a `problem` when the hash
cannot be read — because nothing else in the install would ever mention that it never migrated.

**The page is one document in two shapes.** `login.html` takes `{{AUTH_MODE}}` into `<body class>`
and `{{AUTH_INTRO}}` as the paragraph above the form; CSS hides the user row in `token` mode and
swaps the field's label between "Token" and "Password". The server decides the mode — a page that
guessed would be guessing about a credential. In password mode the fields carry
`autocomplete="username"` / `"current-password"`, which is most of the point of having two fields
at all.

**One answer for every wrong credential.** "Wrong user or password." in password mode, "Wrong
token." in token mode — never which half was wrong. The throttle is unchanged and still runs
*before* the comparison, so a locked-out guess costs nothing: four free attempts, doubling up to
five minutes, HTTP 429 with the seconds remaining.

**`POST /login` accepts both shapes.** `LoginForm` has `username`, `password` and `token`, all
`#[serde(default)]`. A password wins when present, so the old form (and anything scripted against
it) still signs in, and an empty `<input name="username">` cannot 400 into a blank page.

**`eclipse web passwd` writes the file, and only that.** `core::auth::write_env_vars` reads `.env`,
replaces every occurrence of the named keys (`export KEY=` included) and appends what is missing —
it does not rewrite the file, because `.env` holds this install's other secrets and `config init`
already refuses to clobber one for that reason. The write goes through `config::write_private`
(`0600`). The password is read with `libc::termios` echo-off behind an `EchoOff` guard that
restores the terminal in `Drop` — a `return` on an I/O error must not leave somebody's shell looking
broken — or from stdin when there is no TTY. The verb refuses a username with whitespace, quotes or
`#` (it would need quoting, and getting the quoting wrong makes `.env` say something else) and a
password under 8 characters, and it prints the path and the two variable names, never a secret.

| Method and path | Auth | Behaviour |
|-----------------|------|-----------|
| `POST /v1/chat/completions` | bearer | OpenAI-shaped completion: the bearer token is checked as middleware, before the body is buffered (an unauthenticated caller is a 401 `auth_error` whatever its body holds, and a bad body from a caller that does hold the token is a 400 `invalid_request_error`), flattened conversation, fresh session, `DenyAll` approvals,
the last message's `image_url` parts carried as pictures (a picture on an earlier message is named in the flattened text rather than dropped; a part that is not a `data:` picture is a 400), `n` other than 1 refused (400), `max_completion_tokens`/`max_tokens`/`model` accepted and ignored (not mis-mapped), bearer = the same `web.auth_token` as the dashboard, the scheme matched case-insensitively per RFC 7235 (`#425`); the reply carries **no `usage`** (a whole agent run is not one completion's tokens) and always `finish_reason: "stop"` (nothing here can tell a provider-truncated reply from a finished one, so it never invents `length`). `#2999`: `stream: true` is a real SSE answer (`data: <chunk>` frames, a final chunk carrying `finish_reason`, then `data: [DONE]`; `ReasoningDelta` streams as nothing, and a mid-stream failure is a final `data:` error frame because the status line is already 200; `stream_options.include_usage` puts the run's own `TurnStats` on a chunk of its own); the caller's `tools` are passed through to the run and **never executed by Eclipse's registry** — a call naming one comes back as `tool_calls` with `finish_reason: "tool_calls"` (a name Eclipse already has is dropped, not shadowed); `tool_choice` is applied as the turn's patch, `none` withholding Eclipse's own tools too |
| `GET /v1/models` | bearer | `#2999`: what the endpoint serves, in the OpenAI model-list shape (`{"object":"list","data":[{"id":…,"object":"model","owned_by":"eclipse"}]}`), the model in force first when the endpoint lists nothing; 401 without the bearer and 503 when no provider is configured |
| `GET /api/update` | cookie | the dashboard's badge, from the same `update.json` and `install.json` the CLI reads: `{installed, latest, behind, checked_at, channel}`, `behind` false when the answer is a week old or `[update] check = "off"`. Read-only — a `POST` to the path is a 405, and a badge is not an upgrade button |

**Layering detail.** `eclipse_web::app::routes(state)` applies the login and origin layers to
the dashboard routes only; a layer applied before a merge does not reach what is merged after
it, so the gateway layers `guard_local_origin` onto its own sub-router before merging. Both
halves therefore refuse a non-loopback `Host` and a foreign `Origin`. The API sub-router carries
two more: the bearer check as a middleware (`api::require_bearer`), because the handler's check
runs after its `Bytes` extractor has already buffered the request — an unauthenticated caller with
an oversized body used to be answered `413` by the limit instead of `401` by the token — and
`DefaultBodyLimit::max(CHAT_BODY_LIMIT)`, the same ceiling the dashboard's chat route takes, so a
legitimate base64 picture is not refused by axum's 2 MiB default on an endpoint that never had a
limit of its own.

**A failed run** (`#394`) is answered by its class, not by its `to_string()`: a provider failure is a
502, a refusal the core words (`Error::Vision`, `Error::MaxIterations`) keeps its sentence — 400 and
502 respectively, because a refusal is not a server error and a caller cannot act on "internal" — and
anything of this process's own (a store, a config, a file) is a 500. The text that says *where* —
the endpoint, the model server's body, a path on this machine — goes to the gateway's stderr only.
Both the live failure and the classification are covered: the mapper has its own test, and a backend
that does not answer drives the route and asserts the address is not in the reply.

**Background work** (`crates/eclipse-gateway/src/schedule.rs`): a minute probe of the provider
(`provider::advertised_context_window`, 2 s) cached on `AppState::model_probe` so `/healthz`
is a read. The probe asks the route a run would use — `Agent::selected_config()`, with that
route's own `api_key` — because `[provider].api_key` belongs to the default route, and sending it
to a fallback host every minute is a leak as much as a wrong answer (a routes-only config used to
be reported unreachable for a key it never had). Both halves are read **per tick** (`#2027`): the
agent comes from `AppState::agent()` and the config from the file, so a route or a provider
written while the process runs is what the next probe asks, and a gateway booted with no provider
probes as soon as one is configured instead of never starting the probe at all. `update::refresh` every `[gateway] check_interval_hours` (and once at startup, which
is a file read when the cache is fresh), logging the verdict and never installing; and an hourly
sweep of the sessions `/v1/chat/completions` left behind (see below).

**The API's own sessions.** `POST /v1/chat/completions` drives a real run, and `run_checked`
appends every turn — there is no stateless path through the loop, and building one would mean a
second loop. So the endpoint calls `SessionStore::begin_api` with a fresh id *before* the run:
`append` creates an untagged row (`origin 'native'`) when none exists, so a row that is not tagged
first can never be told apart from a conversation. With the tag, three things follow from one
column: `--continue` skips it (`newest_session` drops `subagent` **and** `api`), the listing can
tell a headless call from a conversation, and `prune_api_sessions(cutoff_ms)` — run by
`spawn_session_prune` at startup and hourly, for `[gateway] api_session_ttl_hours` (default 24,
`0` = keep) — deletes exactly those rows. The sweep reads `AppState::store` and nothing else
(`#2026`): it used to return before spawning when `AppState::agent()` was `None`, so a gateway
started without a provider never pruned, even after one was configured at runtime. A script polling the endpoint therefore reaches a steady
state instead of growing `sessions.db` forever, and a pinned session is never swept. Both hour counts
multiply with `saturating_mul` (`#396`): a value large enough to overflow wraps in a release build, and
`2**57` hours wraps to exactly zero milliseconds — a "keep forever" that would delete every API
session on the next tick.

That tag is a precondition, not a courtesy: a call whose `begin_api` fails is answered 500 and does
not run (`#395`). The alternative is a run whose row is created by the loop's own `append` as an
ordinary conversation — out of the sweep's reach and indistinguishable from one a person had. Note
that a *uniformly* broken store fails both statements, so the leak needs the failure to clear between
them; the guard is what makes the invariant hold in that window.

### Telegram bot adapter (`crates/eclipse-gateway/src/telegram.rs`, `#509` slice 3)

The Telegram adapter runs inside `eclipse-gateway` alongside the dashboard and `/v1`, driven by
`[bots.<name>]` (`adapter = "telegram"`, `token_env = "<VAR>"`). No second runtime and no second
session store: every matched message runs on the bot's existing `Arc<Agent>` from `AppState::bots`
and reuses `SessionStore::lane_session(<name>, <chat>)` (`#1494`, `#1672`) — the conversation this
chat is pointed at, or an `origin = "bot:<name>"` row of its own, adopted or minted and pointed at
in the same transaction.

**One registry per process, N+1 agents (`#1325`).** A bot agent is a second `Agent`, and the ordinary
constructor builds a plugin registry — so `Agent::for_bot` used to start every `[[mcp]]` server a
second time, one fleet per declared bot, each with its own initialize, its own schema in memory and
its own `docker exec` into whatever container it fronts. A registry belongs to the **process**:
`Plugins::clone` shares the map of started servers, so `Agent::for_bot_on` hands the bot the
registry the human's agent already built, `Bots::build` takes it as `Some(&Plugins)`, and
`with_bots`/`reload_runtime` pass `agent.plugins()`. `None` is the old behaviour, kept for a caller
with no registry to lend. The consequence to hold on to: one `reload_runtime` restarts one fleet,
however many bots the config declares.

**What is connected, and what is not (`#1324`).** The dashboard is served by the gateway, so the two
endpoints it can honestly report are itself: the page (`http://<addr>/`) and `POST /v1/chat/completions`
behind the bearer token. The **CLI is not an endpoint**: `eclipse` builds its own agent in-process and
talks to the provider directly, and the only thing it ever asks the gateway is
`gateway install|status|restart`. A surface that listed `cli` as a lane would be describing an
architecture this program does not have.

`GET /api/status` answers with the process's own birth certificate — `pid`, `started_at_ms`,
`uptime_secs`, `endpoints`, `lanes` — behind the page's cookie, because a lane's name and its last
error describe what this machine is doing (`#425`'s rule); an anonymous caller gets `/healthz`'s one
word. Every number is something the process already knows: uptime is its own clock, and **`restarts`
is `NRestarts` read once at startup** (`status::restarts_from_systemd`), because a process cannot know
how many times it has been replaced and forking `systemctl` per page load would be one fork per tab.
No unit to read is `null`/`unknown`, never `0` — "nobody could tell me" and "nothing restarted" are
different answers.

**A lane writes its own row.** `status::Lanes` is a map the poller thread updates (`polling` after a
`getUpdates` came back, `retrying` on the wedged/error path, `failed` when it could not build its
client), and the page reads the same map. The page does not probe Telegram — a second poller is an
HTTP 409 — and it does not read the journal. The **age** is part of the row for a reason: a word is
written by a thread that can die, so `polling 40m ago` is the line that catches a lane which stopped
answering while still claiming to be well.

**Secrets stay in `.env`.** `Config::validate_bots` rejects a literal `token` key in `config.toml`
and requires `token_env` to match `[A-Za-z_][A-Za-z0-9_]*`, never echoing the rejected value.
`Config::bot_token` resolves `token_env` from the process environment first and `cfg.dotenv` second
(matching `auth::Credentials` and `mcp::Spec::token`). Because Telegram's Bot API puts the bot token
in the URL path (`/bot<TOKEN>/getUpdates`), every error passes through `reqwest::Error::without_url()`
and `sanitize(text, token)` before reaching stderr or `LaneStatus` — including the download path
(`getFile`, its body parse, and a broken chunk stream) and `post_media`'s own refusal, because an
`ingest` note is not only logged: it is prepended to the prompt, so an unscrubbed one would put the
token in front of the model and could be echoed back into the chat (`#1959`).

**Lanes and the single-lead rule.** `build_lanes` groups declared `adapter = "telegram"` bots by
their resolved token into one `LaneSpec` per distinct token — one poller thread and one `getUpdates`
offset, avoiding Telegram's HTTP 409 conflict when two bots share a token. Single-lead routing
(`select_lead`) is owned by the lane and returns `Option<(String, String)>`, making it impossible by
construction for two bots on one lane to both answer a single message: a solo lane routes all
messages to its lone bot, whereas a shared lane routes only when addressed (leading `/name`,
`@name`, `name:`, `name,`, or earliest word-bounded inline `@name`) and stays silent otherwise.

**Commands are answered, not prompted (`#1095`).** A line that names a row of
`eclipse_core::commands` is resolved against `Front::Telegram` before the agent sees it
(`lane_command`), and served by `eclipse_web::verb::serve` — the dashboard's own handler, so the
two fronts cannot drift; the table's `Front::Telegram` marks are pinned to `Front::Web` plus the
one row the lane answers itself (`/resume`) by a test. `/help` answers
`commands::help(Front::Telegram)`, a command the lane lacks answers
`Command::unavailable_in`, and a slash line the table does not know is refused rather than
forwarded (the dashboard made the same call in `#254`). The address
parser asks the table before it reads `/word` as a bot name, so a bot called `status` still
serves `/status`, and `/help@bot_username` loses its target before it is parsed.

**One conversation is one order (`#1960`).** A turn is queued on its `(bot, chat)`, and that
queue's worker runs one at a time, so `lane_session` and the turn itself see the updates in the
order they arrived. It used to be a `spawn` per update, which is not an order: `/resume` was
answered inline in the poll loop ahead of a turn already spawned, and two messages in one chat
could open and resolve a session in either order. The poll loop still never waits for a turn
(`#868`) — queueing is a lock and a send. `/stop` is the one line that does not queue: it is sent
to end the turn a FIFO would put *ahead* of it, so the command runs in the poll loop and only its
answer goes through the queue, behind that turn's own last message. A turn that is still queued
when a shutdown is signalled is dropped where it stands (`#2141`): the lane thread that owns the
poll loop is already gone, so nothing it painted or downloaded could be waited for.

**A lane holds a pointer, not a derivation (`#1494`).** `lane_pointers(bot, chat, session, at_ms)`
is `(bot, chat) → session id` — the key the standing grants already use (`(bot, chat, tool)`), so a
DM and every group the same bot answers are separate conversations. `SessionStore::lane_session`
answers it: the pointer when it names a row that is there and not archived, otherwise a row of this
chat's own, and it writes the pointer before returning. `#1672`: falling through to
`bot_session(<name>)` gave every chat of one bot the same transcript while each chat kept its own
`(bot, chat)` grants, so a DM and a group read each other's history and `/new` in one filed the row
the other was talking in. The first chat to speak **adopts** the bot's conversation no chat is on
yet — one chat keeps the transcript it already had — and a row some chat points at is never adopted
by another. It is written by
`/resume` in the lane (`resume_in_lane`): no screen, so no picker — `1..N` of
`SessionStore::list_all` with the empty rows dropped (`#1494`: the same list a person reads
everywhere, and a row with no messages is not a conversation yet — the lane's own row exists from
its first command and would otherwise push every real conversation down a number), with age, size,
label and id, and `<n|id>` to point this chat there. Resuming a filed row un-files
it, because `filed: <id> — /resume reaches it` is a sentence the lane already writes and a
conversation nobody can see is not reached.

**The dashboard's bots pane reads conversations; it does not mint them (`#1494`).**
`POST /api/bots/<name>/open` answers `SessionStore::bot_conversation` — the same `SELECT` as
`bot_session` without the `INSERT` — and `{"session_id": null, "why": …}` when the bot has not spoken
yet, which the pane's `read` button prints. `clear` archives what exists and leaves the next row to
the lane's first message, and `rename` answers 409 rather than naming a conversation that does not
exist. Before the front decided who answers, opening a bot had to create its conversation for the
click to mean "talk to it"; now the dashboard answers whatever it opens, so a row created here is an
empty line nobody ever talks in — the tab used to leave one behind on every open and every clear.

**`/new` files only what the lane owns (`#1494`).** `SessionStore::owns_bot_row` is the test:
`origin = bot:<this bot>`. Pointed at a person's `native` row, `/new` drops the pointer and archives
nothing — no card, because there is nothing to confirm — and the grants for the chat go, since
"for this session" was answered about a conversation the chat is leaving. Its own row still takes
the `#1462` card, and the press drops the pointer with the row it filed. Its own row with **no
messages in it** is the same kind of pointer (`#2138`): nothing is filed, but the pointer is dropped
and the grants go, because a `/new` that only promised a new session left the next message back in
that empty row with its approvals still armed.

**Membership (`#1095`).** `getUpdates` also subscribes to `my_chat_member`, and every such
update becomes one log line and never a turn: `membership_note` says whether the chat may be
answered, because a chat id the allowlist lacks cannot be discovered from outside the chat.

**Buttons (`#1095`, `#1143`).** `getUpdates` subscribes to `message` and `callback_query`. A
press is acknowledged with `answerCallbackQuery` before the press does any work — Telegram spins
the client until it arrives, and its window is seconds while `press` can spend more than that on
the network; the card carries the outcome afterwards. A press is never treated as a prompt. A
provider press is acknowledged before `models_on` is asked, and a `✖ Close` sends its `deleteMessage`
only once the answer has gone out (`#2198`), so neither network call sits on the way to the
acknowledgement that stops the spinner.
`answerCallbackQuery`, `editMessageText` and `deleteMessage` go through the same retry policy
`sendMessage` has (`attempt`/`call_with_retry`: three tries, `retry_after` honoured), because a
429 used to be a plain failure for all three. `SendMessagePayload` carries `message_thread_id`, so a forum topic
gets its answer in the topic, and `parse_mode = Markdown`, which is dropped and retried when
Telegram answers `400 can't parse entities`: a parse failure costs the formatting, never the
reply. Which field a `400` costs is read from its description (`#2136`): a deleted `reply_to`
(`message to be replied not found`) drops the quote and keeps the markdown, because clearing the
mode first spent the retry on a field that was never wrong and left the next attempt quoting a
message that no longer exists.

**Cards and presses (`#1095`).** A reply is a `LaneAnswer`: words, or words with an inline
keyboard. A card that expects a press registers a `PendingCard` under a short random token
(`CARDS`, one map for the process) holding the bot it belongs to and what its buttons mean —
the route names, or the model list *as it was drawn*, because re-reading the endpoint between
the card and the press could renumber what the person is looking at. A press carries
`"<token>:<choice>"` in `callback_data` (well inside Telegram's 64-byte cap), takes the entry,
and is then either applied or stale: a second tap finds nothing, which is what a double tap
in a chat looks like. The card is rewritten with `editMessageText` and its keyboard emptied, so
the transcript keeps what happened instead of a menu that no longer means anything. `/model`
is the first user of all this, and it acts on the bot's agent (`Agent::model`) rather than the
dashboard's — a chat changing the model it answers on, which `verb::serve` alone cannot express.

**The gates are cards too (`#1095`).** `TelegramApprover` holds the run's `Lane` (client,
token, chat, thread) and asks through the same `PendingCard` machinery the model picker uses:
`CardKind::Gate` carries a `oneshot::Sender<usize>`, so the run *waits* rather than polling a
store. The approval card is three buttons on one row — `✅ Allow`, `🟢 Allow for this session`,
`⛔ Deny`; `question` is one button per option plus `Decline`,
and a `multi` question is answered with one label because a chat has no way to collect several
presses before the loop moves on. `can_ask()` is `true` now, so a judge (`[cli] approval =
"smart"`) has somewhere to escalate to; `answer()` reports `Decider::User` only when a press
arrived, which is `#848`'s distinction kept while the lane gained a way to ask. The deadline is
`GATE_SECS` (a field on `Lane`, so tests spend a second): on expiry the card is taken out of
`CARDS`, rewritten to say it expired, and the verdict is a policy refusal — fail-closed, but
said in the chat. A cancelled run leaves the same way (`#1140`): the card is owned by a guard
whose `Drop` takes the entry out and rewrites the message, so `/stop` cannot leave live buttons
under a call that will never run.

**Attachments, both directions (`#1095`).** In: `TelegramMessage` reads `photo`, `document`,
`video`, `audio` and `voice`; `fetch_file` does `getFile` and then GETs
`<api_base>/file/bot<token>/<file_path>` — the same spelling for the public API and a local
`--local` server, which is why the lane needs no second base URL. A picture goes through
`ImagePart::from_data_url` (base64, and the constructor checks the bytes really are the type
the URL claims) into `RunOptions::images`, which `#346` already carried for the dashboard —
the lane simply never had a picture to give it. Everything else is written to
`<temp>/eclipse-telegram/<chat>/<message_id>-<name>` (`message_id` is the only thing in an
update that is unique per chat, so two files cannot collide). Ingest runs *inside the turn*,
after the chat allow-check, so a slow download cannot hold the poll loop (`#1138`), and it never
fails a turn: a dead download is one line in the prompt. Two bounds make it safe to run there
(`#1139`): a `file_size` Telegram declared past the ceiling is a note and no request at all, the
body is streamed chunk by chunk against a hard ceiling rather than buffered whole, and the chat's
inbox is pruned to its oldest-files-out bound before the new file is written. Out:
`deliver::files`/`deliver::strip` — the same rule the dashboard uses (`#1050`) — decide what
is sent and what the prose says; `delivery_of` decides *how* (`#1174`), from
`audio::sniff_media` first and the extension only as the fallback, because a speech route that
answers WAV to a request for MP3 has already made a name a lie once (`#1071`, `#1154`). A picture
goes as `sendPhoto` under 10 MB. Speech goes as `sendVoice` — the round player — which the Bot
API takes only as Ogg/Opus, so anything else is converted by `to_voice_container` on
`spawn_blocking` through `ffmpeg` (already this tree's tool for pictures) and a box without it, or
a container that will not convert, still leaves an audio file instead of a download. MP3/M4A goes
as `sendAudio`, anything else as `sendDocument`; never `sendVideo`, which re-encodes on some
clients. `duration_field` adds the length `audio::duration_seconds` reads from the container,
because Telegram draws `0:00` on a clip it has to guess.

**One picker per conversation (`#1095`).** A card that carries a `CardSlot` — the pickers, not the
gates or the questions — is drawn through `card_slots()`, keyed `(bot, chat, api_base)`: the next
`/model` in that chat takes the previous card's message id, drops its token out of `CARDS`, and
`editMessageText`s the same message instead of sending a second one. If the edit fails (older than
48 hours, or deleted by hand) it sends a fresh card rather than nothing. `✖ Close` carries
`<token>:x`, and a press on it deletes the message through `deleteMessage` and takes the slot and
token with it. The `api_base` in the key is what keeps two lanes in one chat — and two tests in one
process — from redrawing each other's cards.

**A press re-tokens the card, so the slot has to follow it (`#1127`).** Every press that redraws a
step — a provider press, a `Back` — mints a new token, and the buttons now on screen carry it. The
slot's token is rewritten with it (`retoken`), and `✖ Close` resolves the message through the
conversation (`bot`, `chat`, `api_base`) instead of searching `card_slots()` for a matching token.
Both halves used to be wrong at once: the slot went stale on the first `Back`, so `Close` found no
message to delete, said "closed" anyway, and left the card on screen with buttons that could do
nothing — after which `/model` kept editing that dead message instead of drawing a picker. A
`Close` on a card that has already gone answers "closed" rather than "no longer live", because a
second press on a button that did what it offered is not a fault, and a card that has been
*answered* (a model picked) gives up its slot, so the next `/model` sends a fresh message. On the
model step `⬅ Back` and `✖ Close` share the last row: both leave the step, so they are buttons
rather than two more models in the list, and the arrow is part of the label (`#1128`). The provider
step keeps `✖ Close` alone — there is nothing above it to go back to.

**Standing grants (`#1095`, `#1145`).** The gate offers three choices in one row
(`keyboard_rows`, because a decision reads as one row while a list of names has to stay one per
row). The second, `Allow for this session`, writes `(bot, chat, tool)` into `chat_grants()` — a
process-wide `Mutex<HashMap>` — and `decide` consults it before drawing anything, so the next
call of that tool in that conversation costs no card at all. The key is the conversation, which
is what the button says: keying it on the bot's session id meant one press in a group chat
granted the tool for the same bot in every allowed chat, because `bot_session` is one row per
bot. `/new` drops the grants of the conversation it files, and the map is in memory, so a
restart forgets them — the honest lifetime for a permission nobody will remember granting.
`answer()` still reports `Decider::User` — a person did say yes, earlier.

**The approval card is HTML, and only the gate is (`#2413`).** `gate_card_html` draws it in the
shape the progress block's tool cards already have: a bold title, the arguments in a `<pre>` block
(a JSON object is broken into `key: value` lines with the string escapes resolved, so a command or
a program reads as itself), and a `<blockquote>` beneath carrying only the summary lines the title
and the block do not already say — a line starting with the tool's name is the title over again,
and a line contained in the arguments is the code block over again, which leaves the policy part
(`may call without another card: …`, `shell: yes — …`) and drops the whole quote when nothing is
left. Backticked words in a summary line become `<code>`, and every interpolated value is escaped
first: a 400 here downgrades the whole card to plain text, which is the loss this card cannot
afford. `Lane::gate` takes `html: bool` and sends through `Reply::card_html` (`parse_mode: HTML`,
`downgrade: true`); the press still redraws with `Reply::redraw` (Markdown), because the `done`
sentence carries no tags. The `question` card stays Markdown — its words are the model's and the
person's.

**The lane announces itself (`#1095`).** `setMyCommands` publishes the table filtered to
`Front::Telegram` once per lane, before the first poll; a typing action ticks every four
seconds while a turn runs; `edited_message` is subscribed to and answered with one line rather
than re-run, because an edit is a second message in Telegram's model and re-running it would
double-answer.

**The block a turn writes (`#1170`, `#1174`).** `run_bot_turn` used to pass
`run_cancellable_with` a sink that did nothing and send `run.reply` alone, so commentary, calls
and results reached the store and no chat. The run's events now go into an unbounded channel
whose task owns one message. `Progress` folds them into `Piece`s rather than finished strings —
`Said` for the model's text, `Call { icon, words, block, header, count }` and
`Verdict { ok, text }` — because two renderings come out of the same entries: `Flavour::Html` for
the chat and `Flavour::Plain` for the day a chat refuses the entities. Neither is the other with
tags left in it, which is why `Reply::progress_html` carries `downgrade: false`: `send_message`'s
usual retry (drop the parse mode, resend the same words) would show a person `<blockquote>` for
the rest of the turn, so `draw_progress` tries the plain rendering itself and the block stays
plain once it has fallen back.

The words come from `eclipse_core::present`: `call(name, arguments, described)` turns the
arguments into a phrase — a command into `block`, a path or a query into `words` — and
`verdict(name, output, is_error)` reads the tool's own result string back as a count
(`40–79 of 312 lines`, `exit 0 · 14 lines`, `12 matches in 3 files`, `1 hunk · +3 −1`,
`12.1 kB · 0:06`). `described` is `ToolRegistry::describe`, the tool's own
`describe_call` — which is what covers a plugin or an MCP server this crate has never heard of,
and why the block is handed `Agent::tools()`; a description that is only the arguments (the trait's
default, `name {json}`) is rejected by `dumps_arguments` and the tool is named instead. Nothing
in either table may print the arguments as JSON, and a result the table does not understand says
what shape it is (`returned 3 fields`) rather than pasting a brace.

Two tools were missing an arm, and both are ones a person reads first. `view_image` had no phrase, so
a turn that looked at a picture drew the bare name and a clip of its JSON while the tool's own answer
already said `shot.png (124000 bytes, image/png, 1920×1080, 121 KiB)`; the row is `Looking at
shot.png` with `1920×1080 · 121 KiB` under it (`#1300`). And `search_files`'s verdict counts files,
not lines: the pagination notice is not one, and a path whose first segment is bracketed — `[id].tsx`,
`[...slug].ts` — is, where the filter skipped every line opening with `[` (`#1294`).

Entry order is the chat's: every value is escaped for `&`, `<` and `>`, a call whose arguments
match the previous line increments that row's `count` (`×2`) instead of pushing a second, a call
that follows a block of the same tool drops its header (`header: false`) so two commands read as
two blocks, and the verdict is inserted directly under the call it belongs to by `call_id`. And
the model's text is shown only once a call follows it, because the final answer streams down the
same `Delta` channel and gets its own message. Text still pending when the run ends is therefore
the answer, and is dropped. The block is sent on the first change and rewritten at
most every `PROGRESS_EDIT_EVERY` (2 s) within `PROGRESS_BUDGET_UNITS`
(`TELEGRAM_MAX_MESSAGE_CHARS - 512`, in UTF-16 code units — `#1142`); a refused send or edit
mutes it instead of retrying every tick, and the answer waits for the task
(`PROGRESS_SETTLE`, 10 s) so a chat never reads the turn backwards.

**A full block rolls; it does not trim (`#2509`).** The budget used to be kept by dropping the
oldest entries, so on a tool-heavy turn a row the person was reading vanished the moment the next
verdict landed. `Progress::frozen_prefix` takes the longest leading run of pieces that fits a
message, the tick freezes it into the message already on screen (its last edit), and everything
after it goes into a new message sent below — the chat reads as an append-only log, and only the
newest message is editable. The cut stops **before** the earliest call still waiting for its
verdict, so a verdict always has a row to sit under; a call at the block's very first index has
nothing above it to freeze, and the roll then goes ahead where the budget says. The
`… N earlier lines` marker survives only as the fallback it always was for one entry over the
budget by itself (`render_clipped`, `#1210`/`#1292`).

The trim counts the text inside a wrapper, not the rendered string: a budget spent by clipping
`<pre>…` sends a tag Telegram cannot parse, answers `400 can't parse entities`, and mutes the block to
plain for the rest of the turn — so the wrapper stays whole and what it holds is cut (`#1292`). A card
cannot be trimmed at all: every chunk would need its buttons and a press resolves by the message it
sits on, so a card over 4096 UTF-16 units went out whole, and the 400 that came back is not retried —
the card never appeared. It is clipped at a character boundary with `… (clipped)` in the body, where
the person deciding under a button can see that something was dropped (`#1293`).

**The message wears the stage it is in (`#1487`).** `setMessageReaction` is one more call beside
`sendMessage`, `editMessageText` and `deleteMessage` — same transport, same bounded timeout, same
`sanitize` on a refusal — and it exists because a turn with a 5–28 s bank write in it leaves a chat
with exactly one question: *did it land?* The Bot API gives a bot **one reaction per message**, so
`Reactor` is a stage machine over a single slot rather than a log of glyphs: `Accepted` (⚡, painted
in the turn's task before `ingest`, so a 300 s download never delays the one mark that says the
message arrived), `Memory` (🧠, from `touches_memory` over the run's own events —
`AgentEvent::Retain`, which `#1485` added, or a `memory` call), and the outcome, 🔥 with `is_big`
set or 💀. The outcome is painted by the frame that *delivers* the answer, not by the run: a stopped turn
(`cancel.is_cancelled()`) keeps whatever stage it was wearing, because 💀 would blame the model for
somebody's cancellation, and a turn whose reply `sendMessage` refused everywhere is 💀 rather than
🔥 (`#2030`) — the mark says the words landed, and nothing landed. A terminal stage is the last word —
necessary, not decorative, since `#1485`'s background retain can settle *after* the run returned and
a late 🧠 must not paint over 🔥. Each stage is one replace call and never remove-then-add: Telegram
replaces a bot's own reaction on a message, and two calls per stage is a lane spending its rate
limit on itself. A refused reaction mutes the machine for the rest of the turn and says so once,
the rule `progress_block` already follows for an edit it cannot make. It is a deliberate exception
to the card calls' retry policy as well: `set_message_reaction` takes one attempt and no retries,
because the next stage replaces the glyph anyway and a stage that fails is already muted for the
turn. The switch is per bot
(`[bots.<name>] reactions`, default on, carried on `LaneSpec::reactions`) because a bot is what has
a token and a chat list — and two bots can share one token under the single-lead rule, where a
lane-wide flag could not tell them apart.

**The thread and timeout model — why a wedged poll cannot take the dashboard down.**

1. **Dedicated OS thread + private runtime per lane.** `spawn_lanes` spawns one named OS thread
   (`tg-lane-N`) per lane, outside the multi-threaded Tokio worker pool serving Axum. Each thread
   builds its own `current_thread` Tokio runtime and `reqwest::Client` (connect timeout 10 s,
   redirects disabled) solely for Telegram HTTP I/O. Even if a TCP socket stalls in the kernel or a
   poll wedges, zero gateway Tokio workers are occupied.
2. **Two-layer bounded timeout + immediate shutdown.** `PollTimings::from_config` clamps
   `[gateway] telegram_poll_timeout_secs` to `1..=50` (default `25`) and sets `http_timeout =
   poll_timeout_secs + 10s`. Every `getUpdates` request carries both `.timeout(http_timeout)` on the
   request and an outer `tokio::time::timeout(http_timeout + 250ms, ...)` raced against a
   `tokio::sync::watch` shutdown channel via `tokio::select!`. A hanging listener (accepts TCP,
   never writes a byte) trips the timeout, increments `wedged_polls`, logs a sanitized line, backs
   off exponentially (1 s → 30 s), and retries — and gateway shutdown aborts the poll immediately.
   An update is acknowledged by the *next* poll's `offset` (`update_id + 1`), never by having been
   received, so a response that never arrived costs a redelivery rather than the message. The stub
   in the suite models the same rule (`#1130`): popping a batch as it was served made one wedged
   poll eat an update, and the two-reply lane test then waited for a reply that could not come.
3. **No locks or chat slots held while polling.** The poller holds no `AppState` mutex, no
   `SessionStore` lock, and no `chat_slots` permit during `getUpdates`. Only after an update selects
   a lead does the lane hand the turn to its conversation's queue (`#1960`), whose worker runs
   `run_turn` on the gateway's Tokio runtime, where `try_chat_slot()` is acquired for the turn and
   released on completion. Those turns are counted (`LiveTurns`), so `TelegramAdapters::shutdown`
   waits — bounded, 20 s — for them to unwind before it drains the gate-card edits they file when
   their run is cancelled (`#2028`): joining the poller threads is not the same event, and draining
   first left the list empty with the card still live in the chat. `/api/chat` and the dashboard
   remain responsive within bounded time even while every Telegram lane is wedged.
4. **Panic isolation.** Each lane thread body runs inside `std::panic::catch_unwind`, so an
   unexpected panic exits only that lane thread and records an error without crashing the gateway
   process serving the web UI.

**Where the CLI fits.** `eclipse gateway install|run|stop|uninstall|status` lives in
`crates/eclipse-cli/src/gateway_cli.rs`; `run` execs the sibling `eclipse-gateway` binary, and
`install` points the unit at that sibling. Both go through `service_env`: `--profile` and `--config`
become `ECLIPSE_PROFILE`/`ECLIPSE_CONFIG` — as `Environment=` lines in the unit, and as the exec'd
process's environment in `run` — because a user unit inherits nothing from the shell that installed
it and served the default profile under another name without saying so. `service_env` also resolves
a relative `--config` against the install-time working directory, since the unit does not run in it.

Two systemd no-ops are the reason `install` and `start` read state before they act (`#603`).
`enable --now` does nothing to a unit that is already active, so re-running `install` after an
upgrade left the process launched from the *previous* unit and binary serving while the command
reported the freshly written one as up — `install` records `is_active()` first and `restart`s when
it was, and only then (an inactive unit was just started by `enable --now`, and bouncing that is
work nobody asked for). And `start` returned on `is_active()` alone, so a gateway that was running
but never enabled answered "already up; nothing to do" and then vanished at the next reboot: it now
consults `is_enabled()` and enables, without `--now`, because the process is already up.

**`/gateway` and `/platforms`** (`crates/eclipse-cli/src/gateway_view.rs`, #229) report that process
from inside a session, read-only. Four sources, each the one that owns the answer:

| Row | Where it comes from |
|-----|---------------------|
| state and age | one `systemctl --user show` — `ActiveState`, `ExecMainPID`, and `ActiveEnterTimestampMonotonic`, which is microseconds on the *boot* clock; the age is that against `/proc/uptime`. `0` is systemd's word for "never" and is reported as `unknown`, not `0 s`. The unit's exit status is not consulted: `show` on a unit that was never loaded also prints `ActiveState=inactive`, and the presence of `~/.config/systemd/user/eclipse-gateway.service` is what separates "not installed" from "down" |
| port | the loader, not a path: `Config::load_with_profile(unit's ECLIPSE_CONFIG or the default path, unit's ECLIPSE_PROFILE)`, because a profile overlay can move `[web] port`. With no unit installed there is no record of what a gateway would serve, so the session's own profile and config stand in and the `serves` line says the unit was not read. A config that does not parse is named with its error rather than replaced by 8787 |
| "answers" | a `TcpStream::connect_timeout` (400 ms cap), not a `GET` — the question is whether the port answers, and a request would have to get past the login and the origin guard to say the same thing |
| jobs | `cron::views(config::home_root(env), now)` — the same call `cron list` and the dashboard's pane make. Enabled, not total, is what "supposed to be firing" means; `newest` is max `last_started_ms`, and a job whose `last_finished_ms` is behind its start is `running` rather than its previous outcome |

The profile and config compared against this session's are the unit's own `Environment=` lines, so
`--profile` is answered by the record rather than by an assumption, and the unit path comes from
`gateway_cli::unit_path` so `install`, `start` and this verb cannot look in three places. `probe`
takes the `EnvFn` it is given — a probe reading the process's real `HOME` would report this
machine's install beside a scratch config. `/platforms` is the same report plus `PLATFORMS`, an
empty const of `Platform` rows (`#2677`: the gateway does attach a Telegram lane — `[[bot]]` with
`adapter = "telegram"` — but the table does not count it yet), so the honest answer is the shape
one would have. Nothing here writes a file or opens a store.

**Reasoning effort** (`crates/eclipse-core/src/reasoning.rs`, #227) splits into the ladder and the
declaration. The ladder is one list — `none minimal low medium high xhigh max` — and `clamp` resolves a
request onto a wire's declared levels: verbatim when the wire has it, a declared `map` before the
ladder, else the nearest **weaker** level (never upward: a level a backend lacks must not cost more
than one it has), and `none` is never a degradation target. The declaration lives in the profile: a
plugin manifest's `[provider_profile.reasoning]` plus per-model entries under
`[provider_profile.models]`. `ProviderProfile::reasoning_for(model)` resolves them into
`Reasoning::{Policy, Off, Undeclared}` — three cases because "nobody described this backend" must keep
the old behaviour (a configured level goes out as `reasoning_effort`, verbatim) while "this model does
not reason" must send nothing at all.

**`medium` is the shipped level, and it is declared twice on purpose** (`#276`). `Policy::openai()`,
`Policy::custom()` — `llamacpp` is its old name and resolves to the same profile — and
`Policy::ollama_cloud()` (and the two manifests in `plugins/`, which win over
the built-ins when installed) carry `default = medium`, and `config init` writes
`reasoning_effort = "medium"` as a live key. The pairing is the point: a file that says the level and
a resolver that agrees cannot drift, `reasoning::SHIPPED_DEFAULT` is the one constant both spell, and
`the_shipped_profiles_and_the_starter_file_agree_on_the_default` asserts them together. The default
deliberately does **not** live on `ProviderConfig::default()`: that would hand `reasoning_effort` to
every backend, including one nobody described, and "unset = do not send" is what keeps a server that
rejects the field from answering 400. What an install resolves, in order: the session
(`/reasoning <level>`), the file, then the route's declared default — and `not sent` when the route
declares none, which is the honest answer for an off-switch-only model and for a backend with no
policy. `eclipse config keys` reports `medium` as both value and default on a fresh install
(`config::settings::absent_default`), `config unset` says what the file now falls back to, and
`Dial::effort()` still returns only what a person asked for, so the request body keeps resolving the
default through `Policy::resolve_at` rather than through the read-out.

**The standing blocks are a library with gates, not a prompt rewrite** (`#244`).
`prompt_blocks::BLOCKS` is a fixed table of `{name, body, families}`; `BLOCKS` is compiled in, so a
name in `[agent] prompt_blocks` that the build does not ship is refused by the deserializer with the
list of names that do exist — a typo would otherwise delete a block while the file looked like it
asked for it. `Choice::{Auto, Off, List}` is the whole surface, one key rather than a boolean per
block: the question worth answering is "what is my model being told", and a list of booleans answers
it badly. The gate is a case-insensitive substring of the model name because that is all a request
knows before it is asked anything — safe here and not in `#245`, where the subject was a *host* and
`contains("ollama")` matched `ollama.com`; a model name is not a URL. Seven blocks carry an empty
gate — `task-completion`, `parallel-tool-calls`, `tool-use-enforcement`, `file-delivery`,
`reply-language`, `code-style` and `verification` — because
they are rules about being an agent rather than about being a particular model, and a name no
family matches is exactly the model nobody wrote a gate for (#904); the language block names the
answer's language and keeps a conversation in it (#2424), the style block keeps
decorative emoji out of the code a reader copies while leaving prose alone (#917), and the
enforcement block's own scope names the agent itself next to the machine and the repository, and
forbids handing back a lookup it could perform.
Resolution happens once, in
`context_files::Context::with_guidance`, from `[provider] model`; `assemble` puts the text straight
after the configured sentence and before the `AGENT.md` layers, so `off` leaves exactly the prompt
plus the files. The whole library is held under `MAX_CHARS` (4000) by a test because it rides in the
cached prefix of every request: a prefix that changes between sessions is a prefix no cache helps.

**One dial per route, one session for the levels that are not per route** (`#830`). A dial owns
three facts and no more:

| fact | lives on | who sets it |
| --- | --- | --- |
| the route's own `[[provider.route]] reasoning_effort` | `Dial.route`, one per dial | the configuration |
| `[provider] reasoning_effort`, the default | `reasoning::Session.default`, shared | the configuration, and `/reasoning --global` |
| the session override | `reasoning::Session.chosen`, shared | `/reasoning <level>`, `/reasoning default` |

`Dial::effort()` reads them in that order: override, route, default. The session cells are the
reason `/reasoning high` reaches a fallback hop; the per-route cell is the reason a route that says
`off` is not overruled by a top-level `high`. `Agent::from_config_for` builds one `reasoning::Session`
and then one dial per route — the aux and vision routes included, since those providers are built
from their own route config — and `Agent::reasoning()` answers with the *selected* route's dial, so a
report, a `/model` probe and a provider rebuilt by `provider_for_run` all describe the endpoint the
next run will talk to. `with_route_dials` is how the builder hands that vector over; an agent built
any other way has none and every route reads the single dial it was given.

Before `#830` there was one `Dial` for the process, built from `[provider] reasoning_effort` and
passed to every provider, where `dial.unwrap_or_else(|| Dial::new(cfg.reasoning_effort))` discarded
the route's value: the body carried the top-level level even when the route declared `off`.

**`asks_off` reads three words** (`#830`): `none` (the wire's), `off` (the configuration's), and
`false` (a bool switch's). Before this only `none` was the off switch, so a route saying `off` fell
through to the ladder, matched no level, and had its field *omitted* — on a server whose thinking
defaults to on, the opposite of what the route asked for.

**`omit` is the sentinel that says "no field at all"** (`#278`). It is `ProviderConfig.reasoning_effort`
holding the word `omit` — not a rung of the ladder and not a fifth `Kind`, because the two places that
decide this are the file and the manifest's `[provider_profile.reasoning] default`, and both already
speak the key's vocabulary. `Policy::resolve_at` answers it **before** the ladder and before the off
switch (`Wire::Omit(Omitted::AskedToOmit)`, "not sent: asked for no field on this route"), so no clamp
can turn it into a level that is sent; a policy with no dial at all still answers `NoPolicy`, because
"there is no field" and "you asked for none" are different facts. `reasoning::is_omit` is the one
predicate: `policy.vocabulary()` never offers the word (an offered word goes on the wire — `#275`),
`/reasoning` and `POST /api/reasoning` accept it where a level goes, and an undeclared backend
(`Reasoning::Undeclared`) must **not** be handed the literal string, which is what
`an_undeclared_backend_is_not_sent_the_word_omit` pins. `none` is unchanged: it is a value the model
reads, and on a wire without an off switch it is still a refusal.

**The effort is read per request, not per client.** `reasoning::Dial` (an `Arc`) holds the configured
level and an `Option<Option<String>>` session override; `OpenAiProvider::request_body_with` asks it for
every body, so `/reasoning high` takes effect without a rebuild. The `Agent` owns the dial and hands a
clone to every provider it builds — `from_config_reporting`, `provider_for_run`, the aux route — so a
fallback hop cannot revert halfway through a turn. `RequestOptions` no longer carries a
`reasoning_effort`: a raw string there was the thing that made the value immutable in the first place.

**Display** (`crates/eclipse-cli/src/reasoning_cli.rs`) is `Mode::{Folded, Full, Hidden, Clamp(n)}`,
owned by the front end: the TUI keeps it in `App`, the plain REPL prints no reasoning block to fold
and says so. `App::frozen_display` freezes the mode per printed block exactly as `fold` freezes the
open state — a terminal only appends, so `/reasoning hide` must not retract lines already in the
scrollback. `view::clamp_chars` turns a character budget into whole wrapped lines plus one ellipsis.

The display is also the file's answer, at the per-surface default the process starts with: `[cli]
reasoning_display` for the terminal and `[web] reasoning_display` for the page, folded by default,
with `full` drawing every block open and `hidden` drawing none. `folded` is one summary row —
`💭 thought · 4210 chars · ^T shows it all` — with no body line (`#2569`), which is what the
word means on the page too, so the two surfaces cannot be read as disagreeing about it. The count
is **characters**, and the sentence comes from `eclipse_core::present::reasoning_summary` (`#3101`),
because the three surfaces had three units for one thought: the terminal counted wrapped lines
(so the number moved with the window), the page counted newlines, the phone counted characters. The
verb is `thinking` while the block is still arriving and `thought` once it has finished; the
terminal's `^T` opens the block in place while it is still on screen and echoes a printed one
below. The key is read once at startup and lives in the front end; a
`/reasoning` display change is a session override that never writes the file — a keypress is still
not a write, and the file is edited by `eclipse config set` or by hand. The report names the file as
its source while no session override is in force, and names the session's override and the file's
value when one is. The dashboard reads the same key through the same catalogue `/settings` writes,
so the page and the file cannot disagree about the words.

**The tool-call display** (`#1626`) is `config::ToolDisplay` — `Folded` (default), `Full`, `Hidden` —
read once per surface, and deliberately without a per-session dial: a call row is not something a
person asks to see mid-run, and a row already in a terminal's scrollback cannot be unprinted. The
three words are the same three `reasoning_display` uses, and the promise is the same one — a display
choice is not a deletion, so every call still lands in the session store and `eclipse sessions show`
still prints it. Each surface applies it where the call is *made* rather than where it is drawn, so a
hidden call costs no layout either: `tui/view.rs` skips the row (`hidden`), and with `folded` draws
the row alone — the command clipped onto it, no block under it (`#2569`) — while `full` or `^T`
pushes the command block and the arguments under it at the one place a `Block::Tool` is turned into
lines; `ui.rs::EventPrinter` skips
or widens its `→ name(args)` line (clipped to `FULL_ARGS_CHARS` rather than one row); the page's
`addCall` builds the card and never appends it, keeping a detached node so a verdict or a diff still
has somewhere to land, and `full` simply opens what `folded` folds; and the lane's `Progress` drops
the `Call` piece *and* the `Verdict` under it, while flushing `pending` into a `Said` so the model's
commentary survives. `full` never repeats an argument a call already draws — a command, a written
file — because the same content twice is noise, and `#166`'s rule (the payload never reaches the
phone as JSON) is narrowed by this key rather than repealed: `folded` still sends no arguments.

**The profile sees the model and the endpoint** (#245). `ProviderProfile` carries a
`RequestPolicy` alongside the reasoning control: `num_ctx` (and `num_ctx_field`, because
`options.num_ctx` and `n_ctx` are different servers), a `max_output` ceiling (per model, and a
ceiling rather than a default: a larger ask is clamped down, an unset ask is still capped), a
`temperature` mode (`Default` / `Omit` / `Fixed`), `reject_response_formats`, and `aux_model`. It is
applied **last** in `request_body_with`, after the profile body and after the turn's hook patch,
because these are the backend's constraints rather than one turn's wishes: a route that rejects
`temperature` rejects it whoever asked, and dropping a refused `response_format` is the difference
between a prompt-only run and a 400.

**A model's capabilities are a row beside `vision`** (`#3014`). `provider_profile.capabilities.
"<model>"` declares `tool_choice` and `response_format`, each `Option<bool>` so that "the manifest
said nothing" stays distinct from "the manifest said no": only an explicit `false` refuses, and a
model with no row is refused nothing at all. The check runs in `OpenAiProvider::send`, on the
finished body — the one path every request takes, and the body rather than the config, because a
`tool_choice` can arrive from the config, the profile's default, a hook's per-turn patch or
`#2999`'s `active_tools` collapse, and a check on the config would pass whichever of the other three
asked. The refusal is a `ProviderFailure` with no status, so the dashboard's `upstream_status` field
stays off a failure no server spoke to.

**The off switch depends on where the request is going.** `reasoning::OffSwitch` is a level, a bool,
or a body fragment, so a model whose only switch is `chat_template_kwargs.enable_thinking` is one
manifest entry rather than a code path. `Policy::ollama_off` is used instead of `off` when
`looks_like_ollama(base_url)` — and that matcher is deliberately not a substring test: the native
port, a single-label container name, or a name under a private label (`lan`, `local`, `internal`,
`home`, `*.arpa`). `https://ollama.com` is none of those, which is the whole point: it is the OpenAI
wire, it ignores `think`, and sending it the native flag is the bug the shape invites.

`profile_from_def` is public so the tests that check what the shipped manifests promise read
`plugins/*/plugin.toml` and go through the same conversion the loader does — a test that
reimplemented it would only be testing itself.

The shipped manifests are `plugins/provider-profile-custom/plugin.toml` and
`plugins/provider-profile-ollama-cloud/plugin.toml`: install.sh copies them into
`~/.eclipse/plugins/` when absent (never over an edit), and the release workflow packs `plugins/` into
the tarball so a release install gets them too. `plugins::declares_only_profiles` is what loads them
without an `[plugins] enabled` entry.

## Web dashboard internals

Binary `eclipse-web` (library `eclipse_web`), router in `eclipse-web/src/app.rs`.

**The composer's height** (`#1303`) is measured, not set: `sizeComposer` resets `height` to `auto`,
reads `scrollHeight`, and writes `min(scrollHeight + borders, cap)` on every `input` event and on a
window resize. The cap is `min(ten rows, 40vh)` in the font's own computed line height, so a larger
font or a short window cannot turn "ten rows" into half the screen; the stylesheet's `min-height`
is the floor the first paint uses and `max-height: 40vh` repeats the window cap for a page whose
script has not run. Below the cap the box grows upward into the transcript's space — the chat column
keeps its own scroll and the page body does not — so the Send button stays on screen. Emptied by a
send, or refilled by a refusal, it is re-measured; inserting a paste chip does not re-measure,
because a chip is a peer of the textarea and must not shrink it.

**The composer draft is scoped to the session on screen** (`#2519`). `drafts` maps a session id
(`''` for the blank `+ New session` pane) to `{text, attached, pastes}`; `enterDraft` stashes the
composer under its current scope and loads the target's, and the entry points call it on every move
— `loadSession` (sidebar click, boot), `+ New session`, `/new`'s `clear_session` notice, deleting
the open session — while `adoptDraft` moves the blank scope onto the id a new run's `session` frame
names. `forgetDraft` drops the scope's saved copy when submit or a steer empties the composer. The
`attached` and `pastes` arrays used to be page-global and were emptied only on a send, so an
attachment left in the composer by a refused steer while a run was in flight travelled into the
next session's first message, was stored under that session's attachment directory and reached the
model as part of it; scoping the draft the way Hermes Desktop does closes that path without
discarding a draft on a glance at another session.

**A busy Send carrying attachments queues the next turn** (`#2521`). `turnQueues` maps a session id
(`''` for the blank pane) to `[{id, text, said, attachments}]`, persisted in
`localStorage['eclipse.turnqueue.<id>']` (a payload over the browser quota stays in memory for the
page). `submit()` with `busy` and `attached.length` calls `queueTurnForNext` instead of `steer` —
the steer queue is words-only (`Steer` is `VecDeque<String>`, `POST /api/runs/:id/steer` takes
`{message}`), and a steered message joins as a mid-turn `user` row after tool results, where image
parts are not carried (Hermes Desktop states the same reason). The entry is drawn as a
`queued next` bubble with its attachment names and a ✖ (`removeTurnQueueEntry`); `adoptTurnQueue`
moves the blank scope onto the id a new run's `session` frame names; `forgetTurnQueue` drops the
stored queue when the session is deleted. `drainTurnQueue` shifts the head into the composer and
calls `submit()` — the ordinary `POST /api/chat` path with `attachments`, so `compose_turn` stores
the picture, transcodes audio and enforces the per-turn budgets — scheduled when the in-flight run
settles and when `loadSession` opens an idle session.

**Startup**: loads config; refuses to start without `web.auth_token` of at least 32
characters (trimmed, the same floor Hermes uses for its dashboard session token); resolves
`Credentials` from the environment and `.env` and refuses to start on a hash it cannot parse;
`bind_addr` accepts `localhost` or any loopback IP and otherwise
fails with `refusing to bind to non-loopback address ...`. A missing or invalid provider
config does not stop startup: the agent is absent, `/healthz` reports
`configured: false` and `/api/chat` answers 503 with the config error.

**Routes**

| Method and path | Auth | Behaviour |
|-----------------|------|-----------|
| `GET /` | login | Server-rendered page (401 + login form if not logged in) |
| `GET /login` | – | Login form; redirects to `/` if already logged in |
| `POST /login` | – | Form field `token`, trimmed, constant-time compare; 303 to `/` + cookie, or 401 + form |
| `POST /logout` | – | Revokes the login, `Max-Age=0`, 303 |
| `GET /healthz` | **none** | `{"status":"ok"}` and nothing else — a probe has no cookie and needs one word (`#425`) |
| `GET /healthz` | login | the full report: `{"status","version","configured","model_reachable","cron"}` — `model_reachable` is the cached probe (`{reachable, at_secs_ago}`, null until the first probe), `cron` is `{failed_jobs: [name], last_tick_ms}` or null without a root. The detail is behind the cookie because job names describe what the machine is doing and what it holds |
| `GET /api/live` | login | `#1595`: `[{id, holder}]` — the sessions a live process holds an exclusive `flock` on, read by `session::held_locks` (one `readdir` and one non-blocking `flock` per lock file, on the blocking pool). `holder` is what the run wrote into the file (`pid 2145`, or `another process`); a finished run's leftover file is not reported, and a `SIGKILL` clears within a tick because the kernel drops the lock with the process. The page asks it every 3 s from the same tick as the list and the tail |
| `GET /api/sessions` | login | `[{id, messages, updated_ms, preview, title, pinned, archived, subagent, pin, target, waiting}]`, pinned first; `pin` is the session's own row (`{route, model, at_ms}`, `null` when none) and `target` is what its next turn will ask for — `{route, model}` from `Agent::target_for_pin`: the pin, else the lane's route/model pick, else the chain head (`null` with no agent) — which is what the page's stats pill paints (`#2513`); `waiting` is `#3008`'s count of calls this session is holding for an answer (`SELECT count(*) FROM approvals WHERE decision IS NULL`, one query for the whole list), `0` for every session with nothing waiting so the rail draws nothing there; the archived rows are absent unless the query says `?archived=1`, which is `list_with_archived()` — the `--archived` flag the command line has (#240) |
| `POST /api/sessions/:id/resume` | login + CSRF | `#3008`: answer the calls a stopped turn is holding and carry it on — `{approved: bool, reason?}` in, `{resumed, run_id, answered, approved}` out. The two steps are the ones `eclipse approve --all` takes, through the same core functions (`approvals::answer_all` then `Agent::run_with` with `resume: true`), so the panel and the command cannot disagree; the run is registered like any other, so `/stop` and `GET /api/sessions/:id/run` reach it. **404** with the store's own sentence when nothing is waiting, **409** while another run holds the session, **503** with no agent |
| `POST /api/sessions/:id/rename` | login + CSRF | `{"title": "…"}` → the store's `rename`; 400 on the store's own refusal (empty, over 200 chars, control characters), 404 unknown id |
| `POST /api/sessions/:id/pin` | login + CSRF | `{"pinned": bool}` → `set_pinned`; 404 unknown id |
| `POST /api/sessions/:id/archive` | login + CSRF | `{"archived": bool}` → `set_archived`: the row leaves `GET /api/sessions` and every retention policy, and keeps its transcript, its title and its place in `search`; 404 unknown id (#240) |
| `POST /api/sessions/:id/delete` | login + CSRF | `delete` — transcript, title, memory and lock file; 404 unknown id |
| `GET /api/search?q=…&limit=…` | login | `[{session_id, seq, at_ms, role, snippet, title, updated_ms}]` — `SessionStore::search` per *message*, titles joined from one `list()`; empty or absent `q` is `[]`; `limit` defaults 20 and clamps at 100 |
| `GET /api/sessions/:id` | login | the stored messages, each with a `calls` array beside it (one `{phrase, block, verdict, state, icon}` per tool call, by index; absent when the message made none) — the messages themselves are unchanged, plus `seq`, the store's row number (`#1595`: it is what the page asks the tail by, and `Message::seq` is `serde(skip)` because it is not wire payload from a provider's point of view); `?since=N` is the tail — the rows from row N on, read by the store's own `load_records_since` rather than by loading the transcript and slicing it; `#2525`: `?limit=N` (1..200) reads the newest N rows, `?before=<seq>&limit=N` the page older than row `seq`, both through `load_records_page` (SQL `ORDER BY seq DESC LIMIT`, then reversed to oldest-first), body unchanged and an `X-Eclipse-Has-Older: 1|0` header from `has_records_before` says whether an older row exists; `since` cannot be combined with `before` or `limit` (400); 400 invalid id, 404 missing |
| `GET /api/sessions/:id/plan` | login | `#657`: `{revision, summary, done, total, counts, items:[{id, label, content, status, parent, current}]}`, or `null` for a session with no plan. `plan_json` is the one function that builds it, and the live `tool_result` event carries the same object under `plan` — which is what makes a reloaded panel equal the one a run painted |
| `GET /api/sessions/:id/activity` | login | `#723`: the whole panel — `{counts:{plan, plan_total, background, flares, queued, delegates}, sections:[{kind, header, news, rows:[{cells, text, session, run, stop, bad}]}]}`. Built by `eclipse_core::panel`, the same functions the terminal's region draws from; the queued rows come from the live run's own `Steer` queue, so they disappear when it is drained. `#1166`: `stop` is the id a row can be cancelled by (`Section::stop_of`), `null` for a row that cannot be — plus `run` for the flare run itself. An empty session is `sections: []`, not an error |
| `GET /api/sessions/:id/children` | login | `#723`: the children one chat run delegated, from `Store::children` — `{children:[{route, session_id, prompt_tokens, completion_tokens, iterations, failed, partial}]}` (`partial` is `#2431`: the child stopped on its iteration budget and its reply is a summary). A session that delegated nothing is an empty list |
| `GET /api/fs/list?path=.` | login | `#810`: one directory level of the workspace — `{path, entries:[{name, kind, size}], more, truncated}`, `kind` one of `dir`/`file`/`link`, directories first then names, capped at 500 with `more` counting what was left out. `.env` and its variants are absent, and so is every path under `[tools] shell_isolate_hide` |
| `GET /api/fs/read-text?path=…` | login | a bounded preview: `{path, binary, bytes, text}`. Binary is answered as `binary: true` with no `text`, never as mojibake or a 500; a file over 256 KiB is refused naming its size |
| `GET /api/fs/download?path=…` | login | the bytes as `Content-Disposition: attachment` with both `filename` (ASCII, punctuation neutralised) and `filename*=UTF-8''…` (RFC 5987), `text/plain; charset=utf-8` only for a known text extension and `application/octet-stream` otherwise, plus `X-Content-Type-Options: nosniff`. Over 64 MiB is refused naming the size |
| `GET /api/fs/stream?path=…` | login | `#1033`: the same bytes inline, for a media element — an audio player or a video seeks, and seeking is a `Range` request, which `download`'s `Content-Disposition: attachment` answer cannot satisfy. A regular file only, resolved through the same `confine`; the `Range` header is honoured |
| `POST /api/fs/put?path=…` | login + CSRF | `#1350`: the pane's upload, only with `[web] files_write`. `0600`, refusing a symlink at the target rather than writing through it, refusing a `.git` component (`.git/config`, `.git/hooks/*` are the repository's own metadata, `#2645`), a secret file and a hidden root — the reader's refusals applied to the one route that can write |
| `POST /api/fs/remove?path=…` | login + CSRF | `#1350`: move to `<state>/trash/…`, never unlink, so a misclick costs a move rather than a file; a directory goes only when the request says how many entries the page saw (`entries`) and the count matches. Symlink, `.git`, secret-file and hidden-root refusals as above |
| (all six) | — | every path resolves through `eclipse_core::tools::confine` — the function `read_file`, `write_file` and `patch` already use — so `..`, an absolute path outside the root, and a symlink that leaves it are one refusal shape: **400** with the sentence. Hidden roots are compared after resolution, so a symlink pointing at `~/.ssh` is refused like the path itself. `confine` is the rule the page shares with the tools; it is not the whole rule for a write, which is why the two write routes carry the refusals in their own rows |
| `GET /api/boot?session=<id>` | login | the boot order for the page (`#643`): `session_id` (a stored id, or `null` when the store is empty and a blank page would open) and `stale` — a URL id that no longer resolves opens the newest row and says so, so the page can say it once instead of opening a blank pane at a session the reader cannot see. A URL id that resolves is returned as-is (even an archived one — a bookmark is not a filter); an empty value is the blank one, not a stale one; an absent `session` is the newest. The order is the store's own (`store.list_all()`, pinned-first — the same call the sidebar draws, `#1524`) |
| `GET /api/models` | login | `{model, route, configured, models: [name]}` — the list comes from the provider's `GET <base_url>/models` (a name the server does not serve cannot be asked for); `model` and `route` are the target of the next turn from `Agent::session_target`, answered for `?session=<id>` when given (pin, else lane pick, else chain head) and for the lane otherwise (`#2513`), `configured` what the file names; an unreachable endpoint is **502** with the reason — and, `#3014`, with the upstream's own `upstream_status` and `request_id` beside the sentence — an endpoint listing nothing is a 200 with `[]` |
| `GET /api/providers` | login | `{providers: [{name, base_url, lanes, reachable}], current}` — `Agent::providers()`, i.e. `router::providers()` over `route_infos()`: one row per distinct `base_url`, named for the route a person wrote down (`default` when it is there), with every route on that address under `lanes`; `current` is `Agent::session_target(?session)`'s route — the session's pin, else the lane's pick, else the first route (`#2513`), never a model name two lanes could serve; `reachable` is a 400 ms TCP connect, `false` for no route at all; the dashboard's provider step renders exactly this, asks with the open session's id, and its pick posts `{model, route, session}` to `POST /api/model` (#718) |
| `GET /api/context` | login | the three context files as the loader resolves them: `name` (`agent`/`user`/`memory`, a closed set — never a path), `file`, `path` (`~`-shortened), `exists`, `text`, `chars`, `kept` (what the prompt will actually send), `truncated`, `max_chars`, `own_budget` (`MEMORY.md`'s, which is a refusal rather than a clip), `total`/`total_budget`, `position` in the drop order, and `others` (how many wider `AGENT.md` layers ride above the one this row edits). Always a list: a file that does not exist is a row saying where a save would create it, not a 404 (#268) |
| `POST /api/context` | login + CSRF | `{"name": "user", "text": "…"}` writes that one file and answers with the row it now stands as, plus `applies`. The name is looked up in `context_files::editable`, so a path, a traversal or a typo is a **400** before the disk is touched; `MEMORY.md` goes through `memory::Memory` (lock, budget, rename), the two prose files through `memory::write_file_atomically` (#268) |
| `GET /api/settings` | login | `{settings: [row], profile, path, section_order}` — `path` is the `~`-shortened write target and `section_order` is the catalogue's section order; one row per key: `key`, `section`, `value` (`null` for a secret or an unset optional key, never `"(not set)"`), `default`, `is_default`, `optional`, `set`, `secret`, `applies`, `kind` (`str`/`integer`/`float`/`bool`/`list`/`datetime`), `about`, `about_group` (from `config::section_about`), `choices` and `words` (non-numeric spellings accepted by a numeric key, such as `unlimited` for `agent.max_iterations`) (#267) |
| `POST /api/settings` | login + CSRF | `{"key": "agent.max_iterations", "value": "40"}` writes that one key and answers with the row the file now holds; `{"value": null}` comments the line out so the key falls back to its default (the browser's `config unset`), and a body with no `value` at all is **400** — `Option<Option<String>>` again, so a forgotten field cannot read as a reset. An unknown key or a value of the wrong shape is **400** in the writer's own sentence; nothing is answered until the file has been re-read, and a `NextRun` key triggers a live runtime reload (#267) |
| `GET /api/routes` | login | `{profile, path, configured, routes, roles, wire_profiles}` — every declared route (`default` plus `[[provider.route]]`), its `api_key_status` (`env`/`.env`/`literal`/`unset`), `api_key_literal`, `in_chain`, `roles`, `defined_in` (`base`/`overlay`/`both`), redacted `base_url` userinfo, configured + effective role assignments, and built-in plus plugin wire profiles; never returns a literal API key, though `api_key_literal` says *whether* one is written — and when a profile overlay writes `[provider] api_key` (a literal, a `${VAR}` or `""`), `default`'s answer is the overlay's, not the base's (`#2201`) |
| `POST /api/routes` | login + CSRF | Creates one `[[provider.route]]` block (`add_to_fallback` writes `fallback = ["default", "<name>"]` when `fallback` is unset and `[provider]` declares a connection), proves via `Config::load_with_text` + `validate_routes`, writes `0600`, rebuilds the live runtime, and answers **201** `{route, roles, applies, reload_error}` (**400** naming the field on bad input, **409** on duplicate name) |
| `PUT /api/routes/:name` | login + CSRF | Edits a route in place (`default` edits `[provider]`, including its `name` label); refuses a rename (**400**), preserves untouched keys (`extra_body`, `stop`, `tool_choice`, `top_p`, `seed`, `parallel_tool_calls`, retry keys), applies secret semantics on `api_key` (absent/`null` keeps, `""` clears, value replaces), proves, writes `0600`, and rebuilds the live runtime |
| `DELETE /api/routes/:name` | login + CSRF | Refuses `default` (**400**), refuses a base-only route under a profile overlay (**409**), and refuses a route named by any role key (**409** with `referenced_by`) unless `?detach=true`, which detaches and removes in one proved edit (`route_detach_and_remove`), writes `0600`, and rebuilds the live runtime |
| `PUT /api/routes/roles` | login + CSRF | One atomic edit across `fallback`, `aux`, `approver`, `title`, `judge`, `delegate`, `vision.route`, `audio.transcribe`, `audio.speak` and `flares.routes`, proved once, written `0600`, rebuilding the live runtime and answering with both configured and `effective` role values. Under a profile overlay a cleared list is written as `[]`, not as a commented-out key: the loader merges the overlay over the base, so a missing key would let the base's chain back in (`#1962`) |
| `POST /api/routes/test` | login + CSRF | Probes a draft or saved route with `provider::list_models(base_url, key, 5s)` (resolving process env then `.env` then literal); always answers **200** `{ok, latency_ms, api_key_status, models, error}` (probe failure is data, not a 5xx) and never echoes or logs the key. The default route resolves its key the way `GET /api/routes` reports it — `ECLIPSE_API_KEY`, then `api_key_env`, then a literal — and an empty `api_key` draft does not mask a set variable; `effective` role values treat an empty `flares.routes` as every declared route and a `""` role as unset (`#2346`, `#2347`) |
| `GET /api/commands` | login | The composer's `/` menu: `COMMANDS` filtered to `Front::Web`, in table order, one row per command with `name`, `aliases`, `label` (the table's own spelling, `/set <key> <value>`), `args` (the shape, or null), `takes_arg` and `help`. Served rather than written into the page, so the menu cannot offer a row the server's parse would refuse (#282) |
| `POST /api/model` | login | `{"model": "name"}` applies `Agent::set_model` for the next run, `{"model": null}` goes back to the configured one; 400 on a missing/blank field or a name that cannot build a provider, and a 400 moves nothing: a body that also names a `route` puts the pin back where it was, so a refused pick cannot leave the next turn on an endpoint nobody chose (`#2142`); nothing is written to the config. `session` makes the pick that session's pin (`Agent::pin_session_from`, `pinned: true`) instead of the lane's, and answers `model`/`route` from `Agent::session_target` — a route-only pin names that route's configured model, not a placeholder (`#2513`); the same target rides the `notice` frame of a `/model` line in the composer; A null is distinguished from an absent field by `Option<Option<String>>` with its own deserializer, so a malformed body cannot read as a reset |
| `GET /api/reasoning` | login | `{effort, effort_detail, effort_session, effort_default, in_force, resolved, configured, levels, described, note}` — the same read-out `/reasoning` prints, plus `Policy::vocabulary()` for the route in force (`openai`: four rungs, no `none`; `custom`: three and `none`; a profile that declares nothing: `[]` with the reason in `note`) and `Agent::describe_effort` for each word — `Policy::describe_at` with the route's address, so a row names the switch the request really carries (`think` on a local Ollama, `reasoning_effort` on the cloud — `#2103`) — so a row can show what a click would actually send. `configured` is what the file names, `null` when it sets nothing. `?session=<id>` (`#2517`) answers for that session's target route and model (`Agent::session_target` → `Agent::reasoning_report_for_target`, `reasoning_control_for_target`, `describe_effort_for_target`, `reasoning_dial_for_target`) — the boot page and the submenu pass the open session, so a pinned session reads its route's configured level, not the lane's |
| `POST /api/reasoning` | login | `{"level": "high"}` applies `Dial::set_session` — the same dial `/reasoning high` turns in the terminal, so it is the next turn that changes, not the next process; `{"level": null}` is `clear_session` ("back to the file"). `#2517`: `{"session": "<id>", "level": "high"}` validates and turns that session's target route's dial (`Agent::reasoning_dial_for_target`); without `session` the lane's dial answers, as before. A level is refused with **400** and the policy's own sentence when `resolve` returns `Omit` (that is what keeps a clamp from being reported as a success), and an undeclared route takes only the ladder; nothing is written to the config — the durable write is `POST /api/settings`. Answers with the same shape as the `GET` |
| `POST /api/chat` | login | SSE stream (below). A line the command table serves for `Front::Web` never reaches the model (#254): it is parsed first, executed, and answered with one `notice` then `done` — no run, so no session lock, no chat slot, no tokens. A real command this surface does not have is a `notice` with `kind: "refusal"` carrying the table's own sentence; a line starting with `/` that is not a command is refused the way the terminal refuses it (`unknown command; try /help`) rather than sent as prose; everything else is a prompt, unchanged |
| `POST /api/speak` | login + CSRF | Voice mode: `{"text": "…", "voice": "…"?, "format": "wav"\|"mp3"?, "session": "…"?}` → the audio bytes, with the `Content-Type` the `[audio] speak` route answered (`audio/wav`, `audio/mpeg`; parameters stripped, the format's type only when the header named none). One call to the same `speak_audio` → `<route>/audio/speech` the `speak` tool makes, resolved from `config.toml` per request through `AudioRoute::speak_from` (no tool round-trip, no approval, no file written; `session` is accepted and not used to route). `text` is trimmed and capped at `MAX_SPEECH_CHARS` (**400** on empty or over-long, **400** on a format other than wav/mp3), no `[audio] speak` route or unreadable config is a **503**, a route that fails is a **502** carrying its reason |
| `POST /api/approvals/:id` | login | `{"approved": bool}` → `{"ok":true}`; 400 non-hex/over-64-char id, 404 unknown or already answered |
| `POST /api/runs/:id/cancel` | login | Cancels that chat run → `{"cancelled":true}`; 400 non-hex/over-64-char id, 404 unknown or already finished |
| `GET /api/cron` | login | `{now_ms, jobs_file, runs_dir, jobs: [JobView]}` — `cron::views`, the same struct `cron list --json` prints; a `jobs.toml` the store cannot parse is a **500** with its error, never an empty list |
| `POST /api/cron` | login + CSRF | a `cron::Draft` → 201 and the view; **400** with the parser's own sentence for a name, schedule, prompt or `workdir` it refuses, **409** when the name is taken |
| `PUT /api/cron/:name` | login + CSRF | the same `Draft`, replacing that job; 400 when the body renames it, 404 unknown |
| `POST /api/cron/:name/enabled` | login + CSRF | `{"enabled": bool}` → `cron::set_enabled` and the view (a disabled job has `next_ms: null`); 404 unknown |
| `DELETE /api/cron/:name` | login + CSRF | `cron::remove_job`; the run logs stay on disk; 404 unknown |
| `POST /api/cron/:name/run` | login + CSRF | spawns `<eclipse> cron run <name>` and answers **202** `{started, pid, enabled}`; 404 unknown, 500 naming the binary when it cannot be started |
| `GET /api/cron/:name/logs?limit=3` | login | `{job, runs_dir, runs: [RunView]}` — `answer` (first line, cut at 160), `text` (cut at 4 000), `chars`, `truncated`, `path`; `limit` clamps to 1–20 |

| `GET /api/ws/terminal` | socket | `#813`: the only websocket. Upgrade, then the four gates — see *The terminal socket* below |

**Route text editor (diff, never re-serialise).** All `/api/routes*` writes edit `config.toml`
through the pure text editors in `eclipse_core::config` (`route_add`, `route_update`,
`route_remove`, `route_detach_and_remove`, `toml_set_value`, `toml_set_string`, `toml_comment_out`)
under `AppState::config_writes`. Re-serialising a whole `Config` struct would strip user comments,
reorder sections, and risk dropping keys the form does not display (`extra_body`, `stop`,
`tool_choice`, `top_p`, `seed`, `parallel_tool_calls`, retry knobs). Instead, `route_update` reads
the existing `[[provider.route]]` block, applies only the fields the form sent, and splices only the
lines whose rendered values changed. Every edit is proved in memory with `Config::load_with_text`
plus `Config::validate_routes` before `save_config_text` writes mode `0600`.

**Live runtime reload (`RwLock<Runtime>`).** `AppState` holds its live `Runtime` (`agent`, `bots`,
`model`, `error`, `approval_timeout`, `checkpoints`) inside a single `std::sync::RwLock`. Accessors
(`agent()`, `bots()`, `model()`, `config_error()`, `checkpoints()`) clone the `Arc` or `String` out
and drop the read guard immediately — never across an `.await`. The checkpoint store is part of that
list rather than a startup snapshot (`#2202`): it is read off the live agent's registry, so a
dashboard that started before `[checkpoints]` was on — or before the agent could build at all —
draws `write_file` diffs as soon as a later reload gives it a store, with no restart. After
`apply_setting` writes a key whose `Applies` is `NextRun` or after any `/api/routes*` write succeeds,
`reload_runtime` runs on the blocking pool
to rebuild `Agent::from_config_reporting` and `Bots::build` (without re-running startup's
`probe_advertised_window`, which runs on a task of its own so that `prepare` binds the listener
whatever the provider is doing — `#2152`) and swaps the `Runtime` atomically. A failed rebuild
keeps the previous runtime in place so the dashboard stays up and reports the reason in
`reload_error`; an in-flight
turn keeps the `Arc<Agent>` it began with, and the next message gets the new one. `[web]` and
`[gateway]` keys (`Applies::RestartProcess`) skip reload and still require restarting the process.
The MCP pane's four writes take the same path (`#1961`), so a `[[mcp]]` edit is live for the next
message rather than for the next process.

**The listener is taken before anything a losing process would spend (`#2204`).** `prepare` binds the
port itself — the bind moved out of `serve` — before the one-shot maintenance announcement is
consumed, before the Telegram pollers start and before any background schedule is launched, so a
second instance exits at the bind instead of doing all of that and then finding the port taken.

**Everything that parses the config or reads a file is off the async worker (`#775`).** One request
slot held across a TOML parse is a stall for every other request on the runtime, `/healthz` included,
so those calls go through `app::blocking`. `config_now` is the read side; `#2032` finished the
handlers that still did it inline: `bot_prompt` (one config parse for both the instructions file and
the bot's memory path), `delete_session` (the config read plus `Store::forget` after the store
delete), and the cron routes — `set_cron_enabled`'s `load_state`, `run_cron_now`'s and
`cron_logs`'s `cron_job`, and `cron_logs`'s run logs, all of which read the jobs file or the runs
directory. A handler that answers `SERVICE_UNAVAILABLE` because the blocking pool is gone says so
rather than pretending the file is missing.

**The command menu is a function of the line (#253).** `App::refilter_menu` used to `take()` the
menu and `return` on `Completion::None` — so the first non-matching character consumed it, and since
nothing refilters a menu that is not there, only clearing the line brought it back. Now the rule is
one predicate, `commands::is_command_word` (leading `/`, no whitespace): while it holds the menu
exists and is `matching(line)`; when it stops holding the menu is dropped; and an empty `items` is a
*menu with nothing to offer*, which `view::menu_lines` renders as one `no command matches` row (an
empty list must stay on screen — `open_menu` refused empty lists, which is why "no match" had to
become a row rather than no menu). `menu_dismissed` is the one piece of state Esc owns: `refilter`
returns early while it is set, and only `open_menu` clears it, which is reached from `Tab` alone.
`take()` and `kill_line()` clear it too, because the line it was about is gone.

**A card owns the keyboard too (`#2213`).** An approval or question card clears the command menu when
it arrives: a menu left under it would come back stale the moment the card is answered, filtered for
the word the card arrived over rather than for what the line holds by then.

**`/cron` in the composer (#230).** One renderer, two surfaces. `cron_cli::table(root, style)` and
`log_text(root, name, limit, style)` return text; `cron list` and `cron logs` print it, and
`cron_cli::composer` composes it for both fronts. `DEFAULT_LOGS` is the const the `--limit` flag's
`default_value_t` names, so "the same number of lines" is one value rather than two literals that
agree today.

- **`/cron run <name>` spawns, it does not drive.** `run_now` executes `<sibling>/eclipse
  [--profile p] cron run <name>` and waits, so a hand-run uses the same binary, route, workspace and
  approval mode the timer uses; `ECLIPSE_BIN` overrides the path for a test. It reports the child's
  lines plus the newest run file's first line — the summary is the run's, not a re-render of it.
- **The scheduler line is not the gateway's state.** `eclipse-gateway` does not tick cron
  (`schedule.rs`), so gateway-down and nothing-firing are different facts. `cron_cli::scheduler`
  reads the timer unit and its enable symlink (installed is not enabled) and the
  newest `last_started_ms` (evidence of a tick, not an intent), all from disk — no subprocess, so it
  still answers when systemd is not the thing that is broken. The symlink is looked for in the
  `.wants` directory the unit's own `WantedBy=` names — `timers.target` for the unit
  `install-timer` writes, `default.target` for one an older build installed — because either one is
  a symlink systemd follows, and reading only the second reported every healthy install as dead
  (`#600`). `scheduler_note` is pure over those three states.
- **`cron logs`'s existence check moved into `log_text`**, so `/cron logs` cannot print "no runs yet"
  for a job that does not exist.
- A new command moves the same six assertions as every other one: `COMMANDS` plus its three order
  lists in `eclipse-core/src/commands.rs`, `repl.rs`'s bare-slash list, `tui/mod.rs`'s `menu_names` list and the
  `len()` after two backspaces (18 → 19), and both command tables in `USER.md`. Inserting after
  `/gateway` leaves the help-column `nth(1)`/`nth(5)` indices alone.
- Test rows: the composer's table is `cron list`'s stdout byte for byte and only a `scheduler:` line
  may follow it (unit and `tests/cli.rs`); the three scheduler states, and silence when a timer is
  enabled but has not ticked; an unknown name lists the names that exist; `add`/`remove` refuse
  naming the CLI and create no file; `[n]` is honoured and the bare form equals `DEFAULT_LOGS`;
  `/cron run` reports a stand-in's exit code 3 and the composer takes the next command.

**One threshold for "big", in `eclipse_core::paste` (#220).** `PASTE_INLINE_LIMIT` (160), `lines()`
(a trailing newline is not a second line — a copy out of a terminal almost always carries one),
`fits_inline()`, `chip_for()` and `expand()`. The TUI re-exports the two names it always used; the
dashboard **renders the constant into the page** (`data-paste-limit="{{PASTE_LIMIT}}"`, filled from
`eclipse_core::paste::PASTE_INLINE_LIMIT`), so the two surfaces cannot drift about what counts as
big. `expand()` is `#[must_use]` because forgetting it sends a chip to the model, which reads as a
placeholder the user typed and answers about nothing.

**A paste over the threshold stands aside.** A textarea cannot carry an inline chip, so the composer
grew a row above the line: one removable `.paste` button per held paste, the text in a JS array, and
`expandPastes()` on submit — so the POST body, the transcript and the model all see the text and
nothing downstream knows chips exist. A paste *within* the threshold is not intercepted at all: the
caret keeps it where it was dropped.

**The transcript folds what the composer refuses to show.** `userMessage()` draws a turn as a
`<details>` when it is longer than `PASTE_FOLD_LINES` (6) or `PASTE_LIMIT` characters — the same
threshold, because "big" must not mean two things on one screen. The summary carries the counts and
the text is inside the fold, not truncated.

**A body over `CHAT_BODY_LIMIT` is refused by name, before it is read.** `refuse_oversized` is a
`from_fn` layer that runs *before* the extractors, on the declared `Content-Length`, and answers
`413` with a sentence (`that message is 8.0 MB (4.0 MB over the 4.0 MB limit for one turn) — write it
to a file and send the path instead`). `DefaultBodyLimit::max(CHAT_BODY_LIMIT)` sits behind it as the
backstop for a chunked body with no declared length, where axum's bare `413` is all that can be
produced — and the ordering is what makes the sentence possible, so a test sends a body with *no*
content that declares eight megabytes: if the refusal came from the extractor instead, the sentence
would be missing.

**The mark is served from the palette, not from the file (#247).** `assets/logo/eclipse-mark.svg`
names four colours of its own; `mark_svg()` in `eclipse-web` replaces each with
`eclipse_core::palette`'s `ACCENT` (both glows), `WORDMARK_TOP` (the ring) and `BG` (the disc), so the
geometry is the committed file's and the brand is the table's. `GET /logo.svg` and
`GET /favicon.ico` (the embedded `.ico`) are **outside** the login layer — a browser asks for an icon
before anyone signs in, and a mark is not a secret; everything else still needs the cookie. The page's
CSP keeps `default-src 'none'` and carries **`img-src 'self' data:`**: the mark and the tab's icon
come from this origin, and a message's picture is a `data:` URL (`#365` — with `'self'` alone every
replayed screenshot was a broken-image box). `data:` cannot execute script and `script-src` is
untouched, so no remote host is permitted either way. The
`<h1>` carries the mark `aria-hidden` with `alt=""` and the version from `env!("CARGO_PKG_VERSION")`,
so the accessible name stays the word.

**The model picker moved into the controls row above the composer (#238).** It was inside the
sidebar's `<h1>`, its panel below the title, styled like a footnote with `text-decoration:underline
dotted` — for the app's most-changed setting. The button and its panel now live in `#statsrow`
(`position:relative`), the row above the composer (`#form`), and the panel is
`position:absolute; bottom:calc(100% + 6px); right:0`, so it opens upward over the transcript
rather than reflowing the column it reports on. The effort picker is its own button and its own
menu (`#effort`, `#effortmenu`): the reasoning switch and the route's levels moved out of the
model list's submenu and open from the button that carries the level in force. The composer itself
is one card with the attach, voice and Send controls inside it, and the read-outs sit in a strip of
chips below the card (`#statstrip`). The rows are `role="menuitem"` buttons in one list per menu,
so `focusRow` walks exactly what Tab would reach, and `Escape` closes the menu and hands focus back
to its button.

**A menu row may redraw the menu, but nothing it does may make its own click look like a click
outside (#731).** Emptying `#modellist` in a row's own handler detaches the very `<button>` whose
click is still bubbling, and `contains` is false for a node that is in neither the panel nor the
document — so the dismissal ignores a detached target before it judges the panel, and a row's own
redraw runs one task later (`redrawAfterClick`) rather than during the click, which leaves
`modelSeq` meaning "a newer open won" and not "the row I clicked deleted itself".

**The submenu turns the dial rather than describing it (#275).** It used to be honest and useless:
the effort rows were drawn disabled because the dashboard builds its agent once at startup, so a
click could only have changed the next process. `POST /api/reasoning` closes that — it calls the
same `Dial::set_session` `/reasoning high` calls in the terminal, and `{"level": null}` is
`clear_session`, "back to the file". Nothing is written: the durable write is `/api/settings`, and
its rows report the file on every request, so the two surfaces cannot disagree about what a click
did.

The words on offer are `Policy::vocabulary()` — served by `GET /api/reasoning`, never spelled in
the page (a `const EFFORTS` array is how a menu grows a `none` that the OpenAI endpoint 400s on and
loses the llama.cpp rung it does take). `vocabulary()` is the policy's own `levels` plus the word
its off switch is asked for by (`none`, whatever shape `off` takes — a `Body` fragment is not
something a person types), and it is empty for a policy with no dial, where the note carries the
reason instead. Each row's title is `Agent::describe_effort(level)` — the policy's own sentence, built
with the route's address so the Ollama-native switch is the one named (`#2103`) — so a clamp is
visible *before* the click; `POST` refuses with that same sentence plus the vocabulary when `resolve`
returns `Omit`, which is what stops a clamp being reported as a success. The one agent is why this is a fact about
the dashboard and not about a conversation; a reload keeps the pick because the server owns it, and
`eclipse-web` stopping drops it.

`Agent::with_provider_config` now seeds the dial from the configuration it is handed, the same way
`from_config_with_env` does. It did not, and a hand-built agent holding `reasoning_effort = "low"`
sent the route default instead — the split `#276` exists to close, one layer down.

**The transcript column is the pane, and the gutter is padding on the scroll box (#237).** `#237`
took `max-width:800px/840px` and `margin:0 auto` off `.msg` and `#form`, because that made the
conversation a ribbon between two gutters while the sidebar ran to its own edge. A first pass at
the 0.38.13 redraw put a computed 840 px gutter back on `#log`/`#form`/`#statsrow`/`#statstrip`/
`#panel` — one gutter, still no `max-width` — and the person reading it said plainly that a narrow
chat is worse than no redesign: the column runs **edge to edge** now, and the only gutter is
`padding:20px clamp(16px, 2.4vw, 40px)` on `#log` with the same clamp on the composer, the
read-outs and the panel, so every edge lines up without a breakpoint. The test still asserts the
*absence* of `max-width` and `margin:0 auto` in `.msg` and `#form` and the presence of `padding:20px`
in `#log`, because re-adding a cap looks like a tidy-up. The person's turn is a bubble on the right
(`width:fit-content; margin-left:auto`) washed in `--user` at 13 % with a 28 % hairline and a
squared right corner; the model's turn is unframed; `details.tool` and `details.reasoning` are
glass cards (hairline frame, the row radius).

**A call's card is its phrase, split into a muted verb and a coloured argument (`#3099`, `#3103`).**
The row reads `● Ran cargo check -p eclipse-web` / `✓ Edited crates/x · +4 −4` — a state light (a 7 px dot
in the state colour, ember with a ping while running), the verb in `--dim`, the argument in the
colour of its kind, and the count the tool reported at the right (`exit 0 · 37 lines`, clipped at
46ch). The face glyph and the 3 px left rule are gone: at 24 px the emoji was decoration and the
column of rules read as a table.

The split is `eclipse_core::present::Target` — `verb`, `text`, `tail`, `kind` — the arm that wrote
the phrase records it, and it travels as `verb` / `target` / `tail` / `target_kind` beside `phrase`
on both the live `tool_call` frame and the replayed row. `calls::parts` reads it and the page
styles it; **the page keeps no table of verb prefixes**, which is what the phone did
(`ChatStyle.VERB_PREFIXES`, seventeen prefixes against core's forty-two phrases, silently unmatched
for the rest). `kind` is a vocabulary (`path` / `str` / `url` / `plain`), not a colour: `t-path`
takes `--kind-code`, `t-str` `--k-string`, `t-url` `--user`, and `plain` — a command, a job id —
keeps the row's own text, because a colour that means nothing is worse than none.

**A folded row names its argument (`#3099`).** A shell call's phrase is the single word `Running`,
so the argument is not in the sentence at all — it is the first line of `block`, whitespace-collapsed,
the rule the terminal clips by (`COMMAND_FLOOR`). The page drew only the phrase, so six finished
shell rows read `● Running` with the command nowhere but behind the fold; core now puts the
command head in `Target` too, so every surface has it without parsing an argument.

**A call that has returned reads in the past tense (`#2919`, `#3102`).** `Call::settled` is
applied wherever the surface knows the call is over — the terminal's `ToolState::Running` test,
the page's `state != running`, the chat's result event — so a finished row says `Ran`, `Read`,
`Wrote`, `Edited` instead of contradicting its own `✓ exit 0`. The page re-words a live card from
`phrase`/`verb`/`target`/`tail` on the `tool_result` frame (the renderer keeps each call's `Call` by
id, because the result event carries no arguments) and the chat rewrites its `Piece::Call` words
through `present::settled_words`.

`present::call`'s sentence is still the one vocabulary the CLI, the terminal, Telegram and the page
print — the card splits it, it does not replace it.

**The served route is on the list (`#2425`).** `turn_routes` has recorded which route and model
answered every turn since 0.37.12, but nothing read it: the pill printed `target` (what the next
turn will use) even after a hop, so a session whose `pc1` lane was down looked like it was talking
to Mistral while every turn was actually answered by `ollama-cloud` — and billed. `GET
/api/sessions` rows now carry `served`: `{turn, at_ms, hopped, route, model, target_route,
target_model, served_by}` from `SessionStore::last_turn_routes()` (one query: the highest `at_ms`
per session), with `hopped = served_by != "primary"` and `model` the answered route's configured
model (`Agent::route_model`). The page keeps it on the row (`li.dataset.served`), includes a hop
in `listSignature` so the pill repaints, and `paintModel()` prints the answering route in the
`--warn` colour with the target in the tooltip when `hopped`; a pick (`setModelTarget`) clears the
mark for the next turn. `null` for a session with no recorded turn.

**The pills are read-outs, not decorations.**

**The pills are read-outs, not decorations.** The live tick (3 s) also calls `gwRefresh()` and
`refreshEffort()`: the gateway pill's dot and the version under the wordmark follow
`/api/status` (the card's rows are rebuilt only while the card is open; a closed list rewritten
every few seconds is churn nobody reads), and the effort pill follows `/api/reasoning` for the open
session. A pick made in this page holds the pill for four seconds (`effortHeldUntil`) so a reply
that crossed the pick cannot put the old word back. The model pill needed no new call: the
`/api/sessions` row already carries `target` (route + model) and `listSignature` includes it, so a
pick from another tab rebuilds the list and `paintModel()` repaints.

**The mark is a crescent.** `assets/logo/eclipse-mark.svg` is the sun's disc with the moon's taken
out of its upper-right side (`CUT_R = 132`, offset `66, −34` in the 512 box), filled with a
hot-to-accent gradient and two glows built from the crescent's own shape. `build_logo.py` renders
the same numbers (rasters + `eclipse.ico`; `optics()` cuts less below 64 px so the crescent does
not thin to a sub-pixel). The file still names the four literals `mark_svg()` substitutes
(`#FF8A2B`, `#FFB45E`, `#FFF7E8` and `#05060D` — the last is the mask's cut, which is nearly black
so it hides under a luminance mask), so `GET /logo.svg` keeps the palette's colours and the test that
forbids the file's raw literals still passes.

**One control, three states (#236).** `#send` and `#stop` were two buttons for one job — `submit()`
disabled one and enabled the other, so a dead button was always on screen — and neither had a height,
so both stretched to the textarea. There is now one `button.go`, `align-self:center`, `height:34px`,
whose label, `aria-label`, class and `disabled` all come from `setGo('idle'|'starting'|'stop')`. It is
`type="button"` and dispatches itself: a submit button would also fire the form's submit on the same
click and race the cancel. `starting` is the gap before `run_id` arrives with the `session` event;
the old second button was enabled through that gap and swallowed the press.

**One column, one view (#235).** `main.cron` hides `#log`, `#statsrow`, `#status`, `#form`, `#thinkbar`,
`#notice` and `#open`, and it used to be a class only the cron button wrote — so a session row could
swap the transcript in behind a pane nothing would remove. `setView(view)` is now the single writer:
it sets the class, `cronBtn.classList.on`, `aria-expanded`, `cronPane.hidden` and `cronOpen`, and
`showCron(open)` is a one-line rename of it. The three switches that replace the column — `loadSession`,
the `+ New session` handler, and the SSE `case 'session'` — all call `setView('session')`. The test is
structural for that reason: it asserts the helper owns every dependent bit, that `classList.toggle('cron'`
appears exactly once in the page, and that each of the three switches calls it. Removing any one call
fails it (checked by mutation). It cannot see a *future* switch forgetting the call, which is what the
helper is for; a browser run is the only thing that would.

**One reader owns the pane (#1102, #1105, #1106).** Opening a session is two clicks that can
overlap, so `loadSession` takes a sequence number before its first `await` and every paint point
asks whether it still owns the pane; a slower read that lands after a newer click returns without
drawing, and only the owner writes the URL. The transcript is a window rather than a ledger:
`follow()` prunes when a row arrives and the reader is at the bottom, dropping the oldest rows down
to `LOG_KEEP_ROWS` once `LOG_MAX_ROWS` is passed and never dropping the newest one, which is the row
a live delta is filling. `clearLog()` stops the players it is about to detach — `pause`, drop `src`,
`load` — because a detached `<audio>` keeps its stream and plays on with nothing on screen to stop
it. Deleting the session a live turn is writing into is refused before the confirmation: the store
would take the write and leave the run writing an id that no longer resolves.

**Cron in the dashboard (#167).** One store, two front ends, and the boundary is `cron::Draft`:
the page's form and `cron add` both fill it in and both call `to_job()`, so "what a job is" is
decided once — name alphabet, a schedule `Schedule::parse` accepts, a non-empty prompt, a `workdir`
that is a directory. The route hands back the parser's own sentence, which is why the page and the
terminal refuse a typo in the same words. `JobView` is the *surface* shape (`schedule` as text,
`next_ms`, last outcome), deliberately not the file's: renaming a field for a page must not move a
key in a `jobs.toml` somebody wrote by hand.

Three boundaries worth keeping:

- **`run now` never runs in the request thread.** The handler spawns
  `<sibling of this binary> cron run <name>` and answers 202; `ECLIPSE_BIN` overrides the path so a
  test can point at a stand-in, then the sibling (`install.sh` puts the three binaries together),
  then `PATH`. The tick writes `last_started_ms` before it asks the model anything, which is what
  the pane polls for — this is the #112 defect not recurring rather than a new pattern. The `Child`
  is moved onto the blocking pool to be waited on (`#397`): dropping it reaps nothing, so every
  click used to leave a defunct process in the gateway's table for as long as it ran. The child is
  started with the dashboard's own `--profile` and `--config` (`#398`): it resolves its cron root
  itself, and a dashboard started with either as a flag has it nowhere in the environment it hands
  down, so the tick would look in the default profile for a job this handler just found elsewhere.
- **`enabled` is its own route**, not a field of the edit: a toggle is one bit, and sending a whole
  form back to flip it would overwrite whatever was typed in another tab since.
- **A name is the identity**, so `PUT /api/cron/:name` refuses a body that renames; remove-and-add
  is the honest way to rename, and the page fixes the field instead of pretending otherwise.

`cron::runs` reads the run files the tick wrote, splitting at the first `---`: the header is the
tick's (name, when, schedule, route), the rest is the answer. `answer` is the first line cut at
160 characters and `text` the whole thing cut at 4 000, with `chars` and `truncated` saying how
much was left — a cap that does not announce itself reads as a short answer.

**The model label.** The header prints `AppState::current_model()` — the agent's runtime choice
if there is one, else the name the config holds, else `(not configured)` — so a pick is reflected
on the next render, not only in the tab that made it. The picker's rows are built with
`textContent` (a model name is endpoint-written text) and a switch never touches a run in flight:
`Agent::set_model` swaps the provider the *next* run builds.

**Thinking and calls on the page** (`crates/eclipse-web/src/calls.rs`, `index.html`). Two things
the dashboard used to print in full are folds now, and neither touches what is stored or sent.

- Reasoning is a `<details>` with the text in the body and `thought · 4210 chars` in the summary
  (`#3101`: characters, counted once in core and carried on the `reasoning` frame — the page counts
  no newlines of its own),
  built by one function used by both paths — the `reasoning` event while it streams, and
  `m.reasoning_content` when a stored session is replayed — so a reload cannot unfold what the
  stream folded. `<details>`/`<summary>` is what makes it a key as well as a click. `#thinkall`
  expands or collapses every block in the transcript; it is hidden while there are none.
- **A tool call is a card (`#1179`), and its words are not this page's.** The phrase comes from
  `eclipse_core::present::call` — the same function the chat lane (`#1174`) and, next, the terminal
  read — because the three surfaces are read as one product and three tables answering one
  question is how they stopped agreeing. `calls::phrase` is the page's only door to it, and it
  passes no `described`: the run's tools live in the agent, not in this crate. What the page owns
  stays here: the mark (`calls::outcome`), the change (`calls::change`), the deliverable
  (`calls::deliverable`, `calls::written`).

  The card is a `<details>`: a 3px rule down its left tinted by the outcome, the face and phrase on
  the summary, the verdict as a count pushed right (`exit 0 · 14 lines`), and the one argument
  worth its own block — a command — in a `<pre class="block">` under the line. The raw `arguments`
  string is still the fold's body, one click away, because a call that failed is usually understood
  by reading them; the first line of the summary is never JSON. A second identical call arriving
  while the first is still `running` increments that card's `×2` instead of pushing a row, and two
  *finished* identical calls stay two cards — each has its own verdict.
- **The terminal draws the same vocabulary (`#1179` part C).** `Block::Tool` reads
  `eclipse_core::present` for its two strings and owns only the drawing: the phrase
  (`present::call`), the one argument worth a block — a command — as a `│`-gutter run under the
  line, and the verdict (`present::verdict`) as a count after it, arriving with the result and
  never while the call is running. `described` is `None` here because the view holds no tool
  registry; an unfamiliar tool is named, which is exactly `present`'s own fallback. A repeated call
  is `×N` on one row, and the count is decided in `repeated_calls` before the row is printed —
  collapsing only while the leader is still on screen (`i >= app.printed`), because a terminal
  cannot rewrite a row it has already printed and skipping the second copy there would drop a call
  nobody would see. `#2212`: a repeat is the same call and the same face — the two outcomes, the
  verdict and the diff rows — so a declined call and a failure never share a row, which is what a
  key of `(name, args, state)` let them do. `#1611`: when the call draws no rows — it is still
  running, or the store could not say what it replaced — `phrase.preview` is drawn in its place as a
  dim `│`-gutter run, so the terminal shows the file while the write is happening and the diff once
  it has happened; `App`
  takes the store with `set_checkpoints` (and `blocks_from` takes it too, so a resume draws the rows
  the live run did).
- `tool_call_delta` no longer streams argument bytes into a bubble: the row says it is working a
  call out and is then replaced by the real one. `#1611` finished that sentence: the row counts what
  has arrived (`→ working out a tool call… 13.2k chars · 58s`) instead of saying nothing for the
  length of a large argument stream, and the placeholder has a teardown (`dropComposing`) that its
  four block boundaries call. Before it, the pointer was nulled and the node left standing, so a
  turn that streamed arguments and then answered in prose — a cancel, a provider that gives up on the
  call, `ThinksAloud` in the test module — left `working out a tool call…` on screen forever as if
  the agent had wedged.
- **A write's file is its own field, not the command block (`#1611`).** `present::call` answers
  `block` for "the one argument worth a block" — a command, which Telegram and the terminal draw in a
  `<pre>` — and a write has no such thing to say: its content is the file, not a command line. So it
  travels in `Call::preview`, `PREVIEW_LINES` of it with a `… N more lines` tail, and each surface
  decides: the page and the terminal draw it, Telegram does not read the field at all (a phone is not
  where 421 lines get read) and its `write_file` line stays one sentence with a byte count. Keeping
  them one field would have made "show the file" and "show the command" the same decision on three
  surfaces with different answers.
- **A written file is a card (`#812`).** `calls::deliverable(name, arguments)` is the one rule
  that decides what a call row may hand over: `write_file` and `patch` answer the `path` they
  wrote, and `read_file`, `shell` and `script` answer nothing — reading a file is not producing
  one, and `script` names a script in the scripts directory rather than a file it produced. The
  path travels as `file` beside the result, and in `GET /api/sessions/:id` beside the stored call,
  and only when the outcome is `ok`: a row that refused offers nothing. The card fetches
  `/api/fs/list` once for the size and kind and `/api/fs/read-text` at the click, so reachability is
  answered by the route rather than promised at render, and both verbs go through the `#810`
  routes — the page never names a path of its own.
- **A result is not a block.** A stored `tool` message is the answer to the call above it, so the
  page attaches its text to that call's row (`tool_call_id` → the row) instead of printing it, and
  a turn with three calls is three lines. The row carries the terminal's mark — `⏺` running, `✓`
  ok, `⊘` refused, `✗` failed, and `⏸` waiting for an answer (`#3082`) — and the output sits behind
  the row with the arguments: the web has
  no tool log to open, which is the one place this deliberately differs from the terminal, and it
  is collapsed, so the default screen is the terminal's.
- **An edit is drawn as rows (`#656`).** `calls::change` parses a `patch` result in core and
  travels as `change: {added, removed, label, rows}` on the live `tool_result` frame and beside
  each replayed call in `GET /api/sessions/:id`. The page appends the server's `label` to the row
  and paints the rows in the fold — green add, red remove, dim context — with a 2px rule where
  the change begins and no `+`/`-` gutter. Live and reload carry identical rows because both come
  from one parse; a non-edit result still lands in the collapsed `<pre>`.
- **The verdict is a rule, and it is Rust.** `calls::outcome(result, live)` takes the tool's own
  `is_error` when a caller has it (the live stream does) and otherwise reads the stored text: a
  shell result opens with its exit code, a refusal contains "declined" (the same string test the
  full-screen interface makes, so live and replayed agree), anything else is fine. A call with no
  result is `running`, which is also what a session that died mid-call should say — except one the
  gate deferred (`#3082`), which is `waiting`: `GET /api/sessions/:id` reads
  `approvals::waiting` for the session and marks those calls `waiting`, with the `⏸` mark and the
  warn colour rather than the running ping, because the turn that called it has already returned.
  The message has no such field and must not grow one.
- **A parked turn is not a failure sentence in another surface's words** (`#3082`).
  `Error::AwaitingApproval` renders `Waiting::hint()`, which names
  `eclipse approve <session> --all` — right for a terminal, and wrong for a dashboard that has the
  `n waiting` press (`#3008`). The sentence stays as it is, because the CLI and the gateway read the
  same `Error`; the `error` frame carries `deferred: {session, calls}` beside it, and the page says
  what happened in its own words, names the pill, and keeps the command as secondary text. It also
  settles the call row (`settleWaitingCalls`, through `recordOutcome` so the per-id map says
  `waiting` too), which is what used to spin forever over a call nobody was running. A steer into a
  parked run is refused `409` (`steer_run`): the queue drains at an iteration boundary and a parked
  turn is inside one, so the words would sit behind a promise of a step that is not coming.
- The server carries the same facts twice: on the `tool_call` event as `phrase` + `block` + `icon`,
  with `verdict` added to the `tool_result` frame, and beside each message in
  `GET /api/sessions/:id` as `calls` — an array of `{phrase, block, verdict, state, icon}`
  index-aligned with `tool_calls`. Both paths call `present`, so a reloaded card and a live one
  cannot describe the same call differently. All of it is added next to the message, never inside
  it — the message shape is the model's, and leaving it alone is what makes `prompt_tokens` for an
  identical request byte-identical before and after this change.

**Naming a session** (`naming`, `Agent::name_session` / `Agent::upgrade_title`, `[sessions]
autotitle`). Stage one is written inside `drive`, between the user message landing and the first
request: the store's `title_if_unnamed` only fires on `title IS NULL`, so an imported title or a
person's is never relabelled. Stage two is `tokio::spawn`ed — deliberately not awaited, because a
name is not worth a second of the turn — and it makes exactly one request, with
`response_format: json_schema` set through the same `extra_params` path a hook uses. Its answer
goes through `naming::clean_reply` and then `store.set_title(.., Llm)`, which cannot overwrite a
`user` title: that is why the precedence is a `CASE` in the SQL rather than a check in the caller —
the task can land after a `rename`.

"One call per session" is the `title_note` column: `claim_title_upgrade` is a single `UPDATE` that
sets it to `trying`, so a resume, a second process or a retry finds it taken, and a refusal is
recorded in the same column instead of being retried. Children (`origin LIKE 'subagent:%'`) and
headless API sessions are never claimed: their derived name is enough and their calls would be paid
for by somebody who is not reading a list. Both stages sit behind `autotitle`, off in `Agent::new`
and on from the config, so a test that builds an agent by hand is asserting on the only request its
provider sees.

**One palette** (`crates/eclipse-core/src/palette.rs`, `palette_css` in `app.rs`). The terminal and
the dashboard had drifted into two brands — amber against `#5aa9ff` blue — because each kept its
own numbers. The table is the one definition: `view.rs` converts a triple to `ratatui`'s
`Color::Rgb` in a `const fn`, and `:root` in the page is generated from the same triples at render
time, so `index.html` contains no colour literal at all (a test asserts that, and asserts the blue
is gone rather than merely overridden). The page's surfaces are ours to choose, and the accent is
not: `the_page_is_readable_at_aa` holds text to 4.5:1 and the accent, marks and hairlines to 3:1 —
measured numbers, so a colour that fails changes the surface instead of the brand.

**One clock, three reads, and nothing on the hot path** (`#1595`). The page had no timer for the
session list: `refreshSessions` ran after a turn it had started and after its own writes, so a
session a terminal, a cron tick, a bot lane or another tab created was invisible until a reload, and
nothing on the page could answer "is this running". Both questions are answered from facts that
already existed, which is why this adds no writer, no socket, no schema and no `CONFIG_VERSION`:

- **`GET /api/live`** is `session::held_locks(store.dir())` on the blocking pool. Every run takes an
  exclusive `flock` on `<state>/sessions/<id>.lock` for the whole turn and writes `pid N` into it, so
  the kernel knows what is running — a `SIGKILL` included, because the lock goes with the descriptor.
  The read is one `readdir` and one non-blocking shared `flock` per file on a directory that may be a
  network filesystem, which is the same reason `list_tasks` is blocking.
- **The list** is polled with a signature — `id, updated_ms, title, messages` in the store's order —
  and an unchanged signature paints nothing. `refreshSessions` rebuilds through `replaceChildren`, so
  a blind 3 s rebuild would close an open row menu and jump the list; the signature is the only thing
  that makes a clock safe on a list a person is using. A write this page made, the archive filter and
  the find box still rebuild unconditionally, because they know more than the signature does.
- **The tail** is the same route with `?since=N`: `load_records_since` bounds the read by the store's
  own row number, so the pane gets the two rows a tick added instead of the whole transcript. The
  page keeps the last row it drew (and the oldest call still waiting for its result — a call's
  verdict is written on the call message, so a window that started after it would leave the row
  holding an hourglass over its own output), and appends through the same painters the replay uses:
  one stored record has one drawing (`paintStored`). A call row the pane already has is updated in
  place rather than drawn twice, which is what makes a resent call safe. Appending goes through
  `add()`, so `#339`'s `follow()` decides whether the pane moves — scrolled up, the reader gets the
  `↓ N newer` chip they already knew, not a yank.

  `#2547`: `pin()` records the offset it set (`pinnedTop`) and the scroll listener treats a scroll
  still at that offset as the page's own, re-pinning when following and the layout moved under it.
  Without that, the scroll event from the pin arrived after the status line below the pane had
  appeared (shrinking it past `JUMP_SLACK`), so `atBottom()` was false and `pinned` was cleared —
  the first long answer followed, and every turn after it stopped.

**A transcript opens at its end** (`#2525`). The first read of a session is `GET /api/sessions/:id?limit=50`
— `load_records_page` bounds the rows in SQL instead of `store.load` serialising the whole transcript
(which on a store with inline base64 pictures is megabytes and a replay loop of hundreds of rows before
the pane settles). The response stays the same array of messages and carries
`X-Eclipse-Has-Older: 1|0`; the page keeps `historyOldest` (the window's first `seq`), `historyHasOlder`,
`historyEpoch` and `historyUntil` (the reattached run's `#1601` cut-off). Scrolling within 120 px of
the top, clicking the `#older` row, or a window too short to fill the pane calls `loadOlder()`: it asks
`?before=<oldest>&limit=50`, draws the page through `paintStored` (filtering by `historyUntil` for a
reattached run), moves the new nodes just below `#older` with `log.insertBefore`, and restores the
scroll anchor through `pin(keep)` — the one assignment to `log.scrollTop`. While `prepending`, `follow()`
does nothing so the inserted page neither prunes nor jumps. A stale page read is dropped on
`historyEpoch` (bumped by `clearLog`), the same ownership rule as the first page; `tailSeq`/`tailCount`
stay the tail's cursor (the count is the newest row number + 1, not the rows on screen), and the tail
still reads `?since=` from `tailSeq + 1`.

`#3080`: an **attach** (`opts.untilSeq`, `#1601`) does not read the newest page. The replay skips every
row a live run owns (`seq > untilSeq`), and the newest page is at the other end of the transcript, so a
run that had written a page of rows left nothing to draw — an empty pane under a `↑ load earlier
messages` row, while `historyOldest` was already set. An attach reads `?before=<start_seq + 1>&limit=50`,
the page that ends at the run's own message, which is the one that carries its user line. `loadOlder`'s
guard is `#3081`'s ownership rule rather than a test for idleness: `attached = historyUntil !== null &&
tailId === null` may page (the frames own only the rows after `start_seq`), a run this page started may
not (`busy && !attached` refuses, and the re-check after the fetch uses the same condition), because its
frames paint the whole window. `paintOlderRow`'s `historyHasOlder` is what makes the row honest — a row
drawn on a pane that cannot page is a control that can never do anything.

One interval carries all of it plus `#723`'s panel read. A hidden tab asks nothing (`document.hidden`
is checked at the top of the tick, and `visibilitychange` runs it again on return), and a tick still in
flight when the next one fires is skipped, so a slow filesystem cannot stack reads. `running · <tool>`
is deliberately not here: the lock says a process holds the session, not what it is doing, and that
needs a status file written on the hot path — its own decision.

**A token has one job, and a row fill is one token** (`#1596`). `--rule` is the page's hairline — the
spine of a fold, the edge of a block, the line under a heading — and `--hover` is the row under the
pointer or the row you are on. The workspace pane painted its file rows with `--rule`, which is a
light grey block on a panel and drops the row's `--faint` size, date and mark to 1.21:1 (the name,
4.29:1) — a row that erases the columns it exists to carry, and a second answer to "which row is
this". Every row fill in the page, the rail's active session included, is `--hover`;
`a_file_row_fills_with_the_token_the_rail_fills_with` reads both declaration blocks back out of the
sheet and compares the token rather than the colour, so a list added later cannot reach for a third
one, and the row's own verbs carry no fill of their own (the colour change is the cue, as on the
rail's `⋮`). `:focus-visible` paints what hover paints, so a keyboard reader has a row-level "you
are here" and not just the verbs.

**Both pages come from `palette_css()`, and a token nobody emits is silent.** `login.html` is a
second `include_str!`, and it kept a hand-copied `:root` — `--accent:#5aa2ff`, one character from the
blue the dashboard's scan bans — so the one screen a person sees *before* they trust the dashboard
was drawn in another product's colours. It takes `{{PALETTE}}` now, plus the served mark and the
version, so the two headers are one drawing. The failure mode that made this a class rather than a
typo: a `var(--x)` whose `--x` is not in the block is **invalid at computed-value time**, and the
property then *inherits* — `--faint` was asked for four times in `index.html` and emitted never, so
the version rendered at the accent's full strength and disabled model rows looked enabled. Nothing
warns: not the browser, not a test that only checks "the accent arrived". So
`every_token_a_page_asks_for_is_one_the_palette_emits` reads the declarations back out of the
emitted block and requires each `var(--x)` in **either** page to be one of them, `var(--x, fallback)`
included. Adding a colour means adding it to the table, not to a page.

**The sidebar's two display rules, both on the page.** The `⋮` menu exists in the DOM whether it is
open or not, because a control built on hover cannot be reached by Tab; its items keep the same
`data-act` values the four buttons used, so the click handler and the routes are untouched. The
date sections are `section(updated_ms, now)` in the page and nowhere else: "Today" is the reader's
midnight, and the server only says *when*, as `data-updated` on the row, so the first paint is
already sectioned and the ordering inside a section stays the store's. Rows are partitioned, never
re-sorted — a page that sorted by its own key would be a second ordering rule to keep in step.

**Middleware order** (outermost first):

1. `guard_local_origin` (applies to every route, `/healthz` included):
   - the `Host` header must be `127.0.0.1`, `::1` or `localhost` (hostname compared; any
     port) else **403**; a missing Host is also 403;
   - `GET`/`HEAD`/`OPTIONS` are exempt from the origin half — nothing that reads is what CSRF is
     about — and a request with **no** `Origin` header passes it as a form post;
   - otherwise the `Origin` authority must equal the `Host` authority (case-insensitive, port
     included). `POST /login` with `Origin: null` is allowed: the credential is in the body, and
     refusing only locks out a browser pane that reports no origin;
   - a foreign origin is still allowed when the request carries that session's valid
     `x-eclipse-csrf` token (`logins.csrf_ok`), which only a page served from here can read;
   - everything else is 403;
   - it adds `Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline';
     style-src 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; base-uri 'none';
     form-action 'self'; frame-ancestors 'none'`, `X-Content-Type-Options: nosniff`,
     `Cache-Control: no-store`, `Referrer-Policy: no-referrer` to **all** responses
     including 401/403.
2. `require_login`: `/healthz`, `/login` and `/logout` are exempt; everything else
   needs a valid cookie. Unauthenticated `/` gets the 401 login form, other paths get
   401 `{"error":"login required"}`.

The CSP permits inline script/style because each page is a single embedded file. The
page writes server data into the DOM with `textContent`, and the index page is
server-rendered with escaping.

**Authentication**: the shared `web.auth_token` is the only credential. A successful
login creates a random 256-bit id (OS CSPRNG), stored in memory with a 12-hour TTL (at
most 32 at a time; inserting beyond that evicts the oldest). The cookie is
`eclipse_session=<id>; HttpOnly; SameSite=Strict; Path=/; Max-Age=43200`. There is no
`Secure` attribute (plain HTTP). **Wrong tokens get slower**: `LoginThrottle` lets two
attempts through, then makes each further one wait 1 s, doubling to a 60 s cap, and the wait
is asked for *before* the token is compared, so a locked-out guess costs nothing to refuse.
A restart clears the counter and invalidates all logins.

**Chat (`POST /api/chat`)**: body `{"message": ..., "session_id": ...?}`. An empty
message or invalid `session_id` → 400; a missing/empty `session_id` creates a new id; an id the store
does not hold is refused with **404** before the turn is composed (`#1510`).
Concurrency is a `tokio` semaphore of **4** (`MAX_CONCURRENT_CHATS`); the permit is held
until the run ends, and it is taken *before* the turn is composed — a `file` chip writes into the
attachments store and an `audio` chip spends a transcription, so a request the 429 refuses must have
done neither (`#2034`). The run is registered in `AppState::cancels` before the turn is composed for
the same kind of reason: `DELETE /api/sessions/:id` refuses a session with a live run, and a run
that appeared there only after composing left a window in which the session could be deleted and
its attachments wiped while the turn was being built — after which the run re-created the row
(`#2144`). A fifth concurrent request gets **429**. The run is a spawned task
that emits events over a channel, streamed as SSE. Event names and payloads:

| Event | Payload |
|-------|---------|
| `session` | `{session_id, run_id}` (first; `run_id` is what `POST /api/runs/:id/cancel` takes) |
| `delta` | `{text}` |
| `reasoning` | `{text}` |
| `tool_call_delta` | `{index, json}` |
| `tool_call` | `{call_id, name, arguments}` |
| `tool_result` | `{call_id, name, output, is_error}` — `call_id` is what pairs the two (`#366`); matching on `name` put the mark on the wrong row as soon as a turn called one tool twice |
| `stats` | `{prompt_tokens, completion_tokens, total_tokens, cached_tokens, prompt_ms, completion_ms, latency_ms, ttft_ms, tokens_per_sec, context_tokens, budget_tokens, window_tokens, ctx, effort, effort_detail, effort_session}` — once per model call; every usage field is `null` when the server did not report it, `budget_tokens` is `Agent::context_budget()` (0 when no window is known and no rail is in force), and `ttft_ms` is the runtime's own first-delta measurement. `window_tokens` is the *denominator* the bar ends at, and `ctx` is `Reading::text(12)` — the literal string the CLI prints, so the page does no arithmetic; `effort`/`effort_detail`/`effort_session` are the dial's `label`/`in_force`/`session` from the event's `report` (`Agent::reasoning_report()` on the run's own task, so the session's pin is in force — `#2517`); the page's row shows the label with the long form in its `title`. `window_tokens`/`ctx` come from the event's `reading`, the same `Reading` the cost row stores |
| `context_trimmed` | `{turns, messages, memory, memory_error, judgement, judgement_bullets, judgement_error}` |
| `schema_rejected` | `{error, retrying}` |
| `approval_request` | `{id, tool, summary, timeout_secs}` |
| `approval_resolved` | `{id, outcome}` (`approved`/`denied`/`timeout`/`cancelled`) |
| `message` | `{text}` (final text; always sent) |
| `cancelled` | `{}` (the run was cancelled; followed by `done`, never by `error`) |
| `error` | `{message}` |
| `done` | `{}` |

Keep-alives use axum's default SSE keep-alive. The page consumes the stream with
`fetch` + a stream reader because `EventSource` cannot POST, and reads it with `nextSseFrame`,
which frames on the wire format rather than on a blank line in a string: a blank line ends a
frame, several `data:` lines are joined with a newline (the format's rule, not a concatenation),
a `:` line is a comment, and `\r\n` is a line ending. An incomplete frame returns `null` and is
finished by the next chunk, so a read that lands mid-event cannot tear a payload.

**Approval flow**: for an `ask` tool the web approver generates a 32-hex-char id,
**registers the pending entry first**, then emits `approval_request` (so a fast answer
cannot race the registration), and waits for the first of: a decision from
`POST /api/approvals/:id`, the 120-second `APPROVAL_TIMEOUT` (→ `timeout`), or the
event stream closing (`events.closed()`, i.e. the browser went away → `cancelled`).
Only an explicit `approved: true` approves; every other outcome declines the tool. A
`RunScope` guard removes all of a run's pending approvals and its cancel handle when the
run task ends, so nothing is left behind. There is no abort handle: the task runs
`Agent::run_cancellable` with a token that is reachable two ways — `POST
/api/runs/:id/cancel`, and a `DisconnectGuard` dropped when the SSE body is dropped (tab
closed, reloaded, navigated away). Either way the run stops at its next boundary, the
stream emits `cancelled` then `done`, and the session keeps the prompt without a reply. The run's
*flag* is shared with the work it started — see `## Cancellation reach` — so the model request is
dropped, a child agent stops, and an MCP wait ends with its server.
Both are covered by tests.

**A question resolves once, and the card says which way.** `question_resolved` carries the id and
nothing else, so the card remembers its own outcome — the answer it sent, the decline it sent, its
fuse running out — and the note names it: `Answered.`, `Declined.`, `Expired — the run carried on
without an answer.` Every way into the card closes, the text input included; it stayed live, and a
line typed after the server had resolved the question posted to a route that answers 404. The clock
stops on the same word instead of freezing at `expires in 1s` beside a decision already made
(`#1301`).

### The terminal socket (`#813`)

The dashboard's terminal is the **only** socket in this tree. Every other live surface is SSE, and
the difference is the traffic: a keystroke is not an event. An SSE design would owe a `POST` per key
— a round trip per letter — and the answer would still come back on the stream the letters should
have gone out on. `axum`'s `ws` feature was turned on for this and nothing else.

One connection, one shell. The gates run in this order, and the order is the point: nothing is
spawned, and the slot is not even claimed, until every one of them has passed.

| Gate | Close code | What the pane shows |
|------|-----------|---------------------|
| no valid session cookie | `4401` | sign in again |
| `Origin` authority ≠ `Host`, or no `Origin` at all | `4403` | this page is not the dashboard |
| `[web] terminal = false` | `4404` | the key to set |
| a shell is already held | `4409` | another tab has it |

Each refusal is a *close* rather than an HTTP status because axum only lets a handler choose a close
code after the upgrade, and a code plus a sentence is the only thing the pane can draw — a 403 during
the handshake leaves it blank and silent. `same_origin` is stricter than the HTTP guard on purpose: a
websocket is a state change from the first keystroke, there is no CSRF token in a handshake, and
every browser sends `Origin` on one, so an absent header is a request that is not from a page at all.

**The pty** is four syscalls and no cleverness. `libc::openpty` with the pane's first size — 80×24,
because that is what every program is written against, and the page's `fit` addon corrects it in the
first frame — then `Command::pre_exec` runs `setsid`, giving the shell its own session and process
group so one `kill(-pid)` reaches everything it starts, then `TIOCSCTTY` on fd 0, which is what makes
the shell interactive and gives a ^C somewhere to go. `TIOCSWINSZ` on the master applies each
`{"resize":[cols, rows]}` frame the page sends from its `ResizeObserver`; a size outside 1..=2000 by
1..=1000 is dropped rather than passed on. The slave fd is closed in this process the moment `spawn`
returns: while the parent still holds one open, the master never reports the child as gone and the
pane would sit on a dead prompt.

**One blocking reader thread**, pushing 8 KiB chunks into a `tokio::sync::mpsc`. Not an `AsyncFd` —
that is tokio's `net` feature for a single fd — and the thread ends with the pty, where `EIO` on read
is how a master says the child is gone (end of stream, not an error). Writes go the other way on the
blocking pool, because a full pty buffer blocks, which is correct behaviour for a terminal and must
simply not block the reactor. Nothing is buffered to "fix" it: a terminal that answers ahead of the
program is lying about what happened.

**Closing kills the shell.** Every path out of the handler drops one guard, which sends SIGTERM to the
process group, waits up to 500 ms, then SIGKILLs and reaps. The slot is released only once the
process is gone, so reopening a millisecond later gets a fresh shell rather than `4409`, and a closed
tab cannot leave a shell behind.

**The renderer is vendored.** `@xterm/xterm` 6.0.0 and `@xterm/addon-fit` 0.11.0 are compiled in
with `include_str!` from `crates/eclipse-web/static/terminal/`, where `VENDORED.md` records the
versions and the three sha256s. They are served on unversioned paths with a one-year `immutable`
lifetime — the only responses in the process that are not `no-store` — which is why replacing one
means replacing the file and its hash in the same commit. `script-src` and `style-src` name `'self'`
for those files; the page's own code is still inline, and no remote host is named either way.

## Limitations

Deliberately not implemented (the authoritative list is the README TODO):

- Multi-channel gateways beyond Telegram (email, Slack, Discord, Matrix): CLI and web remain the
  core surfaces; a **bot** (#509) is a declaration plus a session (`origin = "bot:<name>"`), with
  Telegram wired as the first long-running gateway adapter (`crates/eclipse-gateway/src/telegram.rs`).
- Native non-OpenAI-compatible provider APIs.
- Any plugin execution model other than "run a command" — no WASM, no in-process scripting. MCP is
  the one other kind (`kind = "mcp"`; `transport = "stdio"` speaks JSON-RPC over a pipe,
  `transport = "http"` speaks Streamable HTTP with `Mcp-Session-Id` and an event stream back). What
  both transports leave unimplemented is the rest of the protocol: resources, prompts, sampling and
  roots.
- Plugin signing, a plugin registry, or any sandbox around plugin processes: a plugin is
  trusted local code.
- Published crates: **done as of 0.13.2** (2026-12-03). All four are on crates.io, published from
  the `v0.13.2` tag in dependency order. `eclipse-core` 0.13.1 went up alone before `eclipse-web`
  failed verification on an asset path that resolved only inside the workspace, so the first
  complete set is 0.13.2. Release binaries were already **done** — `release.yml` builds a tarball
  plus `SHA256SUMS` on a tag, and `v0.1.0` through `v0.13.2` are public with both attached.
- A complete `shell` sandbox: `[tools] shell_isolate` names a private process view (`process`) or
  a read-only root with a hidden-path list and an optional network switch (`fs`), both under
  bubblewrap, paired with per-call cgroups v2 (`memory.max` via `[tools] shell_memory_max_mb`,
  `pids.max` via `[tools] shell_pids_max`, and `cgroup.kill` on exit/timeout/cancel so even a
  double-forked daemon reparented to init dies with the call). What is still not bounded: there is
  no CPU quota (`cpu.max`), no I/O limit, and no seccomp filter; and on hosts without a writable
  cgroup v2 hierarchy (or non-Linux targets) the call degrades with a note in the result to the
  `/proc` descendant walk (where a double-forked daemon reparented to init survives if `bwrap` is
  also absent, and on non-Unix only the direct child is killed).
- TLS and multi-user auth (the dashboard stays loopback-only, single shared token).

Other honest limits found while documenting:

- `redact-secrets` scans tool results only: not the user's prompt, not the model's tool
  arguments, not the system prompt or `MEMORY.md`. It matches known shapes and can both miss a
  secret and mangle a fixture (`allow`).
- Logins are in-memory only.
- Token budgeting is a chars/4 heuristic.
- A cut stream is retried once and only before any text is shown, and a retried stream
  starts from the beginning: there is no resume, so a long reply that breaks after the
  first token fails rather than continuing. Nothing is replayed to the reader.
- `write_file` has no content-size cap; `confine` has a TOCTOU window.
- A plugin tool or hook runs with the user's privileges and no sandbox; its own `policy`
  field may say `allow`, which is a decision the manifest makes, not the config.
- `before_tool` hooks cost one process per tool call, and a plugin that hangs costs its
  timeout (up to 600 s) before the call is refused.
- Profiles share one plugin allowlist shape but not one allowlist: an overlay that sets
  `[plugins] enabled` replaces the base array rather than extending it.
- The session lock is advisory and Unix-only (`flock`); on non-Unix targets, and for
  anything that does not take the lock (e.g. `sessions show`/`export`), two processes can
  still read the same transcript. The lock also does not protect against `sessions
  delete`/`prune` run against a session that is mid-run.
- The web dashboard can rename, pin, archive and delete a session (`POST /api/sessions/:id/…`),
  but not export one, and it renders plain text.
- A cancelled run keeps the prompt but the turn is unfinished: the next run continues the
  conversation and answers the interrupted tool call with a placeholder, but the model
  never sees how that call would have ended.
- Cancellation is cooperative and boundary-checked; a provider that ignores the dropped
  connection (or a `shell` child that escapes its process group) can keep working in the
  background for a while after the run has already stopped.
- Whether `fetch` SSRF pinning holds behind `HTTP(S)_PROXY` is moot: the clients call
  `.no_proxy()`, so the environment's proxy is not a route the request can take.
- Non-Unix behaviour is untested; Unix-only protections (`0600`, process-group kill)
  are compiled out or weaker there.
- ~~The MSRV is declared but not checked in CI.~~ `ci.yml`'s `msrv` job builds every target on
  `rust-version = 1.95`, so the floor is enforced (#241); the suite runs in `verify` only (#1134).
- Release packaging: see the README. `cargo package --workspace --allow-dirty --offline`
  was re-run while writing these docs: `eclipse-core` verifies green; `eclipse-cli` and
  `eclipse-web` package but their verification builds fail offline, because a packaged
  binary crate verifies against a registry `eclipse-core`, which is neither published nor
  available offline (cargo falls back to a stale cached extract of an old `eclipse-core
  0.1.0`). Tarball creation works via `--no-verify`. This is inherent to packaging
  unpublished workspace members, not a defect in the manifests.

## Test coverage map

`./verify.sh` — format, `clippy -D warnings`, build, then `test`, all `--locked`, and the same
script CI runs. Numbers move; the shape does not. What the tests actually exercise:

| Area | Where | Covered |
|------|-------|---------|
| Config | `eclipse-core/src/config.rs` (35) | defaults (including `lock_wait_secs = 30`), TOML parse, unknown-policy rejection, env overrides and `api_key_env` precedence, XDG/`HOME` path derivation, explicit-vs-default missing file, starter config parses and matches defaults, refuses to overwrite, `auto_prune` default, `~` expansion, redaction of `api_key` and `web.auth_token` (the starter token itself is checked by the CLI integration tests); profile overlay merge, profile name validation, the environment/argument precedence, the default profile keeping the plain state dir, and plugin directory order; plus the in-place editor `setup` uses: filling a blank line, un-commenting a template key, not reaching into another section with the same key name, appending a missing section, and `0600` on the files it writes; `[tools] script` defaulting to `ask` and settable, and `scripts_dir` following the profile (the shared directory otherwise, always absolute); and the context starters: all three seeded where absent, re-seeding a directory that has them creating nothing and rewriting none of the three byte for byte, a profile that has never been used seeded exactly as a base install is, and an existing profile's files never rewritten (#295); and the shipped file itself: every catalogue key present, no prose beyond the three header lines, the hooks block the build defaults to, nothing `config check` calls unread, `config_version` stamped, the `.env` template naming every variable and setting none, an empty `.env` assignment reading as absent, a later empty line unsets an earlier one, an empty `Option<String>` loading as `None` through both `""` and `${VAR:-}`, and a source scan that fails when a new `ECLIPSE_*` literal is in none of the three classification lists; and the migration (`config/migrate.rs`): a shipped file is already current, a missing key is added, a default that moved is applied only where the file still held it while a chosen value survives, an unset key is added as a comment and not a value, a rename carries the value and comments out the old line, an unknown key is left where it is, a missing baseline degrades to additions, the stamp goes above the first table, and a file that does not parse is refused |
| Update | `eclipse-core/src/update.rs` (22), `eclipse-cli/src/upgrade.rs` (23), `eclipse-cli/tests/upgrade.rs` (21) | marker missing/broken/tarball, cache once across two runs and silent when the server is down (loopback server), `off` and no-marker making no request, answer parsing, the ancestor rule; the badge outliving the notice (still there on the third run while `notified` has been spent), clearing from the rewritten marker alone, the short commit a source install names, `off` hiding a cached answer, a week-old answer not being claimed, and `refresh` writing the cache once per period with the request counted; missing marker, release marker and a prefix with no binary refused, a dirty tree refused naming the files with nothing fetched or changed, `--check` exit 0/1/2 against a local bare repo, `--dry-run` running no mutating command, a full upgrade then "already up to date", debug passthrough, a failed build then a rebuild, a non-fast-forward refused, a checkout on a branch the track does not name refused (with an upstream of its own, so `@{u}` would have followed it), a checkout left on the deleted `develop` branch refused by the same sentence without hinting at a track that is gone, a remote with no `origin/main` refused by name, a file still carrying `track = "develop"` failing to load through the binary, `commits/main` chosen unless `[update] remote` is set, a held session refused (`held_locks` in `session.rs`); the real `install.sh --no-build` writing and removing the marker, and a real `install.sh --upgrade` leaving the three context files byte for byte beside a config it does not touch (#295); config and sessions byte-identical after an upgrade. All against local repos and loopback servers |
| The setup record | `eclipse-core/src/setup_record.rs` (6), `crates/eclipse-cli/tests/cli.rs` (2, `setup_records_…`) | a failed probe stored with the reason it gave and read back through the file; a second run replacing its entry instead of appending a second opinion beside it; the three disagreements named with the day they are from (a moved address, a recorded failure the file still points at — `warn` for the provider only — and a connection the file no longer names); no record means no row; and end to end, `eclipse setup` writing `state/setup.json` and `config check` naming both kinds of drift |
| Update badge on screen | `eclipse-cli/src/tui/view.rs`, `eclipse-web/src/app.rs`, `crates/eclipse-gateway/src/schedule.rs` (1) | the row at 80 columns right-aligned on the first line of the live region with the readout still on the last one, and no row at all when the install is current (`TestBackend` frame); `GET /api/update` reporting the cache the CLI reads, refusing a `POST`, and hiding the badge under `check = "off"`; the gateway's journal line naming both numbers and saying nothing when nothing was asked |
| Naming | `naming.rs` (5) | the first line becoming the name (collapsed, markdown noise stripped, punctuation-only refused), the cap cutting at a word and never inside a character, and `clean_reply` taking a JSON object while throwing away prose, the wrong key, eleven words, a full stop and the opening message handed back |
| Cron | `cron.rs` (29) | a view carrying the next fire and what last ran, a schedule shown in the form an editor submits back (and `hourly` = `every 1h`), a draft refusing an empty prompt, a bad schedule (in the parser's words), a bad name and a `workdir` that is not a directory, a draft that says nothing about `enabled` still being enabled, a run reading back with its answer, its capped text and the count of what was cut, and a job switched off keeping its prompt and schedule while leaving `due` empty |
| Session store | `session.rs` (59) | a person's title outranking the machine's and surviving a later attempt, the naming claim taken once and spent by a failure, a `delegate` child and an `api` session never claimed, a search finding a session by its name on both backends, the migration that adds the title columns to a hand-written old schema and records every existing title as a person's, message round trip (content, tool calls, tool call ids), dense `seq` ordering, persistence across handles, listing order/preview/title, corrupt row naming its `seq`, export (JSON shape, Markdown turns/calls/results/title), id and title validation, prune candidates (age/count/fallback), `auto_prune` outcomes incl. the 10 boundary and the protected session, memory round trip and validation and corruption, per-session scoping, `0600` database, lock exclusion (second holder refused, holder pid named, released on drop, per-session), the wait deadline, legacy import (once, idempotent, files kept, truncated tail dropped, mid-file corruption refused, sidecars imported verbatim, deleted sessions staying deleted), and search (text, tool arguments, hostile query syntax, hit position) |
| Tools | `tools.rs` (48), `netguard.rs` (5), `html.rs` (5) | dispatch/policy (deny, ask, unknown, bad JSON), confinement (`..`, absolute, symlink, dangling symlink), `read_file` bounds, shell output cap, timeout, grandchild kill, SIGKILL escalation, allowlist; shell `cwd` accepted in the workspace and in a skill's directory (and a skill's own script running there) and refused for `/etc`, `..`, an escaping symlink, a missing path, a file, an empty value and a broken skill's directory; fetch scheme checks, SSRF rejection, no-redirect, HTML conversion, raw, non-HTML; pure IP classification; HTML-to-text; `shell` finding a script as a bare command with `ECLIPSE_SCRIPTS_DIR` set, an allowlisted `shell` not letting a script stand in for a program, `cwd` accepting the scripts directory with the refusal naming it, `write_file` writing the scripts directory (before it exists too), staying in the workspace otherwise, refusing every other path (absolute, `..`, symlink, sibling prefix) with both roots named, and the approval line saying "(scripts directory)" |
| Search | `tools_search.rs` (8) | a regex match with its line and `file_glob` narrowing it, the ignored directories not walked and a path above the workspace refused, `limit` reported rather than silently short (and `offset` paging to the next page), context lines marked `-` against the match's `:`, file names found by glob and `count`/`files_only` modes, a pattern that is not a regex refused by name before anything is walked, binary files skipped and said to be, and the glob matcher itself (`*`, `?`, `*.tar.gz`, no over-match) |
| Context files | `context_files.rs` (13) | discovery from a nested directory to the repo root, the `$HOME` boundary, `.eclipse/AGENT.md`, plain-file precedence, per-layer placement and injection order, head+tail truncation with its marker, multi-byte safety, the total budget's drop order, a missing config directory, the skills index as the last labelled layer after `MEMORY.md` and outside the file budget, and the config reaching shared, profile and workspace skills and the index budget |
| Memory | `memory.rs` (9) | parse/render round trip, add/patch/remove/list outcomes, the budget refusing and handing back entries, atomic replace with no temp files left, `0600`, two writers in sequence losing nothing, a missing file, removing the last entry, multi-line entries |
| Skills | `skills.rs` (23) | every frontmatter shape the parser accepts (plain, quoted, flow, block, comments, empty, CRLF, BOM), nested and unknown keys ignored, each reported error (missing `name`, unterminated fence, empty body, unclosed quote or bracket, a directory, invalid UTF-8) and its reason, a broken skill kept out of the index and not shadowing a working one, precedence across the four roots with the winner's path named, category folders, the index's contents and its budget (drop order, the note, no index when nothing fits), the Hermes fixture loading unmodified, linked files, and path confinement including a symlink that leaves the directory |
| Memory tool | `tools_memory.rs` (4) | the four actions end to end, a full memory refusing with the current entries, a bad action naming the valid ones, the advertised schema |
| Skill tools | `tools_skills.rs` (14), `runtime.rs` (2) | a skill's body and the files it links, a linked file read and `..` / absolute / symlink escapes refused naming the skill, an unknown skill listing what exists and a broken one saying why, `create` writing a loadable file and reporting the path, `create` refusing an existing (or broken) name and bad names, `patch` once-only and refusing a result that breaks or renames the skill, `write_file` confined to the three directories and to the skill, a plugin's skill refused, a profile receiving new skills, the approval line naming the destination; the registry giving `skill_view` `allow` and `skill_manage` `ask` with nothing sourced from a skill, and an agent built from config carrying the index |
| Script tool | `tools_script.rs` (23) | the description taken from the first comment after a shebang, cut when long; a missing directory listing as nothing; the list sorted, with non-executable files flagged and a symlink out never read through, only the head of a file read, and a ceiling that says how many it left out; `list` with `name` or `args` refused; each wrong-typed argument `InvalidArgs`; running with arguments, with the scripts directory as `cwd`, no stdin, `PATH` and `ECLIPSE_SCRIPTS_DIR`; the refusal table (empty, `/`, `\`, `..`, absolute, missing, a directory, not executable); a symlink inside allowed and one outside refused; a script with no shebang told what to add; a timeout that kills the script's own child; the output cap; the approval line; `list` answered without a prompt under `ask` while a run is not; the registry carrying the tool and a description built once |
| Routes | `config.rs` (route tests), `router.rs` (19), `eclipse-core/tests/routes.rs` (10), `status.rs`, `eclipse-cli/src/tui/{mod,app,view}.rs`, `eclipse-web/src/{app.rs,index.html}`, `eclipse-cli/tests/cli.rs` | config: a route is a full config with no inheritance, `[provider]` as `default` and its presence rule, every load-time refusal naming the route or key (duplicate, empty name, `default` clash, missing `base_url` or `model`, unknown `fallback` entry listing the real ones, empty `fallback`), wrong-typed route values named, pinning by flag and by `ECLIPSE_ROUTE`, an unknown pin listing the routes; router (scripted providers): chain order, each route at most once, advancing only on a transient failure or a timeout, a 401 or 400 failing the run and naming the route, an exhausted chain listing its trail, no hop once text has been shown, a pinned single-route chain not hopping, the answering route reused on later turns, usage and the request patch following the answering route, the hop reasons; end to end over real sockets: the run falling back when the first server is down (`the_run_falls_back_to_the_next_route_when_the_first_server_is_down`), a pinned route failing instead (`a_pinned_route_fails_instead_of_falling_back`), `ECLIPSE_ROUTE` honoured, a 401 not hopping, an unknown route listing what exists, and no `fallback` behaving as before; status: the chain line, per-route rows, the last hop and the model following the route that answered; binary: the `route:` line only when something hopped, pinning by flag and environment, `config show` redacting every route key, `/status` listing the chain; #718: `providers()` grouping a chain by `base_url` (a `fallback` lane on the endpoint already listed is one provider, two lanes; a third lane adds no row, a second address adds one), `/model` drawing no provider step when there is one endpoint and one row per address when there are two, `route_to_pin` leaving the route alone for a lane on the address in force and moving it for a model on another, `/route` parsing with and without a name, and `GET /api/providers` returning the same grouping from the same function |
| Subagents | `tools_delegate.rs` (17), `session.rs`, `config.rs`, `eclipse-core/tests/routes.rs`, `eclipse-cli/tests/cli.rs` | the done-when (`a_subagents_answer_arrives_as_a_tool_result_with_its_own_usage`: the answer and the child's own usage in the result, the child's messages absent from the parent's session, the parent's own usage unchanged), an unknown route listing the routes, no `delegate` in the child's registry, the cap refusing the N+1st child (also five concurrent calls in one turn), a failing child coming back as a tool result while the parent run finishes, approvals forwarded with the route prefix, wrong-typed arguments naming the key, `describe_call`, the answer truncated around the usage footer, the readout; `[tools] delegate` defaulting to `ask`; `[provider] delegate` validated like `aux`; the origin tag round trip, `sessions list` marking a child and `--continue` skipping it; over real sockets: the child going to the delegate route without `delegate` in its request's tools, an unset role following the selected route and `--model`; binary: the `delegated:` line, `config show` and `/status` naming the delegate route |
| Errors | `error.rs` (4) | the retry policy's status set, every variant answering `kind`/`is_retryable`/`status`/`body`/`request_id`, and the rendering worth quoting (status, body, request id, hint) |
| Streaming | `stream.rs` (7) | SSE parser edge cases, accumulator (tool-call assembly, usage-only chunks, errors) |
| Provider | `provider.rs` (41) | local mock HTTP and SSE servers: bearer header, error mapping, incremental delivery (gated by a `Notify`), tool-call assembly, cut stream, JSON fallback, retry/backoff/`Retry-After`; the failure taxonomy (status/body/request id kept, unauthorized and invalid-request classified, a drop after the request went out not repeated by default and repeated with `retry_after_send`, a dead server giving up with the attempt count, an unreadable reply not retried, the option-naming hint, word-boundary field matching); the typed options (absent until set, on the wire when set, an out-of-range `top_p`, `tool_choice` overriding the profile, `extra_body` and a patch winning over it); and a cut stream retried once only when nothing was shown |
| Context | `context.rs` (8) | token estimate, trimming plan (oldest whole turns, latest turn and tool-call pairing kept, tool specs counted), and the plain trim note (its exact wording is asserted in the runtime tests) |
| Compaction harness | `compact/verify.rs` (11), `eclipse-cli/tests/cli.rs`, `eclipse-cli/src/compact_cli.rs` | determinism (two fresh compiles, byte-compared), the Session Log re-read row by row — a fabricated word, a ref moved to the wrong row, a call line naming a tool that was never called, and a result line naming the wrong tool each produce their own violation — a JSON tool result read through its encoding without a false alarm, `[tN]` refs counted as unreferenced rather than blamed, retention tallies that drop facts under a brutal budget and keep them all when there is room, the document measured against the middle's raw characters, an empty transcript answering zero instead of dividing by zero, and the two CLI commands end to end (text, JSON, unknown session) |
| Usage | `usage.rs` (8) | the OpenAI shape, cached-token details, llama.cpp `timings` with `prompt_n + cache_n`, `usage` winning over `timings`, a silent server, decode speed falling back to wall time, totals and cache ratio, garbage fields |
| Runtime | `runtime.rs` (59) | the naming pass (the opening message naming the session before the first request, a resumed session named by its first message, the one call replacing the derived name and asking for JSON, a refused answer leaving it in place, a rename landing first winning, a hand-built agent naming nothing); scripted provider: tool loop, policy gating, trimming, the judgement pass (one bounded call per dropped range, validation, failure fallback), handoff reuse/save/invalid/corrupt/save-failed/per-session, per-session serialisation, dangling-call repair, max iterations, invalid id; cancellation: mid-request stop with the prompt kept and no reply written, an already-cancelled token writing nothing, and a cancelled tool call repaired on the next run; plugins: a plugin tool running through the loop, a guard refusing `shell` from a manifest, a guard pre-empting the approval prompt, prompt fragments appended, and `from_config_with_env` loading only enabled plugins while reporting a broken one; a run reporting one `TurnStats` per request with the measured prompt size, budget, and time-to-first-delta; the loop knobs: a per-run budget below the agent's (and the error naming it), a budget of 0 read as 1 turn, an agent gate of 0 read as 1, `[agent]`/`[tools]` values reaching the agent from the config, three 250 ms calls finishing in about one call's time at gate 3, results committed in the model's order when completion order is the reverse, approvals never overlapping, a cancelled concurrent turn writing no partial results (and both dangling calls repaired next run), and a one-call turn still emitting call-then-result |
| Redaction | `eclipse-core/src/redact.rs` (33) | every pattern firing and its near-miss not firing, `allow` as a literal, idempotence, labels never re-matched, ordinary prose and logs byte-identical, a fuzz round, and pathological runs that must stay linear |
| Hooks reachability | `hooks.rs` (18), `config.rs`, `runtime.rs`, `tools_delegate.rs`, `eclipse-core/tests/hooks_wiring.rs` (4), `eclipse-cli/tests/cli.rs` | default-on with `[hooks]` absent, `order = []` registering nothing, unknown name / table outside `order` / unknown key / bad `allow` each refused naming the file, the model receiving redacted text, the session (raw SQLite and WAL bytes) storing it, a delegate child redacted and, without the child's hooks, not; the note once per run; `config show` printing the order and the points |
| Plugins | `plugins.rs` (24) | manifest parsing (every section, `deny_unknown_fields`), name/directory match, newer `api`, allowlist gating, profile shadowing, the explicit `override` rule and its refusal, missing command, `kind = "mcp"`, inline vs file schemas and a missing schema file, prompt fragments (order, missing file, both/neither), provider-profile ordering, a command tool's stdin JSON and exit-code error, workspace cwd plus the reduced environment, timeout, `before_tool` refusal and fail-closed spawning, `after_tool` rewrite and no-op, the payload naming the `call_id` (and `null` when there is none), and the shipped `examples/plugins/` loading cleanly; `ECLIPSE_SCRIPTS_DIR` reaching a tool process and a hook process, and `PATH` left alone |
| Cancel | `cancel.rs` (4) | starts unset and latches, clones share one flag, `cancelled()` wakes a waiter and returns at once when already set |
| Token | `token.rs` (2) | random hex and constant-time compare |
| Palette | `eclipse-core/src/palette.rs` (2), `eclipse-web/src/app.rs` | the numbers the page is held to (body 4.5:1, the accent and the marks 3:1, text on an accent fill 4.5:1), the accent staying warm rather than drifting blue, `:root` generated from the table, the old blue gone rather than overridden, and no colour literal left in the stylesheet |
| CLI units | `markdown.rs` (10), `ui.rs` (14), `repl.rs` (5), `main.rs` (4) | markdown rendering rules, event printing and `sanitize`, history round-trip/cap/unreadable file; in `main.rs`: the `clap` definition is valid, global/`run` flag parsing, auto-prune report wording |
| Slash commands | `eclipse-core/src/commands.rs`, `main.rs`, `repl.rs`, `tui/mod.rs`, `tui/view.rs` | the table (no word listed twice), `lookup`, `matching` in table order and per front end, `complete` unique/several/none and only inside the command word, alias and argument spelling, `help` aligned and per front end, `parse`; **drift**: every command the table gives each front end is handled there, and neither front end runs a near-miss the table does not list; REPL completer: candidates for `/ne`, none for prose; TUI key map: `/` opens, arrows move, Tab fills, Enter runs, Esc closes, a letter re-filters, no menu for prose, a paste, or while an approval or picker is up; the menu's rows, window and width at any size |
| CLI presentation | `eclipse-cli/src/status.rs` (13) | token and duration shortening, the bar (clamping and the sub-cell sliver), a fresh status admitting it knows nothing, context/speed/cache on the line, a silent server showing `--`, session totals appearing on the second request, the panel's rows, and empty sections omitted |
| Opening pane | `eclipse-cli/src/tui/view.rs` (10) | the wordmark at 47 columns and the name in words below that, no braille, the facts one blank line under the art and never on an art row, no line past the width at any width from 20 to 140, the tool count, skills listed by source without being counted as tools, no skills section when there are none, the session column following the app, and the wrapping and truncation rules the transcript shares |
| `/plan` | `eclipse-core/src/plans.rs` (11), `eclipse-core/src/compact.rs` (the `## Plan` block), `main.rs` (the repl verb, the status segment), `tui/mod.rs` (the verb, the store read after a `plan` result), `tui/app.rs`, `tui/view.rs` (the panel), `eclipse-web/src/app.rs` (`plan_json`, `GET /api/sessions/:id/plan`) | the rules a surface would otherwise re-invent: a merge patches in place and appends what is new, an empty step is refused with a sentence naming the item and the list is untouched, two `in_progress` steps keep the first and name the ones demoted, the four counts and `finished/total`, `#550` shown for an all-digit id; the summary is one string (`plan 3/8 · next #550`) and the printed list leaves the finished steps out until `--all`, counting them; the handoff carries the six active steps of eight in order with their ids and none of the finished ones, stays byte-identical twice with the plan in it, and a step containing a heading cannot open a section; the plan revision is part of the handoff's cache key; `/plan` in the REPL and in the full-screen interface reads the store and says so when there is no plan; the TUI draws the panel above the prompt and the `plan` call stays one line with its output never drawn; the endpoint's JSON is `plan_json`'s, exactly one item has `current`, and a session with no plan answers `null` |
| `/yolo` | `eclipse-cli/src/yolo.rs` (7), `main.rs` (gate per turn, the repl verb, the spawner), `tui/mod.rs` (the approver per turn, the verb), `status.rs` (panel + readout), `tui/view.rs` (fact + bar), `cron_cli.rs` (refusal), `eclipse-cli/tests/cli.rs` | the assertions are on the tool outcome, not the screen: a `read_file` under `ask` with nobody at a keyboard is declined, and under `/yolo on` the model is sent its content; `/yolo off` inside a `--yes` session declines it again; `config.toml` is byte-identical after a toggle and a fresh process with the same file is back to `ask`; `cron add` refuses a stored `/yolo`; the panel says `approvals auto` against `ask` and the value is amber only when automatic; the readout says `approvals: auto` only while on |
| `/profile` | `eclipse-core/src/config.rs` (`Where`, `where_am_i`), `eclipse-cli/src/profiles_cli.rs` (7), `main.rs`, `tui/mod.rs`, `eclipse-cli/tests/cli.rs` | the four paths come from the loader's own functions — the test configures `[sessions] dir` with a `~`, then asserts `/profile`'s text contains `cfg.sessions_dir`, the path `doctor::check` names in its own finding, and the header `settings_cli::table` prints, so a second derivation fails here; the overlay line appears only when the profile has its own `config.toml`, and says it wins; a session with no config file and no `HOME` says so instead of printing empty values; a named profile does not claim to be the default; the list marks the profile in effect and counts each store (`2 sessions`, `no sessions yet`), counting a store the profile moved with `[sessions] dir` where it actually is (`3 sessions`, with the default state directory empty); the refusal names `/new` and `--profile <name>`; the REPL answers all three (`/profile`, `/profile list` — asserted **equal** to `profiles_cli::list`, `/profile work` refused) and leaves the session untouched; the end-to-end binary test runs a session started with `--config` and asserts the config line is that file, not the default path |
| profile policy | `reasoning.rs` (off switches, the host matcher), `provider.rs` (`RequestPolicy`, `apply_request_policy`, `ModelLimits`), `plugins.rs` (`ProfileDef.request`, `profile_from_def`), `provider_report.rs`, the two shipped manifests | the exact body for `xhigh`/`minimal`/`none`/unset on **both shipped profiles read from `plugins/`**; a non-reasoning model gets no field and its off switch is a fragment (`chat_template_kwargs`) not a level; `think = false` reaches `127.0.0.1:11434`, `ollama:11434`, `ollama.lan`, `my-ollama.internal` and **not** `ollama.com`, `api.ollama.ai` or `llama.mhnets.com`; the same manifest sends `reasoning_effort: "none"` to the cloud and `think: false` to a native port; `num_ctx` lands at the field the manifest names (`n_ctx`); `max_output` clamps 4096 down to 2048 and applies when unset; a per-model cap beats the profile's; `temperature = "omit"` removes a value the config set; a rejected `response_format` is dropped while an accepted one survives |
| `/reasoning` | `eclipse-core/src/reasoning.rs` (18), `provider.rs` (5), `runtime.rs` (the dial), `plugins.rs` (`ProfileDef.reasoning`, per-model entries), `eclipse-cli/src/reasoning_cli.rs` (9), `main.rs`, `tui/mod.rs`, `tui/app.rs`, `tui/view.rs`, `plugins/provider-profile-*` | the clamp goes down and never up (`xhigh`→`high`, `max`→`high`, a floor of `medium` for `low`), a declared `map` beats the ladder (`medium`→`high`, `xhigh`→`max`), `none` is never a clamp target and a wire with no off switch refuses it by name; a bool-valued field sends `true`/`false` and never a level; an off-only model refuses an enabled ask as `NoLevels` rather than sending a level it ignores; a bespoke level a custom wire lists passes through; **the effort is read per request**: one provider, `low` → `high` between two identical bodies with no rebuild; ollama-cloud's `xhigh`→`max`, `minimal`→`low`, `none`→`none`, and never `think`; gemma's off-only entry sends no field for `high` and `none` for `none`; the shipped llama.cpp/manifest defaults resolve the same way as the built-in policy; the report is silent about a level that matches the file and says `xhigh → sends high` when the wire clamps; `/status` gains the effort line only while a session override is in force; **the screen dial is tested where it draws** — folded as one summary row with a count and no body line, `full` showing the tail, `hide` contributing no lines at all, and `clamp 40` with exactly one ellipsis |
| `/gateway`, `/platforms` | `eclipse-cli/src/gateway_view.rs` (15), `gateway_cli.rs` (`unit_path`), `main.rs`, `tui/mod.rs`, `eclipse-cli/tests/cli.rs` | a `Host` fake drives a running unit, a stopped one and one installed for another profile; the age is `uptime − ActiveEnterTimestampMonotonic/1e6` (`2 h 42 m`), a start ahead of the boot clock is `unknown` rather than negative, and `0` means never; down says `down` in all three rows (state, age, port) with `eclipse gateway start`, a missing unit says `not installed` with `install`; **a port nothing listens on is answered in under 500 ms, asserted on the elapsed time as well as the text**; a port that answers under an inactive unit says so instead of printing "down" beside "answers"; another profile is reported as another profile, the same profile over a different file says which file this session read, and a session with no config file declines to compare; an unparseable `jobs.toml` is reported instead of counted as zero, and a job started-but-unfinished is `running`; `/platforms` says `none` with the columns a row would have and `PLATFORMS` is empty; the config, the unit and the jobs file are byte-identical afterwards and the session store is never created; the end-to-end binary test runs `/gateway` and `/platforms` in a `--plain` session with a stand-in `systemctl` on `PATH` and a scratch `HOME`, and asserts the unit's pid, the port from the unit's config, `newest run brief: ok`, `not this session's`, and the jobs file unchanged |
| `/retry` | `eclipse-cli/src/retry.rs`, `main.rs`, `tui/mod.rs` | the last **user** row is found under the debris of a failed turn; a run parked on a tool call is refused and named; no session and no question are two different refusals; and the end-to-end test drives a 502 then an answer and asserts on the store that the question is stored once with one answer against it |
| `/bg` and `/tasks` | `eclipse-core/src/tasks.rs` (16), `eclipse-cli/src/bg.rs` (3), `main.rs`, `cron_cli.rs`, `doctor.rs`, `tui/app.rs`, `tui/mod.rs`, `tui/view.rs`, `eclipse-web/src/app.rs`, `eclipse-gateway/src/api.rs`, `eclipse-cli/tests/cli.rs` | the registry round trip (write, list newest-first, load, a rejected id, a file that does not parse skipped, a temp file ignored); the pid rule in three cases — a stored `running` whose process has exited is `died`, a recycled pid with a different start time is not the same task, and the live process is; `Tracker` writing each distinct line once and finishing with a reason; the report (empty, a running row with its state/age/last, and the prompt); `/bg` as a word rather than a prefix; the refusal sentence; a prompt cut on a word boundary; `choose` by row number, full id and unambiguous prefix (and refusing an ambiguous one); the end-to-end binary tests: **`/bg` returns before the run finishes** (`/tasks` on the very next line prints a live state, the entry does not settle, and the run then completes on its own into a stored session that `sessions list` names), `kill -9` leaving an entry that reads `died` while the file still says `running`, `SIGTERM` cancelling the turn so the entry says `stopped` and the session keeps the question with no answer, a run/cron job/gateway refusing `/bg` (and the refused job not being written), and `/tasks` with no registry printing one line without creating the directory; `doctor` naming a died entry with a repair that removes the entry and not the transcript, staying quiet when no task was ever started, and reporting a live task as healthy; and `#713`'s surface: `Registry::rows` and the printed table agreeing line for line from one fixture (the words, the age, the `last` line with its detail folded in), `stop` signalling a live child and reaping it, refusing a settled one and an unknown id, the dashboard's `GET /api/tasks` answering those same rows, `POST /api/tasks/<session>/kill` sending `SIGTERM` to a real child, and the sidebar line being `hidden` at zero and carrying the count when a run exists |
| Command table | `eclipse-core/src/commands.rs`, `tui/view.rs` | `Args::{None,Shown,Unshown}` separates "takes an argument" from "the table spells it": `/model 3` still parses and still completes with a space, and `/help` says `pick a model (↑↓, enter)` instead of `[number|name]`; `/new something` is still an unknown command and `/set <key> <value>` still spells its arguments |
| Launch hints | `eclipse-cli/src/tui/view.rs` | the row names `!command` in full at the widest tier, `!command runs a shell` at the next, `! shell` as the floor — each tier fits the width that selected it, and the pane carries it (a feature nobody advertises does not exist) |
| Transcript printing | `eclipse-cli/src/tui/mod.rs`, `tui/view.rs`, `tui/app.rs` | the watermark is a block boundary: unfolding a printed block prints nothing and loses nothing (the printed part keeps the height it was printed at, whatever `^T` does), a toggle still opens the block that has not been printed, a reflow moves the printed part without reprinting it, a block is only finished once it stops changing, and `/clear`, `Ctrl+L`, `/new` and `/resume` reset the watermark so the next transcript starts on screen |
| CLI binary | `eclipse-cli/tests/cli.rs` (66) | `config init` (token, `0600`, never printed, `--force`), `run` without provider, incremental streaming output, piped output has no ANSI, `sessions` list/show/rename/delete/export/prune (`--force` boundary), `show` memory section, REPL without a TTY and on EOF (no history file), auto-prune cases, a second process refused while one holds the session (naming the holder pid) and the lock freed by killing it, SIGINT cancelling a run in-flight (exit 130, `[cancelled]`, prompt kept), `plugins list` (enabled/off/broken visibility), a broken plugin warning without stopping a run, profile overlay + per-profile sessions + `profiles list`, a `--max-iterations 0` refusal, `run --help` documenting the flag, and the first run: `setup` taking a fresh install to a config that really runs a prompt (against a local server, `0600` files, token in `.env` not the config), a second run keeping the token and the lines it never asked about, bare `eclipse` with no stdin failing fast instead of hanging, and the first-run question setting everything up in one go; the context files reaching the model labelled and in order, `context show` printing them, the memory tool writing the profile file, refusing past its budget, and `memory list`/`prune`, `context show` printing the skills index with byte counts, the broken skill and the drop note, `skills list` (source, path, the broken reason, which path won and what it shadowed, `--json`), `skills view` on a verbatim Hermes skill with its linked files and an unknown name failing, and `skills validate` exiting 1 naming each broken skill and 0 when there are none; `scripts list` with no directory, as text and as JSON, `cat` with its shebang, `run` passing arguments and exiting with the script's code, each refusal with a reason and exit 126, `script` in `tools list` and `tools schema`, and the two-run test: one `eclipse run` writes a script and runs it, a second calls it by name (against a mock provider, both transcripts asserted) |
| Web | `eclipse-web/src/app.rs` (102), `calls.rs` (11), `startup.rs` (4) | login/401/cookie flags, logout, login store cap, Host and Origin checks, hardening headers, `/healthz`, index rendering/escaping, session endpoints and bad ids, chat validation (400/503), 429 concurrency cap, SSE event sequence and per-chunk `delta`, `context_trimmed`, approvals (approve, deny, timeout, disconnect cleanup), `POST /api/runs/:id/cancel` (stops an in-flight run, `cancelled` + `done`, provider future dropped, run then 404s; 400/404 for bad and unknown ids), a closed connection leaving the run to finish (a reload mid-run keeps the turn server-side), a per-run `max_iterations` reported in the `session` event and refused when 0, the model picker (`GET /api/models` against a real stub endpoint, `POST /api/model` picking and resetting with the header re-rendered from the agent, a null that is not an absent field, a blank name refused, 502 on an unreachable endpoint), the reasoning routes (`GET` serving the route's own vocabulary — four rungs and no `none` for `openai`, three plus `none` for `llamacpp`, nothing but a reason for a profile that declares no control — and `POST` moving the level two otherwise identical request bodies carry, `default` clearing it back to the file, `none` refused on `openai` with the policy's sentence, a body naming no level refused, and the config file byte-identical afterwards with the settings page still reporting the file's level), `GET /api/update` reading the same cache the CLI does and answering a POST with 405, loopback bind rule, token-length rule; the tool-call phrase (`calls.rs` delegating to `present`: the phrase and block a call reads as, an unknown tool named and never its arguments, an MCP name drawn from its parts), the change beside the stored result (the count, the kinds, the text), the phrase travelling on the `tool_call` event, and the replayed session carrying `calls` beside `tool_calls` with the arguments byte-identical; the verdict off a stored result (exit code, a refusal, no result at all → running), the live flag winning over the text, and the four glyphs; the palette generated from the table (the accent as a custom property, the old blue gone, no colour literal in the stylesheet) and its AA numbers; and cron in the dashboard: the list as the same `JobView` the CLI prints, a write with no token refused and writing nothing, a new job landing in the file the tick reads, a schedule refused in the parser's own sentence, a taken name as 409 rather than a second block, an edit rewriting rather than appending, a rename through the edit route refused, a job switched off staying in the file with no next fire, a removal keeping the run logs, the logs route answering with the text after the tick's header, `run now` answering 202 before the stand-in tick finishes, and the page carrying the pane and calling those routes |

Not covered by any test: markdown on a real terminal, `confine` TOCTOU, non-Unix targets,
login brute-force, the interactive `rustyline` path (only
its history file handling), a provider that ignores the dropped connection, and a real
provider (all provider tests use local mock servers). The browser side of the Stop button
and the lock's behaviour across *unrelated* hosts are checked by hand, not by CI.

## Dependencies

From the workspace and crate manifests (`Cargo.lock` is committed; CI builds with
`--locked`).

| Dependency | Used by | Why |
|------------|---------|-----|
| `tokio` | all | async runtime (processes, timers, sync, net) |
| `reqwest` 0.12 (`json`, `rustls-tls`, `stream`; default features off) | core | HTTP client for the provider and `fetch`; rustls means no OpenSSL |
| `serde`, `serde_json` | core, web | wire types, session files, SSE payloads |
| `toml` | core | config file parsing and redacted output |
| `url` | core | `fetch` URL parsing and host vetting |
| `thiserror` | core | the `Error` enum |
| `async-trait` | core, cli, web | async `ChatProvider`/`Tool`/`Approver` traits |
| `getrandom` | core | OS CSPRNG for tokens and ids |
| `libc` (unix only) | core | process-group signalling for `shell` |
| `clap` 4 (`derive`, `env`) | cli, web | argument parsing, `ECLIPSE_CONFIG` env binding |
| `anyhow` | cli, web | application-level error context |
| `rustyline` 19 (default features off, `with-file-history`) | cli | REPL line editing and history |
| `axum` 0.7 | web | HTTP server, routing, SSE |
| `futures-util` | web | stream plumbing for SSE |
| dev: `tempfile` | core, cli, web | temp dirs in tests |
| dev: `tower` 0.5 (`util`) | web | `oneshot` to exercise the router in tests |

Not used: no OpenSSL, no HTML-parsing crate (`html` is hand-written, std-only), no
markdown crate (the renderer is hand-written), no YAML crate (the `SKILL.md` frontmatter
parser is hand-written: the offline registry has none, and a dozen keys do not justify a new
dependency), no JS build step.

## Sight: how a picture reaches a model (`#346`)

**What `sight` asks is the person's words, not the composer's marker.** A picture-only turn's
content *is* `--- attached picture: shot.png (image/png) ---`, so it used to be handed to the
describe route as the question and the default one in `describe_request` was unreachable from the
dashboard (`#383`). `vision::asked_text` drops marker lines; a message made only of them has no
words at all.

**The describe call is cancellable, and its answer is capped and redacted.** It was the one request
in the loop with no `select!` on the run's flag, so pressing Stop during a description waited for
that route to answer or time out; and the text went onto `ImagePart.seen` and into the next prompt
exactly as the route sent it (`#386`). `vision::describe_text` redacts first, then cuts at
`DESCRIPTION_CAP` (8 000 chars) with the cut marked — a description is one answer about one picture,
not a document, and it rides in every later request of the session.

`Message.content` stays `Option<String>` and gains `images: Vec<ImagePart>`. That is the whole
reason this section exists: 128 places read `.content` for text — compaction, memory, the
transcript, naming, cassettes, delegate — and an enum there would have rewritten all of them to
arrive at the same string. The wire shape is built where the wire is built.

- **`Message::wire_content()`** returns the API's `content`: a plain string, or the parts array
  `[{type:text}, {type:image_url}]` when the message carries pictures. `request_body_with` calls it
  and drops the `images` key, which is the store's shape and never the wire's. A message with no
  pictures takes no branch, and `a_text_only_message_serialises_exactly_as_it_did_before_pictures_existed`
  asserts the exact bytes: the whole history goes through that loop, and one changed byte throws away
  every warm prefix cache.
- **`ImagePart { name, mime, url, seen }`** — `url` is a `data:` URL, because the bytes have to
  travel with the message; `seen` is the description, written once on the turn that attached it
  (`SessionStore::set_image_seen`) and read back by every later request. Without it a session that
  once attached a screenshot pays for the same description on every turn afterwards, and the prompt
  for a past turn changes under the conversation still talking about it.
- **`vision::Choice::plan()`** is pure: the mode, the turn provider's declared capability, the
  describe route's manifest, and the picture count in; `Native`, `Describe { route }` or a refusal
  sentence out. The sentences live in core (`vision::no_native`, `described_block`, `cloud`) so the
  CLI and the dashboard cannot describe the same refusal two ways.
- **`Runtime::sight`** runs on the last thing before a request: after hooks, preambles and documents,
  so nothing can slip a picture in behind it. `text` rewrites each picture-bearing message into text
  with a block that says where the account came from; the stored history keeps the picture.
- **One fallback.** `auto` + a backend that refuses the part (400/422 naming `image_url`) gets one
  second attempt, described, and no third: a loop over a refusal is a way to spend money failing
  slowly. It fires only on a turn that carries a picture — the matcher reads the error body, and a
  provider echoing the user's words ("does this tool support image uploads?") answers a 400 naming
  `image` — and the refusal is remembered for the rest of the process (cleared by `/model` and
  `/route`), so the next picture goes straight to the describe route.
- **`ChatProvider::can_see()`** defaults to `false`; `OpenAiProvider` answers from its profile's
  `vision`. It is asked of the provider answering the turn, not the one the agent was built with:
  `Router` answers for the route it starts on and `RecordingProvider` for the provider it wraps, so a
  `/route` or a chain cannot leave the plan describing a picture for a model that would take it.
  `doctor` reports `native` with no route declaring vision, and `text` with no route.
- **`ImagePart::from_data_url` is the one door**, and it decodes: the payload goes through a small
  hand-rolled base64 decoder (no dependency worth this), so `data:image/png;base64,` is refused for
  carrying no picture, invalid base64 is refused as such, the size cap is the *decoded* length, and
  the first bytes have to match the header's type (`looks_like_picture`). Measuring the encoded
  string instead — three bytes per four characters — passed an empty payload and let a corrupt one
  be stored and re-sent on every turn (`#381`).
- **The name is text with a shape** (`picture_name`): control characters to spaces, whitespace
  collapsed, capped at `MAX_NAME_CHARS`, `picture` when nothing is left. It is interpolated into the
  `--- attached picture: … ---` block and into `label()`, so a newline in it could forge a delimiter
  (`#380`), and an unnamed one used to fall back to the item's `value` — the whole data URL in the
  message text, the store, the preview and the naming call (`#379`).
- **`CHAT_BODY_LIMIT` is derived from the attachment rules** (`MAX_ATTACHMENTS × 4/3 ×
  MAX_PICTURE_BYTES + MAX_ATTACHED_CHARS`). At a flat 4 MiB it contradicted them: two honest 2 MB
  pictures are 5.6 MB of base64 and were refused with advice that does not apply to a picture
  (`#382`).
- **`RunOptions.images`** is how a surface hands a picture to a turn, so the web, the gateway, cron
  and the terminal all take the same path.
- **A picture counts against the budget** (`context::estimate_message_tokens`): a flat
  `PICTURE_TOKENS` per picture, plus its name and any stored description. Counting the data URL would
  overcharge by three orders of magnitude; counting nothing — which is what it did — let a native
  turn pass the window with no compaction planned, so the request was refused where a drop should
  have happened.
- **The request body has a second ceiling, and it is in bytes** (`#2530`). The token charge is right
  about the pixels and blind about the wire: a session measured here had 39 screenshots — 35 100
  estimated tokens, 3 % of a 1 M window — and 32 MiB of base64, and an endpoint with a body cap
  answered every turn, and every retry of it, with the same 413. `estimate_message_bytes` is the
  other axis, `REQUEST_BODY_BUDGET_BYTES` (24 000 000) is the rail it is measured against — on the
  assembled request, after the note, the hook's patch and the describe pass, in the turn loop — and
  `reencode_older_pictures` is the **first** thing it tries (`#2687`): the same `tool` pictures,
  smaller. Losing a picture's bytes is the most expensive thing this path can do — a model can
  re-read a file, but it cannot re-see a screenshot — so each older carrier is walked down a fixed
  table of edges (`REENCODE_EDGES`: 1536/1024/768 px, q80 for JPEG) with the body re-measured after
  every step, the newest `PICTURE_FLOOR` sheltered while that is enough to fit and reached only
  past every step on the older ones. A step that cannot shrink the picture is not a step; nothing
  gained leaves it whole for the eviction below; and a host whose helper probe finds no ImageMagick,
  Pillow or ffmpeg re-encodes nothing at all, which is exactly the behaviour before the issue.
  `ImagePart.mime` is re-read off the bytes the helper wrote, never copied from the input, because
  `Message::wire_content` builds the data URL's type from that field; and the result is cached by
  the picture's content fingerprint under `<state_dir>/reencoded`, because the send path rebuilds
  the request every turn and a picture re-encoded again on each would dissolve over a long session.
  Only then does `evict_older_pictures` retire older `tool` pictures until it fits by sending them as
  `Message::text_with_pictures`: `[name (mime)]` and the stored description, so the model still
  knows what the picture showed. Send-path only, the rule trimming already follows. A picture a
  person attached is counted and never rewritten; the newest `PICTURE_FLOOR` (3) are sheltered
  while that is enough to fit and never under hard byte pressure; retirement advances in whole
  `PICTURE_EVICTION_BATCH` (8) quanta so one more screenshot does not move the frontier by one and
  rewrite the cached prefix on every turn. A 413 costs **one** retry, and only when the pictures are
  the cause (`pictures_blamed_for_body`: `256 KB` or `15 %` of the body, or removing them fits a cap
  the answer declared — `declared_body_cap` parses the smaller size out of `"18.5 MB exceeds 10 MB"`,
  and the retry plans against 70 % of it; no cap declared gives the whole picture share up). The
  refusal itself is no longer the server's JSON alone: `OpenAiProvider::explain` names the size sent,
  the cap when one was stated, and what the send path does about it.
- **A second rail is the message count** (`#2688`). `context.max_messages` (0 = off, the shipped
  value) is a ceiling on `history.len()` — cheap, and independent of the `chars/4` estimate, which
  is what the token rail cannot say. `plan` reads it from a thread-local (`context::count_rail`,
  published at the plan site in `runtime.rs`) because the two public planners take no config and
  are called from thirty-odd sites in four crates; `plan_forced` sees it too, so a session cannot
  sit over the ceiling and out of reach of `/compress`. Over the ceiling the tail gives up whole
  units, oldest first, until `head_end + (len - tail_start) <= max_messages` — a cut on a unit
  boundary, so a tool call is never separated from its result, and the newest unit is never dropped
  at any setting. The early "nothing to drop" return comes **after** this pass, because a history
  the token arithmetic leaves whole is exactly the case the ceiling exists for. `Windows.rail`
  records which ceiling fired (`Rail::Tokens` / `Rail::Messages`), so `trim_note` and
  `compiled_tail` say the true one and the readout names it.
- **A picture's price is learned per `endpoint|model`** (`#2686`). `PICTURE_TOKENS` (900) is the
  cold start and stays exactly that when nothing has been learned: `estimate_message_tokens` charges
  `context::picture_tokens()` — a thread-local scoped by `PicturePriceGuard`, set at the plan site
  from the pin-or-learned map, so one lane's price cannot leak into the next agent on the same
  thread. `estimate_message_tokens_with(m, price)` is the estimator with the charge stated and
  `estimate_message_tokens_text_only` is that same function at `0`, which is how the anchor's text
  delta is measured without the pictures in it. The reading is already in hand:
  `PicturePrices::observe` takes the previous request's real `prompt_tokens` (the anchor, kept in
  `Agent::picture_anchor` and moved on every turn that reports one) and computes
  `(prompt_now - prompt_anchor - text_delta) / new_images`. A sample is accepted only when
  `new_images > 0`, the residual is positive — a negative one means a stale anchor, or a server
  counting something else, and a negative price is worse than no price — and the per-picture figure
  is inside `PICTURE_TOKENS_FLOOR`..`PICTURE_TOKENS_CEILING` (100..32 768); every refusal keeps the
  previous value. The value in force is the mean of the last `PICTURE_WINDOW` (4) samples, because
  one sample is noise. The map is keyed by the same `endpoint|model` string `Agent::window_key`
  builds — never by model name alone — and persisted at `<state>/picture-tokens.json`, the learned
  samples only and never a raw residual. `[context] picture_tokens` (0 = the learned one) pins it
  for a lane that lies; `eclipse context show` prints the number in force and where it came from.
- **A warm prefix cache defers a compaction** (`#2684`). A compaction rewrites the request's prefix,
  so a warm server KV cache is thrown away and the whole prefix re-paid. The reading was already
  recorded and consulted nowhere: `usage::Warmth { cached, prompt, age_ms }` is built at the plan
  site from the session's persisted `TurnCost` (`store.last_cost`), and `usage::verdict` answers
  `Cold` / `Warm { share }` / `Unknown` against `[context] cache_window_secs` (300, `0` = gate off,
  which answers `Unknown` whatever the reading says and so restores the pre-key behaviour exactly).
  `None` is `Unknown`, never `Cold`: a provider that reports no `cached_tokens` compacts on the rail
  alone, which is the mistake this rule exists to stop. A reading older than the lifetime is `Cold`,
  because the entry is gone. `context::defer_for_warmth` is the gate and it is deliberately not a
  veto: it defers only while the reclaimable middle is under `WARM_RECLAIM_DIVISOR` (4) of the
  request — a compaction that would free a quarter of it is worth the prefix — and only while the
  request is under `WARM_OVERRUN_DIVISOR` (5) of the rail past it, because past that the endpoint
  refuses and a warm cache is not worth a 400 (the same shape as `#2582`'s
  `OVERFLOW_MIN_SAVING_DIVISOR`). It runs only when the planner genuinely wants to drop something
  and only **after** the prune has had its turn: the prune rewrites no prefix, only the text of old
  results inside it, so a warm cache has no claim against it, and gating first would have stopped
  the prune from ever being asked. A deferral holds for the whole turn — `retrim_for_overflow` is
  skipped once one is taken, or the re-plan would undo it one line later; the safety net is the
  endpoint's own 400, which re-plans as a *forced* compaction. The forced path (`compact_forced` /
  `recovery.is_some()`) is not gated at all. The deferral is an `AgentEvent::Notice`, so the REPL,
  the TUI, the dashboard and Telegram all print it rather than a silent skip.
- **A deterministic prune stands between "it fits" and "compile the middle away"** (`#2683`). The
  `prune` module walks `&[Message]` in four passes, cheapest first: dedup byte-identical `tool`
  results (lossless, so no floor and no gate — the newest copy stays whole and the older becomes a
  back-reference naming its index); cut an oversized `tool_calls[].function.arguments`; stub an old
  tool result past `tool_result_floor_tokens` — to its **digest** when the call has one, and to its
  head and tail when it has none (`#3005`); retire older picture payloads
  keeping the newest `pictures_floor`. It is pure — the caller owns the spill — and returns a fresh
  `Vec<Message>` plus a `Pruned` count. Every stub carries `the spill file` **and** `row [#N]`,
  `Message::seq` being the row the store already gave it; a spill that fails leaves that message
  whole and the run does not fail. Protected is the newest `protect_last_n` turns when the history
  has more than one turn, and the newest **step** (the last assistant message and the results
  answering it) in a one-turn marathon — the same units `plan_windows` cuts at, so the planner and
  the prune cannot disagree. Two floors gate the commit: `pass_floor_tokens` per pass, and
  `min_reclaim_tokens` for the lossy passes together, so a prune that reclaims less than it changes
  the request — and therefore any warm server prefix cache — for noise; the lossless dedup pass
  stands unconditionally. Wired at the `plan_windows` / `plan_forced` branch in `runtime.rs`, where
  the plan is computed: when the rail is crossed (or a compaction forced) the pruned history is
  planned again and every downstream reader — `compiled_note`, `assemble`, the overflow retrim —
  reads that one, so the request and its `Windows` indices cannot drift.
- **A shortened result is replaced by its digest, not by a cut of its text** (`#3005`). Eclipse
  builds its own result strings, so the digest is written where the result is produced — beside
  `tool_outcomes` and `tool_changes`, as a `tool_digests` row keyed by the same call id — and not
  by a regex over the text afterwards. `present::digest` is the one producer: the phrase
  `present::call` already draws (past tense, since the call has finished) plus the `present::verdict`
  line, bounded at `DIGEST_CHARS`. So a stub says `Ran \`cargo test\` — exit 0 · 14 lines` instead
  of quoting the first and last of a result nobody can read any more, and the spill file and the
  `[#N]` row are still named beside it. A session recorded before this build has no `tool_digests`
  row, and its results are stubbed to head and tail exactly as they were: a digest is what makes a
  stub lossless, not what makes it possible. The prune stays pure — the digest map is a parameter, so
  the plan site reads it in one query (`SessionStore::tool_digests`) the way it already owns the
  spill.
- **`set_image_seen` is one transaction and answers whether it wrote.** The body and the
  `messages_fts` row are one decision (a crash between them left a hit whose content no longer
  matched the message it names), the FTS write sits behind `db.fts` like every other one in this
  file, and a missing message or picture returns `false` instead of a `()` no caller could tell
  from a write.
- **An empty preview is no preview.** `append_seq` stores a user message's first words as `preview`
  and the listing fills it with `COALESCE(preview, ?3)`, which fills a NULL and nothing else. A row
  whose content was `Some("")` — a picture and no text — wrote `""` and left the session with an
  empty title for the rest of its life.

## Session lock sweep and maintenance back lines

`#2408`: `SessionLock` unlinks its `<id>.lock` on a clean drop while still holding the `flock` and only when the path still names the locked inode, so a finished run leaves no file. `session::sweep_stale_locks(dir)` runs at a front's start (CLI `run`/`repl`/TUI entry, and the gateway's `startup::prepare` before the maintenance announcement), removing leftovers a crash or restart left without touching a live lock. The gateway records the count in `<state>/maintenance.sweep` and consumes it on the way up.

`#2409`: the maintenance marker carries `from`, `from_shape`, `to_shape`, `turns` and `started`, and the gateway announces a back line naming version change, duration, turns affected, sessions intact, config shape, stale locks cleared and the gateway pid (`telegram::back_line`). `eclipse upgrade` runs `config migrate` before restarting the gateway and prints the same facts on stdout; `eclipse gateway restart` prints them too.
