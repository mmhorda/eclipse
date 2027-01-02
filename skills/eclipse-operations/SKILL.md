---
name: eclipse-operations
description: "Use when this install's runtime behaviour surprises you: what a command does to state, which setting wins, what survives a restart, why state changed"
version: 1.1.0
license: MIT
requires: [shell, read_file]
tags: [commands, state, precedence, persistence, diagnostics]
---

`eclipse-orientation` says where things live. This says how the running system behaves: what a
command changes, which setting wins, what survives a restart, and where state actually sits.
Read it before answering "why did my model change?" — the answer is usually one of the five
sections below, not a guess worth writing into MEMORY.md.

## Which setting wins

One rule, resolved at turn time, highest first:

1. **the session pin** — a row in `state/sessions/sessions.db` (`session_pins`), written by
   `/model` and `/route`; a pick in a conversation with no session yet mints the row it will use,
   so it is still that conversation's pin rather than a lane-wide slot
2. **the last recorded turn** — the newest `turn_routes` row, unless a model pick cleared it
   (`session_effort.model_cleared_at_ms`), so a resumed session answers on the route that answered
   it last rather than falling back the moment the gateway restarts
3. **the lane default** — the process's own in-memory pick, what a session with no pin answers on
4. **the config file** — `[provider] model`, the `[[provider.route]]` chain, `config.toml`

A pin names a *route* and a *model*, never a credential, and a session that pinned anything answers
from its own pin alone: a pin with a route and no model means "that route's configured model",
never the lane's pick. The pin is read once per run and scoped to that run, so two conversations
on one bot cannot move each other. A child agent run (`delegate`, a flare) does not inherit the
parent's pin.

A pin whose route is no longer configured does **not** fail the turn: the run falls back to the
configured default — with the pin's *model* dropped too, because a model name proven against one
endpoint is a 404 on another — says so in the reply once, deletes the row, and logs
`session pin no longer resolves; falling back to the configured default` at `info`. A store that
cannot be read is a `warn` and a notice in the reply, not a silent drop to the default.

## Command semantics

The single registry is `commands::COMMANDS` (`crates/eclipse-core/src/commands.rs`) — 30 commands,
and each one lists the fronts that have it. `/help` and completion walk that table, so the table is
the authority on what exists and where. State-bearing ones:

| Command | Fronts | What it does to state |
|---|---|---|
| `/model [name]` | TUI, web, telegram | Writes the **session pin** (session store) for the conversation in hand; a conversation with no row yet gets one minted at that moment, so there is no lane-wide fallback. Never touches `config.toml`. No argument: a read-out that says "this session — pinned" versus "lane default — no pin on this session". |
| `/route [name]` | TUI | Pins the **session's route**; clears the model pick that belonged to the old endpoint. No argument: a read-out. |
| `/new` | TUI, repl, web, telegram | Opens a fresh session and **starts unpinned** → the configured default. The previous conversation's pick is not inherited (its pin stays with that session). |
| `/resume [n\|id]` | TUI, telegram | Opens a stored session; its **pin comes back with it**, because the pin lives in the store, not in memory. |
| `/set <key> <value>` | TUI, repl, web, telegram | Writes `config.toml` (a key set to null is commented out), keeping a stamped backup and logging one line per changed key. Applies to the **next run**; some keys reload the live runtime, the refusal keeps the previous runtime and says so. |
| `/reasoning [level]` | TUI, repl, web, telegram | Overrides the effort **in this process, on every route**. `--global <level>` writes `provider.reasoning_effort` instead and persists. `default` drops the override. Where a surface has a session to attach it to, the level is also kept per session in `sessions.db` (`session_effort`) — the dashboard writes that row, and `session_effort_scope` reads it back after a restart. |
| `/yolo [on\|off]` | TUI, repl, web, telegram | Toggles approval bypass **in memory only** — dies with the process. |
| `/compress` | TUI, repl, web, telegram | Arms a compaction for **this session** (`Forced::Armed`): the next request runs `plan_forced` once (`rail=forced`) and pins the resulting frontier (`head_end..=covered_to`), keeping later turns on that stable frontier rather than re-compacting every turn or affecting other sessions. The handoff is a row in the session store. |
| `/goal <text>` | TUI, repl, web, telegram | A standing goal as a row the runtime judges at the end of every turn (gateway can carry it with the tab closed). |
| `/restart` | TUI, repl, web, telegram | Replaces the gateway process; **asks first** (a card in web/telegram) and names what it drops — live turns end with it. Queued after the answer is on screen. |
| `/upgrade [check]` | TUI, repl, web, telegram | `check` is a read and takes no card. The apply half asks on a card, and swaps the binary outside the gateway's cgroup. |
| `/bg <prompt>` | TUI, repl | Starts a **detached** run as a task: its own session id, its entry under `state/tasks/<id>.json`, its log beside it. It outlives the interface that started it. |
| `/id`, `/status`, `/settings`, `/profile`, `/gateway`, `/tasks`, `/activity` | as the table says | Read-outs. |

