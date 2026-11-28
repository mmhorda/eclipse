# rust-agent

A self-hosted, sovereign personal AI assistant, written in Rust. It talks to **any
OpenAI-compatible chat-completions endpoint you configure** (a local server or a hosted
one), keeps your conversations as plain JSONL files on your machine, and gates every
dangerous tool behind an explicit policy. Inspired by multi-channel assistants such as
Hermes, but with no proprietary SaaS runtime, no telemetry, and no baked-in endpoints
or keys.

> **Status: early / alpha.** The core loop, CLI and local web dashboard work end to
> end. Many planned features (see [TODO](#todo)) do not exist yet.

## Vision

- **Sovereign:** you choose the model endpoint; state lives under XDG directories you own.
- **Safe by default:** file reads are confined to a workspace; writes, shell and network
  fetches require approval (or are denied where there is no way to ask).
- **Small and auditable:** a handful of crates, few dependencies, no external binaries,
  no JS build step.

## Architecture

```
            ┌────────────┐   ┌─────────────────┐
            │ agent-cli  │   │    agent-web    │
            │ REPL / run │   │ axum, 127.0.0.1 │
            └─────┬──────┘   └────────┬────────┘
                  └────────┬──────────┘
                     ┌─────▼──────┐
                     │ agent-core │
                     └─────┬──────┘
   config ─ session store ─┼─ provider (OpenAI-compatible) ─ tool registry
                           └─ runtime: model ⇄ tool-calling loop
```

### Crates

| Crate | Kind | Purpose |
|-------|------|---------|
| `agent-core` | library | Config loader, JSONL session store, OpenAI-compatible provider (`reqwest` + `serde`), tool registry with policy gating and built-in tools, agent runtime. |
| `agent-cli` | binary `rust-agent` | `clap` CLI: REPL, single-shot `run`, `config init/show/path`, `sessions list/show`. Plain ANSI colors, no TUI framework. |
| `agent-web` | binary `rust-agent-web` | `axum` dashboard bound to loopback: server-rendered single page, vanilla JS, `/healthz`, session API, SSE chat API. |

### Tools and gating

Built-in tools: `read_file`, `write_file`, `shell`, `fetch`. Each has a policy in
`[tools]`: `deny` (not advertised, never runs), `ask` (runs only if the front-end
approver says yes) or `allow`. Defaults: `read_file = allow`, everything else `ask`.

- File tools are confined to `tools.workspace_root` (default: current directory);
  `..` and symlink escapes (including dangling symlinks) are rejected. `read_file`
  reads regular files only and at most `max_output_bytes`.
- `shell` runs with a timeout in the workspace and captures at most `max_output_bytes`
  per stream; set `shell_allowlist` to restrict it to named programs executed directly
  (no shell syntax). Without an allowlist it is **not** confined to the workspace
  beyond its working directory.
- `fetch` allows only `http(s)`, caps the body size and does **not** follow redirects
  (the `Location` is reported, so the model must ask again for the new URL).
- Tool output is truncated before it goes back to the model.
- Runs on the same session are serialised within one process (not across the CLI and
  dashboard at once), and tool calls left unanswered by an
  interrupted run are closed with an "interrupted" result when the session resumes.
- The CLI asks on the terminal (`-y/--yes` auto-approves); control characters in
  model/tool text are escaped before display. The web dashboard has no
  approval UI yet, so `ask` tools are **declined** there.

### Storage

- Config: `$XDG_CONFIG_HOME/rust-agent/config.toml` (default `~/.config/rust-agent/`),
  or `--config` / `RUST_AGENT_CONFIG`.
- Sessions: `$XDG_STATE_HOME/rust-agent/sessions/<id>.jsonl` (default
  `~/.local/state/rust-agent/sessions`), one `{ts, message}` record per line, files `0600`.

## Build and run

Requires stable Rust. Nothing else (TLS is `rustls`, no system libraries).

```sh
cargo build --release
cargo test --workspace

# 1. write a starter config, then edit provider.base_url and provider.model
./target/release/rust-agent config init

# or configure purely through the environment
export RUST_AGENT_BASE_URL=http://localhost:11434/v1   # any OpenAI-compatible server
export RUST_AGENT_MODEL=your-model
export RUST_AGENT_API_KEY=...                          # optional for local servers

# 2. use it
./target/release/rust-agent                      # interactive REPL (/help, /new, /id, /exit)
./target/release/rust-agent run "summarise README.md"
echo "explain this" | ./target/release/rust-agent run -
./target/release/rust-agent sessions list
./target/release/rust-agent sessions show <id>
./target/release/rust-agent run -s <id> "follow-up question"

# 3. local dashboard (http://127.0.0.1:8787)
./target/release/rust-agent-web [--port 8787]
```

Environment overrides: `RUST_AGENT_BASE_URL`, `RUST_AGENT_MODEL`, `RUST_AGENT_API_KEY`
(or name another variable with `provider.api_key_env`), `RUST_AGENT_CONFIG`. The config
has **no default endpoint or key**; without `base_url` and `model` the CLI exits with an
explanatory error and the dashboard starts with chat disabled.

### Web API

| Endpoint | Description |
|----------|-------------|
| `GET /` | Chat UI (server-rendered session list) |
| `GET /healthz` | `{"status":"ok","version":…,"configured":bool}` |
| `GET /api/sessions`, `GET /api/sessions/:id` | List / read sessions |
| `POST /api/chat` `{message, session_id?}` | Server-sent events: `session`, `tool_call`, `tool_result`, `message` or `error`, `done` |

The dashboard refuses to bind to non-loopback addresses, rejects requests whose `Host`
is not loopback or whose `Origin` is not its own origin (DNS-rebinding / cross-site
protection), sends a restrictive CSP and related headers, and allows at most 4 agent
runs at once (HTTP 429 beyond that). There is **no authentication**; do not expose it
through a proxy.

## Testing

`cargo test --workspace` covers config loading and overrides, the session store, tool
dispatch/policy/confinement, the provider (against a local mock HTTP server), the
runtime loop (scripted provider), CLI binaries and the web routes. CI
(`.github/workflows/ci.yml`) runs `fmt`, `clippy -D warnings` and tests.

## TODO

Honest list of what is **not** implemented:

- [ ] Token-level streaming from the provider (web "streaming" currently emits one
      event per tool call / final message).
- [ ] Interactive approval for `ask` tools in the web dashboard.
- [ ] Dashboard authentication, so it could safely bind beyond loopback.
- [ ] Multi-channel gateways (chat bots, email, messaging apps) — currently only CLI and web.
- [ ] Long-term memory, context-window management / summarisation of long sessions.
- [ ] SSRF protection for `fetch` (private/loopback address blocking; with `fetch = "allow"`
      the model can reach local services), HTML-to-text.
- [ ] Real sandboxing for `shell` (currently timeout + output cap + optional allowlist
      only; on timeout only the direct child is killed, not background grandchildren).
- [ ] Tolerate a truncated trailing line in a session file (currently the session fails to load).
- [ ] Line editing / history in the REPL; markdown rendering.
- [ ] Session deletion/rename/export; retention policy.
- [ ] Native (non-OpenAI-compatible) provider APIs; retries and rate-limit backoff.
- [ ] Plugin/tool extension mechanism beyond the Rust `Tool` trait; MCP support.
- [ ] Release packaging and published crates.

## License

Dual-licensed under either [Apache-2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
