---
name: eclipse-operations
description: "Use when this install's runtime behaviour surprises you: what a command does to state, which setting wins, what survives a restart, why state changed"
version: 1.0.0
license: MIT
requires: [shell, read_file]
metadata:
  hermes:
    tags: [commands, state, precedence, persistence, diagnostics]
---

`eclipse-orientation` says where things live. This says how the running system behaves: what a
command changes, which setting wins, what survives a restart, and where state actually sits.
Read it before answering "why did my model change?" — the answer is usually one of the four
sections below, not a guess worth writing into MEMORY.md.

## Which setting wins

One rule, resolved at turn time, highest first:

1. **the session pin** — a row in `state/sessions/sessions.db` (`session_pins`), written by
   `/model` and `/route` in a conversation that has an id
2. **the lane default** — the process's own in-memory pick, what a session with no pin answers on
3. **the config file** — `[provider] model`, the `[[provider.route]]` chain, `config.toml`

A pin names a *route* and a *model*, never a credential, and a session that pinned anything answers
from its own pin alone: a pin with a route and no model means "that route's configured model",
never the lane's pick. The pin is read once per run and scoped to that run, so two conversations
on one bot cannot move each other.

A pin whose route is no longer configured does **not** fail the turn: the run falls back to the
configured default, says so in the reply once, drops the stale route from the row, and logs it.

## Command semantics

The single registry is `commands::COMMANDS` (`crates/eclipse-core/src/commands.rs`) — 29 commands,
and each one lists the fronts that have it. `/help` and completion walk that table, so the table is
the authority on what exists and where. State-bearing ones:

| Command | Fronts | What it does to state |
|---|---|---|
| `/model [name]` | TUI, web, telegram | Writes the **session pin** (session store) for the conversation in hand; with no session yet, the in-memory **lane default**. Never touches `config.toml`. No argument: a read-out that says "this session — pinned" versus "lane default — no pin on this session". |
| `/route [name]` | TUI | Pins the **session's route**; clears the model pick that belonged to the old endpoint. No argument: a read-out. |
| `/new` | TUI, repl, web, telegram | Opens a fresh session and **starts unpinned** → the configured default. The previous conversation's pick is not inherited (its pin stays with that session). |
| `/resume [n\|id]` | TUI, telegram | Opens a stored session; its **pin comes back with it**, because the pin lives in the store, not in memory. |
| `/set <key> <value>` | TUI, repl, web, telegram | Writes `config.toml` (a key set to null is commented out). Applies to the **next run**; some keys reload the live runtime, the refusal keeps the previous runtime and says so. |
| `/reasoning [level]` | TUI, repl, web, telegram | Overrides the effort **in this process, on every route**. `--global <level>` writes `provider.reasoning_effort` instead and persists. `default` drops the override. |
| `/yolo [on\|off]` | TUI, repl, web, telegram | Toggles approval bypass **in memory only** — dies with the process. |
| `/compress` | TUI, repl, web, telegram | Compacts: older turns are replaced by a stored handoff on the next request. The handoff is a row in the session store. |
| `/goal <text>` | TUI, repl, web, telegram | A standing goal as a row the runtime judges at the end of every turn (gateway can carry it with the tab closed). |
| `/restart` | TUI, repl, web, telegram | Replaces the gateway process; **asks first** (a card in web/telegram) and names what it drops — live turns end with it. Queued after the answer is on screen. |
| `/upgrade [check]` | TUI, repl, web, telegram | `check` is a read and takes no card. The apply half asks on a card, and swaps the binary outside the gateway's cgroup. |
| `/id`, `/status`, `/settings`, `/profile`, `/gateway`, `/tasks`, `/activity` | as the table says | Read-outs. |

What a command does **not** do: none of `/model`, `/route`, `/new`, `/reasoning` (without
`--global`), `/yolo` writes `config.toml`. If a person thinks a pick was saved to the config, the
sentence that came back says "config.toml is not touched" — quote it.

## Persistence map — what survives what

| State | Lives in | Gateway restart | `/new` |
|---|---|---|---|
| session pin (route + model) | `state/sessions/sessions.db`, table `session_pins` | **survives** | not inherited; the new session starts on the config default |
| lane default pick | agent memory (`model_override` / `route_override`) | **lost** | inherited while the process lives |
| reasoning override | agent memory (`reasoning::Session`) | **lost** unless `--global` wrote the file | same |
| `/yolo` | agent memory | **lost** | same |
| config keys | `config.toml` (+ profile overlay) | survives | survives |
| a config write | the file, plus `<config>.toml.bak-config-write` kept on the **first** write that changes anything | — | — |
| per-turn route record | `sessions.db`, table `turn_routes` | survives | n/a |
| conversation, title, handoff, goal, plan | `sessions.db` | survives | new row |
| background tasks, flare runs | the Eclipse process's job list | **lost** | n/a |

So: a pick vanished on restart → it was the **lane default**, and there was no pin (no session id
yet, or the pin was cleared). A pick survived a restart → it was a **session pin**. The `turn_routes`
table answers "which model served session X turn N": route in force, model, `served_by` (`primary`
when that route answered, else the name of the fallback route a hop landed on), and the turn's
token counts.

## Where the record is written

`eclipse-gateway` and `eclipse-web` install a tracing subscriber at startup
(`eclipse_web::logging::install`): default filter `info`, written to stderr — which is what
systemd's journal reads. `RUST_LOG` wins when set (`RUST_LOG=eclipse_core=debug`).

The `info` lines worth knowing, in the order a turn emits them:

- `route pick: <front> <from-route>/<from-model> -> <to-route>/<to-model>` — one per `/model` pick
- `session pin: … a /model pick now belongs to this session` — the row was written
- `route hop: this turn was served by a fallback route` — once per hop this turn made
- `compaction: a handoff for the dropped turns` / `a stored handoff covers this drop` — with
  `rail`, which names the budget that fired
- `config write: <key>: <old> -> <new>` — one line per changed key, old → new; a secret key's
  value is never printed (`[changed]`)

## Diagnostics ladder

Ask in this order; each step either answers or rules itself out:

1. `eclipse doctor` — the install's own probes, and which config path is really in use.
2. `eclipse config explain <key>` — what the key does, its default, its value **now**, when it
   applies. `eclipse config keys` is the authority on what exists; `config show` redacts secrets.
3. the session store — `eclipse sessions list`, `eclipse sessions show <id>`, or read the SQLite
   file at `state/sessions/sessions.db` (`session_pins`, `turn_routes`). This is where a pin is
   proved or disproved; the lane default is in no file at all.
4. the gateway log — `journalctl --user -u eclipse-gateway.service --no-pager -n 100`, filtered by
   the lines above. No line at all usually means the process predates the subscriber or
   `RUST_LOG` turned `info` off.

Never answer "that setting does not exist" from memory: `eclipse config keys` lists what this build
reads. Never answer "the pick was saved" without naming where: the session store, not the config.