What a command does **not** do: none of `/model`, `/route`, `/new`, `/reasoning` (without
`--global`), `/yolo` writes `config.toml`. If a person thinks a pick was saved to the config, the
sentence that came back says the configuration file is unchanged — quote it.

## Persistence map — what survives what

| State | Lives in | Gateway restart | `/new` |
|---|---|---|---|
| session pin (route + model) | `state/sessions/sessions.db`, table `session_pins` | **survives** | not inherited; the new session starts on the config default |
| lane default pick | agent memory (`model_override` / `route_override`) | **lost** | inherited while the process lives |
| reasoning override | the in-process dial (`reasoning::Session`) — **and**, per session, `sessions.db`, table `session_effort` (the dashboard writes it) | **survives** where `session_effort` holds the row; the dial alone is lost unless `--global` wrote the file | the new session starts with no row of its own |
| `/yolo` | agent memory | **lost** | same |
| config keys | `config.toml` (+ profile overlay) | survives | survives |
| a config write | the file, plus `<config>.toml.bak-config-write.<ms>` per changing write | — | — |
| per-turn route record | `sessions.db`, table `turn_routes` | survives | n/a |
| conversation, title, handoff, goal, plan | `sessions.db` | survives | new row |
| flare runs and their jobs | `sessions.db`, tables `flare_runs` / `flare_jobs` | **survive** — listable and cancellable after a restart | n/a |
| delegated children | `sessions.db`, table `child_runs` | **survive** | n/a |
| `/bg` tasks | `state/tasks/<id>.json` + the process's pid | **survives** as a row; a task whose pid is gone reads `died` | n/a |

So: a pick vanished on restart → it was the **lane default**, and there was no pin (no session id
yet). A pick survived a restart → it was a **session pin**. A pin can be cleared two ways: the
dashboard header's *back to the configured model* row (`POST /api/model` with `{"model": null}` and
the session) and `session.rs`'s `clear_session_pin` (which `Agent::unpin_session` wraps). The
`turn_routes` table answers "which model served session X turn N": route in force, model,
`served_by` (`primary` when that route answered, else the name of the fallback route a hop landed
on), and the turn's token counts.

## Where the record is written

`eclipse-gateway` and `eclipse-web` install a tracing subscriber at startup
(`eclipse_web::logging::install`): default filter `info`, written to stderr — which is what
systemd's journal reads. Plain `eclipse` has its own subscriber whose default is `warn` except
`eclipse_core::config` and `eclipse_core::runtime`, so a config write or a pick still prints.
`RUST_LOG` wins when set. Careful with a target-only filter: `RUST_LOG=eclipse_core=debug` puts
every other target at `ERROR`, so you lose the `eclipse_web` lines too — write
`RUST_LOG=info,eclipse_core=debug` instead.

The `info` lines worth knowing, in the order a turn emits them:

- `route pick: <front> <from-route>/<from-model> -> <to-route>/<to-model> (session <id>)` — one per
  pick, from the one `pin_session_from` every front shares; "from" is the session's previous pin
- `session pin no longer resolves; falling back to the configured default` — a pinned route that
  config no longer has
- `route hop: this turn was served by a fallback route` — once per hop this turn made
- `compaction: wrote a handoff for the dropped turns` — with `rail`, which names the budget that
  fired, and `generated_at_ms`; `compaction: a stored handoff covers this drop` is the reuse path
  and is `debug` so a long session does not repeat it on every request
- `config write: <key>: <old> -> <new>` — one line per changed key, old → new; a secret key's value
  is `[changed]`, a URL goes through `redact_url`, and a table/array value is `[changed]` too

## Diagnostics ladder

Ask in this order; each step either answers or rules itself out:

1. `eclipse doctor` — the install's own probes, and which config path is really in use.
2. `eclipse config explain <key>` — what the key does, its default, its value **now**, when it
   applies. `eclipse config keys` is the authority on what exists; `config show` redacts secrets.
3. the session store. `eclipse sessions list` shows no pin, and `sessions show <id>` prints the
   transcript only — so a pin is proved with `sqlite3`:

   ```sh
   sqlite3 ~/.eclipse/state/sessions/sessions.db \
     "SELECT session_id, route, model, at_ms FROM session_pins;"
   sqlite3 ~/.eclipse/state/sessions/sessions.db \
     "SELECT turn, at_ms, route, model, served_by, prompt_tokens FROM turn_routes
       WHERE session_id = '<id>' ORDER BY turn;"
   ```

   The dashboard's `/api/sessions` is the same read-out without the file: each row carries `pin`
   (route + model) or `null`, which is how a session pin is told from the lane default.
4. the gateway log — `journalctl --user -u eclipse-gateway.service --no-pager -n 100`, filtered by
   the lines above. No line at all usually means the process predates the subscriber or
   `RUST_LOG` turned `info` off.

Never answer "that setting does not exist" from memory: `eclipse config keys` lists what this build
reads. Never answer "the pick was saved" without naming where: the session store, not the config.
