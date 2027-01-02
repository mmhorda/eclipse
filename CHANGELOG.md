# Changelog

All notable changes to Eclipse. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses semantic
versioning once it reaches 1.0; before that, minor versions may break things.

## [0.42.15] — 2027-01-02

Two core token-efficiency and fan-out reliability enhancements (`#3253`, `#3240`), and no config key moved. No shape step happens here; the config shape does not move, and this release ships **42**.

### Active-window `skill_view` deduplication and spill on truncation (`#3253`)

- `SkillViewTool::call_scoped` now deduplicates identical `(name, path)` skill and linked-file loads already visible verbatim in the active request window, returning a short back-reference naming `message #<seq>` without re-injecting up to 32 KiB or busting the KV prefix cache.
- Editing a skill on disk or compacting/pruning the earlier load out of the active request window automatically invalidates the entry and reloads the full body.
- Oversized `skill_view` outputs now spill their full rendered text via `Spill` (`state/tool-output/<session>/<fingerprint>.txt`) and name the spill path for `read_file` while staying inside `max_output_bytes` and preserving the `Linked files` section.

### Verifiable `flares` and `delegate` write fan-out (`#3240`)

- `delegate` and `flares` jobs now accept optional workspace-confined, byte-capped `files` (`path` or `path:start-end`) preloaded into the child's initial prompt so write children can patch on turn 1 without spending turns on cold discovery.
- `RunWrites` tracks both distinct files written and total edit count; `delegate` footers and `flares` report lines now state exact ledger-backed counts (`0 edits` vs `N edits in M file(s)`) instead of relying on child prose.
- Write-capable capped children approaching their iteration limit with `0` edits receive a concise ephemeral tail budget nudge without mutating the system prompt, and `write: true` flares default to a 10-turn floor (bounded by `total_iterations`).
- `write: true` flares now wire worktree-scoped LSP write hooks onto `write_file`/`patch` and include worktree-scoped `diagnostics` in `WRITE_TOOLS` (respecting lead `diagnostics`/`shell` deny/disable while keeping `shell`, `execute_code`, `script`, MCP, plugins, and durable tools excluded).

## [0.42.14] — 2027-01-02

The full audit-0.42.9 sweep plus two live web-dashboard fixes — **90** issues closed across seven merged PRs (`#3260`–`#3266`), covering `eclipse-core`, `eclipse-gateway`, `eclipse-web`, `eclipse-cli`, documentation, skills, and test guards. No config key moved; no shape step happens here; the config shape does not move, and this release ships **42**.

### Docs, skills, hooks, and test guards (`#3213`, `#3217`, `#3218`, `#3219`, `#3220`, `#3221`, `#3229`, `#3230`, `#3231`, `#3232`, `#3233`, `#3234`, `#3235`, `#3236`)

Merged in `#3260`: aligned `docs/TECHNICAL.md`, `docs/USER.md`, `docs/TODO.md`, and bundled skills (`eclipse-operations`, `code-review`) with current tree facts (`CONFIG_VERSION`, `LoopHook`, `AlwaysAllows`, provider profiles, and gateway limits); wired `docs_claims` to reject malformed shape claims and enforce `TODO.md` retrospective coverage; fixed `hooks::run_shell` child reaping, `loops` tests, and `lsp_client` / `native_terminal` / `cli` test guards.

### Core tools, HTTP safety, cancellation, atomic writes, and allowlists (`#3124`, `#3127`, `#3128`, `#3129`, `#3130`, `#3131`, `#3132`, `#3133`, `#3143`, `#3144`, `#3146`)

Merged in `#3261`: hardened `tools_script`, `tools_exec`, `tools_cron`, `tools_docs`, `tools_memory`, `tools_browser`, `http`, `cancel`, `atomic`, and `tools_allowlist` — tightening argument/path validation, SSRF/redirect and URL redaction checks, atomic write cleanup, cancel flag propagation, and shell allowlist matching.

### Core judge, route health, provider, session, compaction, changes, doctor, and verify (`#3147`, `#3148`, `#3149`, `#3150`, `#3154`, `#3155`, `#3156`, `#3157`, `#3158`, `#3196`, `#3198`)

Merged in `#3262`: repaired route health tracking and failover, provider header/error redaction, session SQLite query and migration invariants, compaction verification, change diff tracking, `doctor` diagnostics, and `verify` process-group cleanup.

### Core plugins, OAuth, LSP, audio, markdown, cron, notices, steer, and worktree (`#3159`, `#3160`, `#3161`, `#3164`, `#3165`, `#3199`, `#3200`, `#3201`, `#3203`, `#3205`, `#3209`, `#3210`, `#3211`, `#3212`, `#3214`, `#3215`)

Merged in `#3263`: validated plugin index origins and `[[channel]]` names/policies, enforced OAuth `state` on refused callbacks, included channels in `declares_only_profiles`, deduplicated `lsp` `shutdown_all` clients and empty extensions, tightened WAV PCM byte ceilings and `ftyp` media sniffing, eliminated quadratic cloning in `md::table_row`, validated `cron::replace_job` and scrubbed `Monitor::Script` environments, normalized/validated `Notice` titles and workspace-relative `Link::Path`, persisted queued steers across restarts/defers in `Steer`, and guarded `worktree` branch deletion on failed `worktree add`.

### Gateway API streaming and Telegram adapter (`#3166`, `#3167`, `#3168`, `#3169`, `#3170`, `#3171`, `#3178`, `#3179`, `#3180`)

Merged in `#3264`: hardened `/v1/chat/completions` streaming cancellation, error/usage accounting, and shutdown handling, and fixed Telegram approval/continue card token lifecycles, Markdown escaping, verdict classification, and reply routing.

### Web server routes and dashboard UI (`#3111`, `#3112`, `#3172`, `#3173`, `#3174`, `#3175`, `#3176`, `#3177`, `#3222`, `#3223`, `#3224`, `#3225`, `#3226`, `#3227`, `#3228`)

Merged in `#3265`: pinned transcript scroll on steer send and avoided duplicate echoed steer bubbles on settle (`#3111`, `#3112`), tightened web auth/SSE/route bounds and error handling (`#3172`–`#3177`), and repaired dashboard DOM, modal, tool card, and keyboard state defects (`#3222`–`#3228`).

### CLI, setup, upgrade, cron, status, and TUI (`#3181`, `#3182`, `#3183`, `#3184`, `#3185`, `#3186`, `#3187`, `#3188`, `#3189`, `#3190`, `#3191`, `#3192`, `#3193`, `#3194`)

Merged in `#3266`: hoisted SIGTERM registration before spawning the interrupt watcher, persisted `AlwaysAllows::record` to `[tools] always_allow` across all CLI/REPL/TUI entrypoints, routed `upgrade` helper invocations through `Runner::run_within` with null stdin, rolled back `.env` and config files on failed `setup`, surfaced `aux` spend and stripped URL userinfo in `status`, redacted `base_url` in `provider_report`, enforced non-Unix timeouts in `scripts_cli`, preserved cron tick loops on `replace_job` errors, flushed the TUI tool log writer via an RAII drop guard, logged `CANCELLED` call states, guarded closed question channels, and capped tool log fields with overflow warnings.

## [0.42.13] — 2027-01-01

A seven-issue token-efficiency and output-handling release (`#3251`, `#3252`, `#3254`, `#3255`, `#3256`, `#3257`, `#3204`, merged in `#3258`), and no config key moved. No shape step happens here; the config shape does not move, and this release ships **42**.

### Complete shell spill files, head+tail truncation, and terminal sanitization (`#3257`, `#3251`)

- Foreground `shell` calls now capture up to `MAX_CAPTURE_BYTES` (2 MiB per stream) rather than dropping the pipe at `tools.max_output_bytes`, eliminating premature `SIGPIPE` (`exit code: 141`) exits and ensuring spill files under `state/tool-output/` hold the full captured output.
- `shell` and `process` outputs strip ANSI escape sequences and collapse carriage-return (`\r`) progress-bar redraws before entering context.
- `truncate_spilling` now retains both the head (30%) and tail (70%) around the spill notice so trailing errors and summaries survive truncation.

### Incremental background `process` polling without `SIGPIPE` (`#3255`)

`ProcessTable` continuously drains background stdout/stderr into a rolling tail buffer (avoiding `SIGPIPE` and frozen 32 KiB prefixes) and tracks per-job read cursors so repeated `process status` / `wait` polls emit only new output since the previous read — or a compact one-line `no new output` status when idle.

### Token-bounded context pruning and image-token gating (`#3254`, `#3204`)

- `prune::protected_from` now honours `[context] protect_last_tokens` (wired via `Agent::tail_budget()`), allowing multi-turn sessions with `<= protect_last_n` turns and marathon tool turns to prune older steps while always keeping the live step verbatim.
- Pass 3 (`stub_results`) now gates on `estimate_text_tokens(&text)` rather than `estimate_message_tokens` (which counted image tokens), leaving short-text image results for Pass 4 (`retire_pictures`).

### Cleaner `fetch` HTML extraction and `script` schema discovery (`#3256`, `#3252`)

- `html::to_text` skips `<nav>`, `<footer>`, and `<aside>` boilerplate by default (with an automatic fallback for pages whose main content lives inside landmarks).
- `tools_script::collect_names` skips `__pycache__`, `node_modules`, `venv`, `target`, `dist`, `build`, and bytecode/backup artifacts (`*.pyc`, `*.pyo`, etc.), and prefers executable scripts in the `script` tool schema description.

## [0.42.12] — 2027-01-01

Atomic multi-hunk editing in `patch` (`#3242`), and no config key moved. No shape step happens here; the config shape does not move, and this release ships **42**.

### Atomic multi-hunk edits in `patch` (`#3242`)

`patch` (`crates/eclipse-core/src/tools_patch.rs`) now accepts an optional
`edits: [{old_string, new_string, replace_all?}, ...]` array alongside the existing single-hunk
`old_string`/`new_string` shape (mutually exclusive, capped at 64 entries). Every edit is matched
and validated against the pre-edit file before a single byte is written: missing, ambiguous,
overlapping, or `MAX_BYTES`-exceeding batches fail cleanly naming the 1-based edit index and leave
the file on disk untouched. Non-overlapping spans are sorted, spliced in a single cursor pass,
written once through `replace_file`, formatted once (`format = "auto"`), and synced once to LSP,
with cumulative line deltas reflected in multi-hunk diff headers and `present::call` reporting
the edit count (`Editing <path>, N edits`).

## [0.42.11] — 2027-01-01

An audit sweep, a cache repair, and no config key moved. Three merged batches close **29** audit findings — nine in the runtime's turn loop (`#3114`, `#3115`, `#3116`, `#3117`, `#3118`, `#3119`, `#3120`, `#3121`, `#3122`), ten across flares, redaction, the channel contract and delivery (`#3134`, `#3135`, `#3136`, `#3151`, `#3152`, `#3153`, `#3162`, `#3163`, `#3207`, `#3208`), and ten in the risk classifier, the sudo path, the verify gate, cgroup reaping, ComfyUI cancellation and the config migration (`#3113`, `#3123`, `#3125`, `#3126`, `#3145`, `#3195`, `#3197`, `#3202`, `#3206`, `#3216`) — and `#3245` repairs the last three turns of a capped run, which were throwing the whole KV prefix cache away three times in a row. No shape step happens here; the config shape does not move, and this release ships **42**.

### A queued call can be cancelled before it takes a permit (`#3114`)

The per-call cancel flag was registered *after* `gate.acquire().await`, so a call queued behind the
semaphore had no entry for a front's `×` to name: the request answered 404, the `NotStarted` check
could not be reached for a queued call, and the call ran as soon as a permit freed. Registration
moves above the acquire and the flag is read before the dispatch.

### A call the person stopped is not the model looping (`#3115`)

The four loop guards — identical-call streak, cycle, poll rate, stall count — counted a call the
user stopped with its own `×`. Two cancellations at `max_identical_tool_calls = 1` ended the run
blaming "the model is looping rather than working" for calls the person stopped. A cancelled
outcome is now skipped before the guards see it.

### A cancelled replayed call keeps its column when a hook stops the run (`#3116`)

`resume_tool_calls`' two early exits out of the outcome hooks stored the row with
`set_tool_outcome(is_error)`, dropping the `#3087` `cancelled` column, and told the model "the call
ran" about a call that never finished. Both arms branch on `outcome.cancelled` now and keep the
cancelled sentence.

### A call whose outcome was recorded is never run again (`#3117`)

A pending approval row whose `tool_outcomes` row already existed was answered with a synthetic
`tool_result`, and the spent `#2993` intent row was left in `approvals` for good — so
`eclipse approve <session> --list` kept offering a call that had already run.

### A timed-out turn closes its calls through the approvals table too (`#3118`)

`close_dangling_calls` closed a timed-out turn's calls in the transcript without clearing their
intent rows, contradicting its own "nothing is pending".

### A stale default pin on a chain without it is not the default route (`#3119`)

`route_is_default(Some(name))` answered `true` on the name alone, without asking whether the agent
still holds a route by that name. A stale pin naming `default` after the config moved the lane onto
a chain without it made `advertised_context_window_for` return `[context] window_tokens` for a route
that is not `[provider]`, while `pin_probe_target` resolved the same pin to the chain head.

### An overflow recovery survives the schema cost being counted only after the refusal (`#3120`)

The overflow saving was measured across two scales: a run starting with `context_budget() == 0`
measured the refused request with `spec_tokens = 0`, then `#2618` refreshed `spec_tokens` to the
real schema cost once recovery lowered a window, so `after` carried the schemas and `before` did
not — a recovery that really did halve the history was aborted for "a forced compaction could not
make it measurably smaller". Both sides are measured message-only with the current schema block
added to both (`overflow_shrank`), and `spec_tokens` now charges the caller's own tool definitions
that ride the same request.

### A summary request is retrimmed when the note puts it over the rail (`#3121`)

`cap_summary` never re-checked the assembled request against the rail after the compiled note and
the `sight` describe pass landed, so an overrun went to `provider.chat` as it stood, was refused,
and the turn answered with `Cap::fallback` instead of its summary. It runs the same bounded
`retrim_for_overflow` loop `drive` does.

### A cancel while the turn hook awaits keeps the answer (`#3122`)

A stop that landed while `hooks.model_turn_finished` awaited dropped the reply the model had
already given: the turn had finished, its stats were emitted, the prose was on screen.
`store_partial_reply` stores it now, the finished reply preferred over the streamed deltas.

### A `×` on a flares card reaches the call it names (`#3134`, `#3135`, `#3136`)

The run answered `scope.run.cancel` instead of the call's own flag, so a per-call cancel never set
the run's token, the child ran to completion and the ledger closed `done` (`#3135`). The cancel
watcher is a spawned task and only `watch.abort()` after the await stopped it — which a dropped
future never reaches, and being dropped is the one way a cancelled tool call ends: `watch_cancel`
returns a `WatchGuard` whose `Drop` aborts it (`#3134`). And `execute`'s doc claimed no
`tokio::spawn` appears in it, hiding the one task that outlives the future (`#3136`).

### A percent-encoded credential is not a leak (`#3151`, `#3152`, `#3153`)

`between_forward`, `between_back` and `quoteless` stepped over literal quotes but not `%22`/`%27`,
and a quote closes a value — so a percent-encoded quoted credential ended the walk at the escape and
leaked in the clear (`#3152`). `gap` knew the literal blanks only, so `api_key%20%3D%20…` never
reached its separator, and the `%20` walk ran after `quoteless`, leaving the quote outside the value
(`#3151`). The password branch scanned raw bytes only, so `%26` — the `&` that ends a query
parameter — did not stop it and a URL-encoded query swallowed every parameter behind the password
into one marker (`#3153`).

### A lane turn says which chat it was for (`#3162`, `#3163`)

`Outbound::ignore` was documented as "`true` when a reply is given", the opposite of what
`from_stdout` does (`#3162`). `LaneTurn` had no field for the chat and thread the process asked
for, so cross-chat routing was parsed and dropped; and a blank `{"reply": ""}` came back as
`Some("")`, sending an empty message and skipping the turn the question was owed (`#3163`).

### A delivered card has to be a path inside the workspace (`#3207`, `#3208`)

`marker()` checked only "not empty", so a relative path and a traversal were stripped out of the
prose, counted as a delivered card and written to `delivered.txt` verbatim (`#3207`). And
`record_delivered` wrote any path a reply named into `delivered.txt`, while the read routes grant
access to a path on that list — so a prompt-injected reply could make `/etc/passwd` or
`~/.ssh/id_rsa` fetchable through the dashboard; system trees and the hidden roots the web route
refuses by name are refused at the record too (`#3208`).

### A glued shell payload and a forced refspec are read behind the shell's own syntax (`#3126`, `#3123`)

`shell_payload` matched the dash on the raw word, so a quote or backslash the shell strips first
hid the glued head: `bash '\-c"rm -rf build"'` read its payload as `-rf build` and `danger()`
answered `None`. `forced_refspec` compared words raw too, so `/usr/bin/git push origin +main`,
`\git push`, `git 'push'` all missed and ran with no approval card (`#3123`): `basename` for the
program, `unescape` for the rest.

### A sudo password is only cached once the retry actually ran (`#3125`, `#3113`)

The password was cached before the retry was built, so `build_command` refusing `sudo -S -p ''`
under `shell_allowlist` left an unverified password in `secrets` for the session (`#3125`). And
`sudo_can_take_stdin_alone` treated double quotes as inert content, so `sudo id "$(cat >&2)"` ran
the substitution and printed the plaintext password: only single quotes are inert now, and an
unclosed quote fails closed (`#3113`).

### The approval card names the file the recipe came from (`#3197`, `#3195`)

`verify_gate` named `<project>/.eclipse/environment.json` in every card, whatever was actually
loaded — the loaded path is threaded through `approved` / `approved_build` / `ask` now, and a
recipe that did not run leaves the run held to nothing (`#3195`), the four `budget` fields
committed in the `Ok(report)` arm of the `spawn_blocking` match rather than before the spawn.

### A render future dropped mid-job still cancels and hands the card back (`#3202`)

A generation future dropped mid-render left the job running on ComfyUI and the render card held
for good: `JobCancelGuard` sends `/interrupt` and `/queue delete` from its `Drop`, and `HookGuard`
runs the post-render hand-back, both disarmed on normal completion.

### The shrink order the module header states is the one the code takes (`#3206`)

The header claimed resolution is lowered before quality while `shrink` steps JPEG quality down at
`MAX_EDGE` first. The header matches the code, and a test reads both out of the same source.

### A leaf the async wait gave to the reaper is not reaped twice (`#3216`)

`Drop` started a second `cgroup-reap` thread for a leaf `wait_empty_and_remove_async` had already
handed to the reaper, and spent an extra 25 ms of blocking sleep doing it.

### A baseline is written where it is never seen half-written (`#3145`)

`config/migrate.rs` wrote the baseline with a truncating `std::fs::write`; it goes through
`write_file_atomically` now.

### The last three turns of a run keep the prefix cache they built (`#3245`)

A 200-turn run held a 99.6% prefix hit rate and lost it on turns 199, 200 and 201 — 7.9%, 7.8% and
2.1%, three back-to-back full-context prefill passes — because two mutations hit the one message a
provider's KV cache is anchored on.

The budget note was spliced into `messages[0]`. It now rides at the **tail** of the request as an
ephemeral message: appended to the last `user` row when there is one (a second consecutive `user`
turn is what strict alternating templates refuse), else a `user` row of its own, never a trailing
`system` row — which templates reject or hoist back to index 0 — and never stored.

And `cap_summary` sent `&[]`, stripping the ~12.5K tokens of tool schemas off the front of the
prompt. `ChatProvider` gains a defaulted `supports_tool_choice_none()`; `OpenAiProvider` answers it
from the profile's `supports_tools` and `tool_choice` and the model's `Feature::ToolChoice`
capability row. When it is true the summary sends the run's own `specs` beside a
`ToolChoice::None` patch, so the prefix matches every earlier turn; the schema cost is charged to
`plan_windows` and to both `request_tokens` measurements so the `#3121` refit stays honest. An
endpoint that answers that with a 400 naming `tool_choice` gets one tool-less retry, and the
summary reply still reads `content` alone, so a backend that ignores the field cannot run a tool
call on the turn the cap stopped.

## [0.42.10] — 2027-01-01

A route's flare lane count now comes from the profile that serves the backend rather than from the profile's name (`#3238`), and `[provider]` can state one of its own. Six defects around `[provider.roles]` (`#3137`, `#3138`, `#3139`, `#3140`, `#3141`, `#3142`) are fixed with it. No shape step above is repeated here; the release ships **42**.

### The shipped flare budget now holds the job list the tool advertises (`#3237`)

`flares` takes a job's whole iteration reservation up front and refunds only the part it did not
use (`#755`), so `[flares] total_iterations` is a ceiling on the whole run and not on one job.
The default was `24` beside a per-flare default of `6`: four jobs spent it and jobs 5 and up were
**dropped** — `the run's iteration budget was spent` — before they ever started. The tool schema
accepts up to `MAX_FLARES_PER_RUN` (16) jobs and the description never names a budget, so the
model was offered a shape the shipped config silently refused; `flares run -n 8` lost half its
work on a stock install.

The default is now `16 x 6 = 96`, computed from `MAX_FLARES_PER_RUN` and
`DEFAULT_CHILD_ITERATIONS` rather than typed as a number, and `flares_default_to_three_on_one_local_slot`
asserts the invariant instead of the old literal. A config that wants shorter runs sets a smaller
`total_iterations` — that is a decision about how long one run may be, which is what the key is
for. That change added no key; the shape moves in the section below.

### A route's lane count comes from the profile that serves it (`#3238`)

`NamedRoute::default_parallel()` asked whether the profile was *literally named* `openai`, which
is a different question from the one its own doc comment states — and every case landed wrong.
Ollama Cloud, the profile `eclipse setup` writes for the cloud preset, is not called `openai`, so
it got **one** lane: measured in session `1798734526107-509032-0` on 2026-12-31, seven flares ran
strictly one at a time while `[flares] max_concurrent = 4` sat dead. The local Ollama preset
writes `profile = "openai"` and got **four**, on one box.

The capacity is now declared where the backend is: `ProviderProfile` (and a manifest's
`ProviderProfile` def, so a plugin that knows an account can state a number — an additive manifest
key, the plugin api stays 1) carries `max_parallel`, and the built-ins declare `openai` 4,
`ollama-cloud` 3 and `custom`/`llamacpp` 1. Three is Ollama Cloud's Pay-as-you-go and Pro
concurrency, ten on Max and Team (`ollama.com/pricing`, read 2026-12-31) — a fact about the
account, which is why `max_parallel` on the route stays the operator's override. A route whose
address is this machine or the LAN gets one lane whatever its profile says: one box swaps models
rather than multiplying. The old name test survives only as the fallback for a profile nobody
describes.

`[provider] max_parallel` is the same setting one level up, so `config shape goes to **42**`: a
stock install's whole route table is `[provider]`, `declared_routes()` built that route without a
flare shape, and `config explain provider.max_parallel` answered "not a setting this build reads".
Now it does, `[provider]` carries one, and the dashboard's route form writes it there instead of
refusing the key as one only a named route may hold. `starter-v42.keys` freezes the shape and
`runtime.rs` passes the resolved profiles into the slot table.

### A named route carries no roles table of its own (`#3137`)

`NamedRoute::new` cleared `approver`, `title` and `judge` (`#2785`) but not the
`[provider.roles]` map `#3007` put beside them, so every route — `default` included — carried
the whole table and the doc comment's "what is left is exactly one provider's settings" was
still not true. It clears the table now; role resolution reads `self.provider.roles`, and
`a_named_route_carries_no_roles_table_of_its_own` asserts the table is empty on every
declared route while the role still resolves off `[provider]`.

### A route is not reported as unreachable, hidden or pickable-hidden when the roles table names it (`#3138`, `#3139`, `#3140`, `#3141`, `#3142`)

`[provider.roles]` (`#3007`) names a route per role — `approver`, `title`, `judgement`, `delegate`
— and four places in `config.rs` read the top-level role keys and forgot the table, each with the
same root cause: a route that only the table names looked unused.

`named_as_role` (`#3138`) did not count it, so `routes_outside_chain()` called a live role route
unreached and `doctor` advised adding it to `[provider] fallback` — which would send ordinary
turns to a housekeeping route. `media_only_route` (`#3141`) did not either, so a route that
transcribes *and* takes a role disappeared from `/model` and the dashboard picker, which is
exactly what that function's doc comment promised not to do. `route_references` (`#3139`) named
every key `validate_routes` checks except this one, so a removal left the reference behind and its
own read-back refused the file; `route_detach_and_remove` then used `split_once('.')`, which read
`provider.roles.approver` as section `provider`, key `roles.approver`, so it could not comment the
entry out even once it knew to — it is `rsplit_once` now. `aux_is_shadowed` (`#3142`) checked the
three top-level keys only, so a config whose three housekeeping roles all live in the table had a
dead `[provider] aux` and was told nothing about it.

`validate_route` (`#3140`) gained the `!route.config.roles.is_empty()` check `validate_routes`
already had, so a route carrying its own table is refused with a message naming `roles` rather
than passing the direct call, being written without the table, and failing the read-back as a
mismatch.

## [0.42.9] — 2027-01-01

A cancel control on every tool call, flare and delegate (`#3087`), and the dashboard's session
selection: a selected row that reads as selected, and a date heading that selects its own sessions
(`#3107`). No config key moves, so the config shape does not move and this build ships **41**.

### One call, not the run (`#3087`)

Cancellation existed at run level and nowhere below it: a wrong call could only be stopped by
asking the agent to stop it, and the agent was busy running it. `Cancel` is a whole-run flag, so a
`×` on one card had nothing to flip. There is now a per-call registry —
`CallCancels`, keyed by the `call_id` the model gave the call — and the loop registers each call
before it dispatches it and races that dispatch on the call's own flag. The batch is a `join_all`,
so a stopped call drops its own future (`shell` kills its child through `kill_on_drop`) and its
siblings run to completion; the turn carries on.

Three things the original issue got wrong, and the store shape settled first. A cancelled call is
**neither** a success nor a failure: `Outcome::Cancelled` (`■`, warn) is its own state, it ranks
above `ok` and below `failed` in the page's `STATE_RANK` so a collapsed `×N` row cannot fold it
away, and `tool_outcomes` gained a `cancelled` column — `is_error` is a bool and holds neither
reading, so a reloaded row painted a cancelled call as a break. A row written before the column
existed is still read as cancelled off the sentence the cancel path writes, the anchored-prefix
rule a refusal already uses.

**Who stopped it, and had it acted.** The result sentence names both, because they are two facts:
`cancelled at your request before it started; nothing ran` against `cancelled at your request while
it was running; its effects are unknown`. `shell` is really stopped on drop; a `write_file`, a
memory write or a `delegate` mid-await keeps running unobserved once its future is gone, so "its
effects are unknown" is the only honest claim. It is **not** `interrupted before the tool
finished` — that is the stand-in for a call the store never recorded, i.e. a call that never
started, and reusing it for an in-flight stop is a quiet lie.

**A delegate's `×` stops the child, not the parent.** `run_child` was handed the run's flag, so a
`×` on a delegate card would have taken the whole turn down; the child now gets the call's own
flag, and `scope.run.cancel` is never touched.

**The surfaces.** `POST /api/runs/:id/calls/:call_id/cancel` answers `200 {"cancelled": true}` for
a live call and `404` for an unknown run or a settled call — a settled call's registration went with
its dispatch, so that falls out of one lookup. The dashboard draws a `×` on a running card, shown by
the state class alone so `recordOutcome` hides it the moment the call settles; `case 'cancelled'`
now settles the in-flight rows a run-level stop used to leave spinning for good. The terminal's key
is `Ctrl-X` — a plain `x` is type-ahead in the live composer — and it cancels the oldest
still-running row, naming which call in the note it prints.

Nothing here is yield-not-kill: a `×` still kills a long build rather than handing it to the
background registry. That is a separate issue, and `×` must not mean two things.

### The rail remembers what you picked (`#3107`)

The session list had a bulk bar and a tick per row, and then lost both: `refreshSessions` rebuilds
the rows through `replaceChildren` every few seconds, and the tick lived only on the element the
rebuild threw away, so a selection was gone a beat after it was made. The selection is a `Set` of
ids now — the rail's model, beside `master` — and the DOM is painted from it, so a rebuilt row
comes back ticked. A collapsed section's rows have no element to hold a tick at all, and they are
selectable just the same.

Each date heading (`Today`, `Yesterday`, `Last week`, `Last month`, `Older`) carries its own tick,
a sibling of the fold button rather than a child — a button holding a checkbox is a control holding
a control. It selects the section whole, clears it on a second press, and carries the third state:
`indeterminate` while some of its rows are ticked. Its rows come from the model the rail was built
from, through the same filter `groupList` partitions by, so a heading never claims a session that
is filtered out and a collapsed heading still reports the truth. The accessible name is a
sentence — “Select all sessions in Today” — not the widget.

And the two states now look like two states. **Active** is this session is on screen: the title at
full strength, semi-bold, which is all it ever was. **Selected** is this row is ticked: the accent
glass fill and a lit hairline, on an active row and an inactive one, with its own stronger
treatment when a row is both so neither treatment erases the other. The tick and a live process's
ember both wanted the row's gutter and painted over each other — the **tick keeps its column** (so
a rail of them lines up whatever each row is doing) and the ember moves to the right of it, in the
wider gutter a running row reserves.

## [0.42.8] — 2027-01-01

A repair to 0.42.7, which shipped `#3099` and `#3103` wired but not drawn. No config key moves, so
the config shape does not move and this build ships **41**.

### The card's parts are the row (`#3099`, `#3103`)

`drawCallLabel` appended the muted verb, the coloured target and the tail — and then ran

```js
if (phrase && phrase !== whole) host.textContent = phrase;
```

where `whole` was `verb + target + tail`. That guard was written for the case of a caller sending
parts that disagree with its phrase, but a `shell` call's phrase is **only** its verb: the command is
in `block`, which is the whole point of `#3099`. So `phrase !== whole` was true for exactly the rows
the issue was about, the guard fired every time, and the row went back to a bare `● Ran` with the
command behind the fold — and with one flat colour, because `textContent` had just wiped the spans
`#3103` had drawn.

The guard is gone: when the server sent a `target`, the parts are the row. The no-target path — an
older gateway, a stored row from before — still falls back to the phrase as one run of text.

The test that was supposed to catch this asserted the source *contains* the drawing calls, which it
did — through a function whose last statement erased them. The guard is now stated on the body: no
`textContent` assignment after `host.append(targetSpan(...))`, and no `phrase !== whole`. It was
watched failing against the 0.42.7 page and passing against this one; the drawn text was
additionally run under `node` with a small DOM shim, which is what reproduced the reported screenshot
(`shell row -> "Ran" []` before, `"Ran cd /mnt/sandbox/projects/eclipse && gh release download"
[ 'verb', 't-plain' ]` after). `approving_an_ask_tool_in_the_ui_runs_it` also asserts the frame
carries `verb` / `target` / `target_kind`, so a server that stopped sending them fails here rather
than silently reverting to the flat phrase.

## [0.42.7] — 2027-01-01

Five defects in one seam: the sentence a tool call reads as, and who re-words it. No config key
moves, so the config shape does not move and this build ships **41**.

### The folded tool card names its argument again (`#3099`)

A folded card drew only the phrase, and a `shell` call's phrase is the single word `Running` — so
six finished shell rows read `● Running` with `exit 0 · 3 lines` beside it and the command nowhere
but behind the fold, while an edit row read well only because its phrase carries the path. Commit
`531d8681` made `cmd` a fallback second line for a phrase that was absent, which left `subject`
unused and the argument off the row.

Core now says which part of a phrase is the argument: `present::Target { verb, text, tail, kind }`,
recorded by the same arm that writes the sentence, so `verb + text + tail` is the phrase itself and
no surface re-derives it. A `shell` call's target is its command's first line, whitespace-collapsed
— the rule the terminal already clips by (`COMMAND_FLOOR`, `#3038`). Both dashboard frames (live
`tool_call` and the replayed row) carry `verb` / `target` / `tail` / `target_kind` beside `phrase`,
and `calls::parts` reads them. `present::call` grew a `target` field on every arm that names an
argument; the test `every_arm_that_names_an_argument_records_it_as_the_target` pins the invariant
that the target is a slice of the words.

### The card draws a muted verb and a coloured argument (`#3103`)

The phone has split a phrase into a muted verb and a syntax-coloured target since `#160`, and the
dashboard drew one flat colour. The page now styles what the server split — `details.tool
.toolname .verb` in `--dim`, `t-path` in `--kind-code`, `t-str` in `--k-string`, `t-url` in `--user`,
`plain` in the row's own text — and keeps **no prefix table**: the Android app's seventeen-entry
`ChatStyle.VERB_PREFIXES` against core's forty-two phrases is the drift this avoids. `kind` is a
vocabulary, not a colour; the palette is still the page's.

### A settled call reads in the past tense on the page and in the chat (`#3102`)

`#2919` put a finished call in the past tense in the terminal only. The page wrote the label once
when the call arrived and never touched it again, the chat inserted its verdict under a
still-present-tense header, and the app drew `ev.phrase` untouched — so a row marked `✓ exit 0`
still claimed to be running. The page re-words a live card from the `tool_result` frame (the
renderer keeps each call's `Call` by id, because the result event carries no arguments) and a
replayed row settles from its own `state`; the chat rewrites its `Piece::Call` words through
`present::settled_words`. The past-tense table also covers the verbs the earlier list missed
(`Edited`, `Asked`, `Checked`, `Waiting`, `Generated` and ten more), so `Editing src/x.rs` is
`Edited src/x.rs` once the patch returned.

### Reasoning is counted in characters, once, in core (`#3101`)

One thought was `12 line(s)` in the terminal (wrapped lines, so the number moved with the window),
`1 line` on the page (raw newlines, so a paragraph that fills a 344 dp phone read as one line) and
`4210 chars` on the phone — and a line count stalls while the block streams, where a character
count keeps moving. `present::reasoning_size` and `present::reasoning_summary` are now the one rule:
characters, `1.0k chars` past a thousand, `thinking` while the block is still arriving and `thought`
once it has finished (the phone's two words, which the other two surfaces lacked). The page draws
the sentence the server sends on the `reasoning` frame; a stored message carries its own
`reasoning_summary`. The terminal's `line(s)` plural is gone with it.

### Five registered tools had no arm in `present::call` (`#3100`)

`process`, `web_search` and the three `generate_*` tools were registered and phrased by their own
`describe_call`, which the chat passed in and the terminal and the dashboard passed as `None` — so
a background job's row read `process` and a search read `web_search`. Five arms now mirror each
tool's own one-liner (`Listing background jobs`, `Waiting for background job job-7`, `Searching the
web for \"basalt lanes\"`, `Generating an image (qwen-image-2.1, portrait): a warm kitchen at dawn`).
The guard test that let this class through asserted only "no brace, not empty, not JSON" — which
`Call::new(icon, name)` satisfies — so it now also asserts the words differ from the tool id.

## [0.42.6] — 2026-12-31

Two dashboard defects on the pane you read and the page you sign in through. No config key moves,
so the config shape does not move and this build ships **41**.

### A tool-call card renders as a card, not a square panel (`#3093`)

`details.tool` has drawn a rounded card since the tool-card rework, but a legacy `.msg.tool` rule —
`border-left:3px solid var(--line); border-radius:0; padding:4px 10px` — outranked it: two classes
(0,2,0) beat `details.tool` (0,1,1), so every tool card rendered with square corners and a hard left
rule, in a cold browser profile too. Nothing renders `.msg.tool` without a `<details>` — `addCall()`
is the only producer of the class and it always builds one — so the rule drew nothing it meant to
draw and is now gone rather than overridden. With the collision gone the card takes the phone's
folded geometry: summary padding `7px 12px`, card radius `14px` (between Thinking's `12px` and the
composer's `18px`), the inner `pre.block` and `.preview pre` blocks `6px`, and the collapsed margin
`6px`. CSS only.

### The model pill stops naming the session you just left (`#3092`)

`paintModel()` had two exits with nothing to paint when the pane holds no session: the row is null so
the target is null, and `routeData` stays null until the settings window has been opened — so neither
branch ran and the button kept the text the session left on screen, while the picker was right
because it asks `/api/providers` with no session and gets the chain head. The blank pane is now a
case of its own: a pick made with nothing open is the lane's and is remembered, else the chain head
the routes list names, else the label the server itself rendered into the button, and an unconfigured
install says `(not configured)` rather than a lie.

### The sign-in page wears the dashboard's theme (`#3094`)

`login.html` was never refreshed with the dashboard's design/theme update. Its colours were already
right — `{{PALETTE}}` is injected and the token scan covers the page — but the shapes were
pre-redraw: a flat 10px card with no gradient or shadow, a bare 22px mark beside a flat accent `h1`,
6px fields and a short square button. It now draws the dashboard's brandmark tile (38px, 12px radius,
radial fill, hairline, glow) with the gradient wordmark, the composer's material on the card
(gradient fill, `16px` radius, hairline border, `0 16px 40px -18px` shadow, inset highlight), `10px`
fields with the accent focus ring, a 48px button, the error as a tinted box, and the rail's quiet
accent bloom behind it. The server contract is untouched: one embedded file, the two-shape
`body.token` logic, every placeholder, `autofocus` and `autocomplete` — no JS, no external asset.

## [0.42.5] — 2026-12-31

The dashboard's tool card now reads the way the phone's does, and the approval gate stops asking
about a flag that is not a delete. No config key moves, so the config shape does not move and this
build ships **41**.

### The tool card is one thing to scan, and copy is a glyph (`#3085`)

The card drew two labels side by side — the raw tool name and its subject — with the copy button
down in the body and the verdict pushed off to the right edge, while the Android card had long
since become the shape a person reads at a glance. The dashboard now draws that shape: a `titles`
column beside the state light, the gateway's one-line phrase on the title line and the tool name as
a smaller second line, the verdict beside it, and the copy control on the header row so it is
there whether the card is folded or open. The page's own colours, caret and state lights are
untouched — only the layout moved.

Copy is a glyph on every surface that draws it, not the word: the `copy`, `copy output`, `copy
path` and `copy id` labels became one icon with the words in `title`/`aria-label`, and the
session menu's copy row is the mark alone. A landed write shows a check on the accent for the same
1.2 s the old label said `copied`, and a failure still says why, because that is the one case that
needs a sentence. The glyph is built from DOM nodes rather than markup — the page never assigns
`innerHTML`, and the mark is no exception.

### The card's copy control copies the arguments, not the summary (`#3088`)

The audit of that change found the header was a presentation summary and the copy control was
reading it back: a tool row with no defining argument copied the words it drew rather than the raw
arguments the row was built from. `copyTarget` now takes `el.dataset.args` when it is present and
is not `{}`, so the payload is the call itself — the output when there is one, else the argument
that defines it — and falls back to the displayed text only when there is nothing raw to copy. The
session menu's copy control loses the trailing noun as well, so it is the glyph and nothing else.

### `--delete` is a word, not a prefix the approval gate matches (`#3089`)

`#372` taught the risk classifier about `find . -delete` and `rsync -a --delete` by adding them as
bare whole-command substrings, and a raw `contains` then matched every word those letters begin:
`gh pr merge <n> --delete-branch` tripped the `find`/`rsync` shape with the reason "deletes
whatever it finds" and the turn parked on the approval card, so the merges it had just been asked
to do never ran. Both flags are now read as their own token — quotes and backslashes off first, so
`find . '-delete'` still counts — and `--delete-branch`, `--deleted` and the rest of that family no
longer stop anything. `find . -delete`, `rsync -a --delete` and `git push origin --delete <ref>`
are still gated.

## [0.42.4] — 2026-12-31

Three dashboard defects on one screen — the pane you land on when the browser reattaches to a
turn in flight. No config key moves, so the config shape does not move and this build ships **41**.

### A reattached pane opens on the run, and pages its history (`#3080`)

`openSession` sees a live run and calls `loadSession(id, {untilSeq: start_seq})`, and
`loadSession` asked for the **newest** page (`?limit=50`) and then skipped every row a replay owns
(`seq > untilSeq`). The newest page is at the other end of the transcript, so a run that had
written a page of rows skipped all fifty and painted nothing — an empty pane under a
`↑ load earlier messages` row, with `historyOldest` already set and `historyHasOlder` still true.
An attach now reads `?before=<start_seq + 1>&limit=50`, the page that ends at the run's own
message and carries its user line. The cursor and the filter were always right for this path; only
the URL was the wrong end of the store.

### The paging guard gates on ownership, not on idleness (`#3081`)

`loadOlder()` refused on its first line — `if (loadingOlder || busy …)` — and `attachRun` sets
`busy` while the attach path clears `tailId`, so on a pane attached to a live run the row was
drawn, hovered, clickable and inert: no fetch, no status, no change. `attached = historyUntil !==
null && tailId === null` may page now, a run this page started still may not (`busy && !attached`),
and the re-check after the fetch uses the same condition so a page that lands under an attach is
not thrown away on arrival. That is what the rest of the machinery was built for — the
`historyUntil` filter and the cursor comment in `loadSession` both say so.

### A parked turn says so in this surface's words, and stops its spinner (`#3082`)

A turn that stopped on `Error::AwaitingApproval` printed `Waiting::hint()` — a sentence written
for a terminal, telling a dashboard reader to run `eclipse approve <session> --all` while the
`1 waiting` press sat above the composer — left the call it was holding spinning, and accepted a
steer into a queue no iteration boundary would drain. `calls::Outcome::Waiting` (`⏸`, warn colour)
marks a deferred call, so a reattached pane no longer draws a spinner over a call nobody is
running; the `error` frame carries `deferred: {session, calls}` beside the unchanged sentence (the
CLI and the gateway read the same `Error`, so the words stay), and the page names the pill and
keeps the command as secondary text; `settleWaitingCalls` turns the live spinner into the waiting
mark; and `steer_run` answers `409` for a parked turn instead of accepting words nothing will read.

## [0.42.3] — 2026-12-31

The last three enhancements the roadmap had open, none of them needing a setting. No config key
moves, so the config shape does not move and this build ships **41**.

### A policy picks the turn's route (`#3000`)

`LoopHook` had six events and none of them selected a model, and `RunCtx` held one provider for
the whole run, so "cheap for the reading turns, big for the writing one" was not expressible.
There is a seventh event now — `on_model_select`, asked once per turn before the request is
planned, carrying the session, the turn number, the conversation so far, the route in force and
the routes the run may name. `SelectAction::Keep` is the default, so no existing hook changed
behaviour; `SelectAction::Route(name)` re-resolves the provider for that turn only. A name
outside the offered list is refused with a warning and the turn stays where it was. Three rules
the issue asked for and the code keeps: a `ChainSource::Pinned` run is never asked, the hop is
per turn and does not stick (`Router::select`/`restore`), and a policy hop is not a fallback —
`select` pushes no `Hop`, consults no breaker and consumes no rung, so `route_health` is
untouched. `turn_routes` gains a nullable `hop_kind` column (`policy` / `fallback`, migrated in
place) so a reader can tell the two apart.

### A chat lane is a plugin manifest (`#3066`)

`BOT_ADAPTERS = &["telegram"]` and `telegram::spawn_from_config` meant adding a lane was a change
to `eclipse-gateway`. A `[[channel]]` manifest entry now names a process the way `[[tool]]` does
— argv, `cwd`, `env`, `timeout_secs` — and `Plugins::ask_channel` runs it through the same
`run_command`, with the plugin envelope as its stdin: `{event: "message", …}` out, `{ignore}`,
`{reply}` or `{}` back. `channel::lane_turn` is the lane itself and lives in `eclipse-core`
because the gateway's turn machinery is Telegram-shaped: the process's word (an ignore runs no
turn and opens no session), the turn in the lane's own conversation (`bot_session(channel)`),
and the text back. `eclipse-gateway` is untouched and its 203 tests pass unchanged.

### The two halves `#3017` left, proved (`#3017`)

`2e450e5d` shipped demotion of automation sources and adaptive hydration. Of the issue's other
two points, one works and now has a proof —
`a_fact_the_memory_tool_retained_is_recalled_by_the_next_turn` drives a `memory add` through one
fake bank and reads the fact out of the next turn's prompt. The other has nothing to dedup:
compaction describes the dropped middle into the session's own `memory` row and never forks the
transcript, so "two halves of one compacted conversation" is one `sessions` row already.
`compacting_a_session_twice_leaves_one_row_and_no_second_history` is the guard, and it fails the
day a compaction does fork.

## [0.42.2] — 2026-12-31

The last two dashboard defects the 0.42.1 sweep left open. Both are presentation — a column width
and a word — and neither needed a setting, so the config shape does not move and this build ships
**41**.

### The tools pane's NAME column stops collapsing (`#3073`)

`#2997` built the pane and `#3068` themed it, but the shared name rule broke names with
`overflow-wrap:anywhere`. That does two things at once: it lets a long word break, *and* it makes
the cell's min-content width one character. The table is `table-layout:auto`, so the column-sizing
algorithm was free to shrink `NAME` to its min-content and hand the freed width to the column that
cannot shrink — and the description cell is exactly that column, because `renderTools()` gives it
`class="prompt"` while only `#taskstable td.prompt` had a rule. At a 1693 px viewport the NAME
column landed at 54 px and all 146 registered names wrapped: `audio_understand` drew as six stacked
fragments, the longest name (`media_player__HassMediaPlayerUnmute`, 35 characters) as twelve lines.
The shared rule now breaks with `break-word`, which still breaks a name that genuinely cannot fit
without contributing to min-content sizing; `#toolstable td.name` gets a `24ch` floor and ceiling,
the measured balance point where the description keeps its room; and `#toolstable td.prompt` is the
rule that lets the prose beside it absorb the squeeze. No markup changed and no JavaScript changed.
The `#3068` test keeps all three pinned — a revert to `anywhere`, or either tools-specific rule
dropped, fails there.

### The approvals pill says `smart`, as the terminal does (`#3072`)

`#3045` gave the smart approval mode one word on every surface it touched (`tui/app.rs`,
`tui/mod.rs`, `tui/view.rs`) and the web crate was not in that commit, so the dashboard's
`#statsrow` pill still read `judged` — a second name for the mode, uppercased by CSS so it read
like a separate thing entirely, while its own tooltip already spelled the mode `smart`. The literal
is `smart` now, the comments above it and in `app.rs` name the pill as the terminal does, and the
two order assertions that carried the old word in their failure text say `SMART`. No logic moved:
`JUDGE_ATTR` still shows and hides the pill from the agent's own `approval_judge()`, so a reload
reports what is really in force. The new
`the_smart_approval_pill_says_smart_and_follows_the_agents_own_flag` reads the page through the
real `index` handler both ways: the pill's text is `smart`, carries `judged` nowhere, and is hidden
exactly while the agent is not judging.

## [0.42.1] — 2026-12-31

Three of the six issues left open by the 0.41.21 sweep, plus the one gate defect they surfaced. No
new setting was needed for any of them, so there is nothing to migrate to and no shape step to
announce. The release carries the sentence the reader looks for:

No config key moves, so the config shape does not move and this build ships **41**.

### `/compress` is per session, and it pins a frontier (`#3067`)

`compact_forced` was one `AtomicBool` on the shared `Agent`, set forever by `compress_now()` and
read by every session the process went on to serve. In a long-lived `eclipse-web` or gateway one
`/compress` left *every* session opened afterwards compacting on turn 8 at ~25K tokens of a 110K
budget — the prompt cache busted every turn, the judgement pass run every turn, and recent tool
results evicted after `protect_last_n` steps. The state is now a map keyed by session id
(`compress_now(id)`, `compaction_armed(id)`, `disarm_compaction(id)`); `eclipse-web`'s `/compress`
refuses when no session is open instead of arming the next one; the TUI and the REPL pass their own
session so `/new` and `/resume` start disarmed. The second half is the frontier the issue offered:
`Forced::Armed` is spent once, on the plan that first has something to drop, and from then on
`context::plan_pinned` keeps that same `head_end` and `[#N]` span while everything appended after it
is sent verbatim. A fixed drop is what keeps the prefix cache hot and the stored handoff reusable;
a re-run `plan_forced` moved it one step per turn. The ordinary budget stays a floor under the
pinned drop, so a session that outgrows its rail afterwards still compacts as far as the rail says.

### The Tools view wears the design theme (`#3068`)

`#2997` added the pane's HTML and its JavaScript and left `#tools` and `#toolspane` out of the CSS
selector lists that theme every sibling view. `#tools` joins all six dock lists (base, hover, `.on`,
the `::before` glyph box, its hover, the `.on::before` accent) and gets a masked-SVG wrench where
the other dock rows have their marks. The tools table joins the per-table rules it was missing: the
accent monospace name column, the right-aligned action column and its pill buttons, and the
`tr.off` dimming — which `renderTools()` was already asking for with `tr.className = 'off'`, so
without the rule a deferred tool drew exactly like an offered one. The state cell carries the
server's own *word*, not a class, so `renderTools()` now stamps `data-state` beside it and the
colour rules key on that machine value (`offered` ok, `deferred` warn, `disabled`/`denied` bad)
rather than on a spelling of the sentence. `#toolsfind` gets the pill material the sibling search
inputs have, and no colour literal is added anywhere.

### The project chip is drawn only when it can hide a row (`#3069`)

A chip is drawn per recorded workspace and the gate was `if (!names.size)` — draw whenever *any*
workspace is recorded. That never asks whether the chip can narrow anything, and on the ordinary
store it cannot: a `NULL` workspace matches every filter by design, so with one recorded project the
click keeps every NULL row and that project's rows and changes nothing but the chip's highlight. On
this install, 534 sessions, 465 of them NULL, one chip, zero rows hidden. The gate is now two
distinct non-NULL workspaces, which is the first list a chip can actually filter; the gate clears
`workspaceOnly` as it drops the row, so a filter is never left pointing at a project the row no
longer offers; and the chip's tooltip names the number it narrows to (`— N rows`). The `NULL`
rule is untouched — that is what keeps an upgraded install's whole history visible.

### The tool-log test pins the root it reads (`#3061`)

`tui::toollog::tests::log_tool_returns_before_the_entry_reaches_the_disk` pinned `$HOME` to a
tempdir and then read `<tempdir>/.eclipse/state/log/sesstest.log`. `config.rs::home_root` prefers
`$ECLIPSE_HOME` over `$HOME`, and the documented gate recipe for a host with its own
`~/.eclipse/config.toml` is `ECLIPSE_HOME=/tmp/gate-scratch ./verify.sh` — so under that recipe the
writer wrote into the scratch home and the read failed with "No such file or directory". Pre-existing
at 0.42.0, reproduced there, and fixed by pinning both variables through a `Drop` guard so a
panicking assertion cannot leave the next test pointed at a deleted directory.

## [0.42.0] — 2026-12-30

The 0.41.21 issue sweep: 63 open audit issues worked in waves on one branch — 59 fixed here, three
left half built with what is left named on the issue, and one deferred. The config shape goes to
**41**: five settings the fixes needed, which no build could carry until a release named the shape.

### The four keys this shape adds (`#2996`, `#3007`, `#3013`, `#3012`)

`[tools] always_allow` is what an `Always` answer on the approval card writes — a tool name, or
`shell:<program>` and never a bare `shell`, read fail-closed by `tools_allowlist::always_grants`,
and never `script`/`execute_code`. `[provider.roles]` names a route per role, slotted into the
ladder the per-role keys already followed: a role's own key > `[provider.roles].<role>` >
`[provider] aux` > the selected route, with a `--route` pin above all of it; an unknown route or an
unknown role is a load error naming what exists. `[tools] script_allow` is the per-script grant —
a script named there runs without a card while `[tools] script` stays the rule for every other
one. `[skills] dirs` adds skill roots after the workspace's and before any plugin's
(`Source::Config`). `[agent] turn_timeout_secs` is the turn wall clock, `0` by default so a config
that does not set it behaves exactly as before. `starter-v41.keys` freezes the shape, and
`tests/config_shape.rs` holds the starter to it verbatim.

### The doctor's one recovery, widened (`#3006`)

`eclipse doctor --repair` reads its one value as either a state file or a doctor **area**:
`STATE_FILES` are dotted filenames and an area is the bare word the report prints, so no name is in
both, the state-file reader is tried first and a `None` from it means an area. `--repair provider`
re-runs that area's own probe — the report and the repair now share one
`probe_provider`/`probe_search`/`probe_audio`, so they cannot ask different questions — ignoring
`--offline`, and writes nothing: a stopped endpoint prints its `fix` sentence and exits 0.
*Channels as plugins*, the issue's other half, is deferred to a post-sweep issue.

### One registry walker for the tools view (`#2997`)

`eclipse_core::tools_view::view` turns the registry's own descriptors into rows carrying the
schema's cost and why a tool is hidden (`offered`/`deferred`/`disabled`/`denied`), and both
`eclipse tools list --json` and the dashboard's tools pane (`GET /api/tools`) print those rows, so
the two surfaces cannot disagree. `POST /api/tools/defer` writes `[tools] deferred` through the
same prove-before-save path and refuses an unregistered name.

### A turn with its own wall clock (`#3015`)

`RunOptions::turn_timeout` and `eclipse run --timeout N` bound one turn — a model reply plus the
tool calls it leads to — and the deadline ends it with its own reason and the summary of what got
done. A tool still running at the deadline is killed with its process group.

### A shortened tool result becomes its digest (`#3005`)

`present::digest` names what ran and how it went in one bounded line; the prune's pass 3 stubs a
shortened result to that digest, still naming the spill file and the `[#N]` row.

### A cron job that caps its own turns and resumes its own session (`#3004`)

`max_iterations` and `session` on a `[[job]]` in `cron/jobs.toml` — not keys in `config.toml`, so
no shape move. A `native` row or another bot's is refused; a new one is created on the job's own
lane `bot:cron:<job>`.

### The dashboard's exports, bulk actions and tags (`#3016`)

`GET /api/sessions/:id/export` renders a session through the CLI's own renderer,
`POST /api/sessions/bulk` takes a list of ids with the same per-id refusal a single press gives,
and a tag is a `session_tags` row — many per session, with `sessions tag`/`sessions tags`/
`sessions list --tag` and a chip filter on the rail.

### The redactor reaches the seams the hook could not (`#3011`)

`hooks::Redaction` is one shared allow list and tally, applied to a reply's tool arguments, to the
prompt at the append site, and inside `MemoryTool` before a write lands — not only to a tool
result after the fact.

### A session records the project it ran in (`#2994`)

One nullable `workspace` column stamped at row creation by one `ALTER TABLE`; a `NULL` workspace
matches every workspace, so a row from before the column still appears under the filter. `-c`
filters on it and the rail gets a chip per project.

### The two TUI lifecycle lanes — signals, logs and cancellation (`#3048`, `#3061`, `#3062`, `#3063`, `#3064`)

`SIGTERM` cancels the same flag `^C` does, so the terminal is put back; the interface exits by
re-raising the signal that stopped it (`128+sig`) rather than 0; a `SIGTSTP` handler re-arms
itself from the `SIGCONT` handler, and the pty test puts its child in its own process group
because a stop signal to an orphaned group is discarded by the kernel. `App::log_tool` runs on one
bounded `mpsc` background writer owned by the TUI loop — `try_send` on the UI thread, a drop-flush
on exit — instead of from whichever thread delivered the event.

### Thirteen one-liners and string fixes (`#3037`, `#3039`, `#3040`, `#3041`, `#3042`, `#3043`, `#3044`, `#3045`, `#3046`, `#3050`, `#3054`, `#3059`, `#3060`)

`DIM` comes from `eclipse_core::palette::DIM` rather than the ANSI `DarkGray` slot; the pinned-rail
sentences lose their indentation gaps; `/platforms` stops printing a literal issue tag; `/route`
help names `/route <name>`; `FIELD_HINTS` names the fields the bar draws; `/status` keeps its
indent and names effort once; a notice points at `eclipse notices`, not a flag clap refuses; one
word (`smart`) for the approval mode on every surface; `Status::line` drops the overloaded `↑` and
suppresses totals on zero usage; literal backticks come off `/help` and the budget rows; and one
ellipsis, one control-key spelling (`^T`, `^D`) and one modal title casing.

### The TUI modal, footer and picker lane (`#3028`, `#3029`, `#3030`, `#3031`, `#3032`, `#3033`, `#3034`, `#3035`, `#3036`, `#3038`, `#3047`, `#3049`, `#3051`, `#3052`, `#3053`, `#3055`, `#3056`, `#3057`, `#3058`)

A footer that grew past its box no longer cuts a key in half — the keys have long and short forms
with the room measured as the inner width minus what the filter spent — the cursor still rests on
`Deny`, a badge row is measured before the widget's rect clips it, and the tests read the row
through `badge_line()`/`asking_rows()` so an assertion cannot pass against the bug it names.

### The last of the core and gateway waves (`#2993`, `#2995`, `#2998`, `#2999`, `#3008`, `#3009`, `#3010`, `#3014`, `#3018`, `#3019`, `#3026`, `#3027`)

A run killed mid-tool asks on the next run (`#2993`); `/retry` serves all four fronts with a
composer (`#2995`); a route named after an unset role key is named as that collision (`#2998`);
`POST /v1/chat/completions` carries stream and tools (`#2999`); `GET /api/sessions` carries
`waiting: N` and the rail filters on it (`#3008`); the gateway's two endpoints are covered
(`#3009`); `*` works anywhere in a deferred pattern and `tool_search` walks parameter descriptions
(`#3010`); a provider failure reaches the dashboard as `upstream_status` and `request_id`
(`#3014`); `upgrade --dry-run` fetches and names the commits it would take while
`session::UpgradeLock` holds the swap (`#3018`); `doctor --repair <file>` recovers a malformed
state file and `--fix` never touches it (`#3019`); `advertised_model` asks `/props?model=` first
(`#3026`); and an idle readout is `ctx --` (`#3027`).

## [0.41.21] — 2026-12-30

The 0.41.8 web audit lane: the seventeen fixes in the dashboard page that were merged as #3024
after 0.41.20 was tagged, and the eighteenth issue of that lane closed as falsified. Every fix
carries a test that was reverted to watch it fail, and #2896 and #2897 were measured live in a
headless Chrome against the old binary and the new one.

No config key moves, so the config shape does not move and this build ships **40**.

### The web audit lane, the drawn page (`#2866`, `#2897`, `#2900`)

A stats chip's accessible name is its own measurement again — `aria-label` had been set to the
tooltip sentence, so `↑95 t/s` was announced as "decode speed, tokens per second — the server's own
decode timing when it reports one" and the number never reached a screen reader (`#2866`); a patch
row's summary no longer prints the line delta twice, because the verdict already says `1 hunk · +60
−60` (`#2897`); and the MCP empty-state cell spans all seven columns of its table (`#2900`).

### The web audit lane, the copy control and a truncated diff (`#2870`, `#2871`, `#2872`, `#2896`)

A `web_search` row with hits copies the hits: the branch that built the `title`/`url`/`snippet`
blocks sat inside a `typeof v === 'string'` test it could never pass, so the button fell through to
the raw query (`#2870`); a diff payload is labelled `copy diff` whether or not the page clamped it,
because `rows` holds the changed lines and not the file (`#2871`); a file preview no longer records
itself as loaded when the read failed, which had locked the pane to the error note until a reload
(`#2872`); and the `▾ N more lines` marker on a truncated diff is a button that draws the rest of
the rows — it was a bare `div` with a disclosure caret and nothing behind it (`#2896`).

### The web audit lane, the replay and the rail (`#2867`, `#2868`, `#2884`, `#2892`, `#2893`, `#2894`)

Replay draws the file cards a turn delivered even when the message also carries pictures or has no
text of its own, which is what the live turn already did (`#2867`); a repeat-call collapse during
`loadOlder` compares against the page being prepended instead of the bottom of `log`, where the
newest page sits (`#2868`); `/new` resets the stats row with the session, the transcript and the
URL (`#2884`); an empty or blank rename is ignored on the page rather than sent and refused by the
store with a 400 (`#2892`); archiving the open session with the archived filter off lets go of the
URL, the transcript and the stats, as `delete` does (`#2893`); and a session opened from a find hit
is marked active in the rail, whose hit rows are not in the list `markActive` used to walk (`#2894`).

### The web audit lane, the composer and the panels (`#2883`, `#2885`, `#2898`, `#2899`)

Deleting a `[Pasted #N: …]` placeholder by hand drops its chip with it instead of leaving an orphan
that Send silently skipped (`#2883`); the prefilled `https://` is refused for what it is missing —
a host — and the status line is cleared when a view changes and when an attach prompt opens
(`#2885`); opening the gateway panel no longer flips its pill to "every lane is attached" over a
card reading `Lanes none attached` (`#2898`); and saving a slow MCP server disables the button and
says `saving…` instead of leaving the previous error showing and the button live (`#2899`).

### Falsified (`#2869`)

Nothing to fix: `mdPin` pins every cell to its own grid row and column, so a short row in a
`display: contents` table already leaves its columns empty. That landed in `668077e1`, shipped in
0.41.10, and the issue was filed against the older tree `87e28f0b`.

## [0.41.20] — 2026-12-30

The 0.41.8 minor pile finishes here: the whole TUI behaviour lane — 27 issues across four PRs —
plus batched fixes from the code and web audits and the last of the CLI edges. Every fix carries a
test that was reverted to watch it fail, and twelve were measured live in tmux against the binary
before and after.

No config key moves, so the config shape does not move and this build ships **40**.

### The TUI audit lane, keys and scrolling (`#2906`, `#2925`, `#2923`)

`/help` opened a bordered page over the command list instead of printing thirty-three rows into the
scrollback and losing the top of them (`#2925`); an approval card is settled by the frame that draws
it, so the answer key goes to the card the reader can see rather than into the composer (`#2923`);
and the transcript scrolling question closed on its documented answer — the interface never enters
the alternate screen, so the terminal's own scrollback is the scrollback (`#2906`).

### The TUI audit lane, commands and lifecycle (`#2927`, `#2932`, `#2933`, `#2910`)

`/compress` on a session with no turns says there is nothing to compact (`#2927`); a turn cut off by
Ctrl+D is counted apart as `1 turn (interrupted)` rather than reported as `no turns` (`#2932`); a
terminal that never answers the cursor-position query is told so in a sentence and exit code 1
instead of a ratatui panic and 101 (`#2933`); and the summary row a block is printed with promises
the echo `^T` will actually give it (`#2910`).

### The TUI audit lane, the streaming render (`#2909`, `#2905`)

A streaming reply no longer drops a line out of its own window — `tail_chunk` budgets the cursor row
and the closing blank as well as the text (`#2909`) — and a table split across a streaming chunk is
handed over whole rather than padded in two halves (`#2905`).

### The TUI audit lane, the composer, readout and popups (`#2912`, `#2913`, `#2914`, `#2918`, `#2921`, `#2930`, `#2902`, `#2903`, `#2911`, `#2926`, `#2834`, `#2919`, `#2922`)

The card's bottom border gives way across the separator rule (`#2912`); a picker filtered to nothing
and a command list at zero both say so instead of offering keys to nowhere (`#2913`, `#2914`); the
approval card footer names `1-3 y/n` (`#2918`); the composer row under a question card says what
`esc` really does (`#2921`); a draft during a run is marked off from the hint (`#2930`); `usize::MAX`
reads as `unlimited` (`#2902`); `Σ 0/0` is omitted when the provider reported nothing (`#2903`); the
readout reserves a two-cell gap and sheds optional badges before cutting the left (`#2911`); the
approvals chip says `· auto` below 96 columns (`#2926`); a refusal is `approvals::is_declined`
(`#2834`); a settled tool row reads `Ran`/`Read` (`#2919`); and a denied shell row keeps the command
it refused on a narrow pane (`#2922`).

### The TUI audit lane, the transient lines (`#2904`, `#2915`, `#2916`, `#2928`, `#2908`)

A line the interface opened is settled by the answer that closes it: `! stopping…` by the run's own
outcome (`#2904`), `/model`'s probe by `3 models served` (`#2915`), `/resume`'s by `4 sessions
stored` (`#2916`). The legend names the row below the prompt, where the read-out actually is
(`#2928`), and a re-docked screen draws its rules at the width it is drawn at (`#2908`).

### The code audit, batch 3 — confinement, cap and redaction (`#2795`, `#2796`, `#2851`, `#2766`, `#2768`, `#2769`, `#2770`, `#2105`, `#2336`, `#2466`)

`redact.rs` reads a percent-encoded separator (`#2795`), skips the whitespace a JSON string spells a
fold with (`#2796`), and `RedactSecrets::on_outcome` redacts what it inserts (`#2851`); the
confinement and cap edges of `#2766`, `#2768`, `#2769`, `#2770` close with them, on the separator
walk `#2105`, `#2336` and `#2466` began.

### The code audit, batch 4 — five eclipse-cli issues (`#2824`, `#2826`, `#2827`, `#2828`, `#2830`)

`AgentEvent::Steered` goes through `sanitize` like every other text-bearing arm (`#2824`);
`<state>/log/tui.log` is rotated at 4 MiB rather than growing without bound (`#2826`); the
post-upgrade doctor notice is handed the version that was installed (`#2827`); and the two remaining
CLI edges of the batch close with them (`#2828`, `#2830`).

### The code audit, batch 5 — the setup probe's key, the restart's count and the verify envelope (`#2829`, `#2831`, `#2832`)

The second-endpoint probe no longer falls back to the primary provider's key (`#2829`), `gateway
restart` no longer reports `0 sessions intact` for a store it could not read (`#2831`), and the
verify envelope is the one it means (`#2832`).

### The code audit, batch 6 — the pinned session's read-outs and the Ollama window (`#2821`, `#2822`, `#2797`, `#2798`, `#2848`, `#2844`, `#2780`)

Two `verb.rs` read-outs (`#2821`, `#2822`), the provider's Ollama window (`#2797`, `#2798`), a prune
edge (`#2848`), a generation tool edge (`#2844`) and a flare row (`#2780`).

### The code audit, batch 7 — the pre-start cancel, the pending record, the notice body and the docs filter (`#2779`, `#2839`, `#2853`, `#2823`, `#2771`, `#2773`)

A cancel before the start (`#2779`), a pending record (`#2839`), a notice body (`#2853`), an `fs.rs`
edge (`#2823`) and two docs-tool filters (`#2771`, `#2773`).

### The code audit, batch 8 — the escaped caps, the header ceiling, stderr and the cooldown (`#2840`, `#2841`, `#2842`, `#2852`, `#2811`, `#2794`)

Two diagnostics edges (`#2840`, `#2841`), an LSP framing edge (`#2842`), a cron cooldown (`#2852`),
an MCP OAuth header ceiling (`#2811`) and a router/route-health edge (`#2794`).

### The code audit, batch 9 — the shown count, the unchecked handoff, the silent vision route, the seeded mode and the dropped sections (`#2772`, `#2805`, `#2838`, `#2855`, `#2804`)

A skills tool's shown count (`#2772`), an unchecked compaction handoff (`#2805`), a doctor edge
(`#2838`), a checkpoints edge (`#2855`) and a compaction edge (`#2804`).

### The code audit, batch 10 — the cleared roles, the base read, the comment scan, the unreadable range, the schema assertion, the focus and the tables (`#2819`, `#2820`, `#2857`, `#2858`, `#2859`, `#2873`, `#2888`, `#2890`)

`roles_json` normalises every slot (`#2819`); an unreadable base config refuses the edit instead of
proving it against an empty file (`#2820`); the native-terminal guard tracks string literals
(`#2857`); the unreadable-range and schema tests assert the behaviour they are named for (`#2858`,
`#2859`); `login.html` emits one autofocus on the field the shape shows (`#2873`); a pipe inside an
inline code span no longer splits a table cell (`#2888`); and two tables written flush against each
other stay two tables (`#2890`).

### The search endpoint keeps its own query string (`#2775`)

`[search] url` may carry a query string and the request keeps it, rather than replacing it with the
endpoint's own.

## [0.41.19] — 2026-12-29

Seventeen issues off the 0.41.8 minor pile in three merged batches, plus #2981 — the calmer tool
transcript — as its own PR. Every fix carries a test that was reverted to watch it fail before the
fix went back in, except the two whose evidence is the code alone and which say so.

No config key moves, so the config shape does not move and this build ships **40**.

### A tool body is tokenized from one core table (`#2981`)

`md::code_spans` is public and `md::highlight_lines` wraps it per line, with `Lang::from_path`
naming a language from a file path and shell text colouring `--flag` and the operators as tokens
of their own. The dashboard and the TUI both draw a tool body through that table now, so a shell
command reads the same in both and no second highlighter grew in JavaScript.

Under `tool_display = folded` the dashboard stops opening the newest card — `openNewest` is gone
with `#1611`'s rule — and a folded diff row carries `+N` in the ok colour and `−M` in the bad one.
A failed call still opens itself. The TUI row carries the same two counts, and an unfolded body
there goes through the same `span_style` a reply uses.

### An atomic `/yolo` toggle (`#2793`)

`Yolo::apply("")` was a load then a store on the shared `AtomicBool`, so two fronts sharing the flag
could both read `off` and both write `on`, dropping one toggle. The flip is `fetch_xor` now — the
test drives sixteen toggles from eight threads and counts the answers, which reads 9/7 against the
old code and 8/8 here.

### A set-but-empty variable is not "not set" (`#2778`)

`${NAME}` filtered an empty value out of the lookup, so a variable plainly set to `""` failed with
"is not set" and sent the reader hunting for it. It says "set but empty" and points at the `:-`
form, which still accepts the empty value.

### A run that died mid-tool is an interruption, whatever ended it (`#2801`, `#2802`)

`TurnVerdict::of` asked `died_mid_tool` only about a cancel, so a stream that dropped and ended
`Failed` recorded `Kind::Failed` — hiding the shape the next turn has to repair. `Failed` takes the
same check and keeps its note. `Kind::Interrupted.sentence()` no longer claims the last call "never
ran" when its result was in the transcript: it was false about side effects that had happened.

### A `setup.json` this build reads is the only one it merges into (`#2791`)

`SetupRecord::merge_and_write` refused only a file from a *newer* build, so one whose `version` was
missing, not an integer, or older came back `Ok(None)` and was replaced by this run's probes alone —
every recorded answer gone. Any existing file whose version is not this one is refused by name; the
newer case keeps its wording, and broken JSON stays `read_checked`'s error.

### Credentials stay out of the download path (`#2777`)

`download()` formatted the raw URL and the unredacted `reqwest` error into its messages, so a
failure on a URL with a userinfo or a signed query printed the credential. `shown()` and `quiet()`
moved into `http.rs` — they were byte-identical copies in `tools_browser` and `tools_web_search` —
and the two copies delegate.

### A monitor URL keeps the approval card on one line (`#2774`)

`CronTool::describe_call` printed a monitor URL raw, so a newline in it split the one-line summary
the prompt above it is escaped to keep. It is `{:?}`, like the prompt.

### A search answer is refused before it is copied (`#2776`)

`fetch_hits` copied a chunk onto the heap and only then checked `READ_CAP`. The length is compared
before the bytes are kept. The new test pins the refusal and its wording; it cannot prove the copy
is gone, and its own comment says so.

### A silent turn is not a token count (`#2792`)

`UsageTotals::add` counted a turn that reported no usage at all, and added `cached_tokens` even when
`prompt_tokens` was `None` — pushing `cache_ratio` past 1.0. A silent turn is skipped, and a lone
cache figure contributes nothing.

### A Windows path is the same program as its bare name (`#2799`)

`normalise` stripped a `.exe` suffix but split only on `/`, so `C:\Python311\python.exe`
normalised to the whole path and the refusal table could never match it.

### A worker receives the system text it was given (`#2781`)

`run_worker` dropped `job.system`, so the `WORKTREE_SYSTEM_NOTE` a `write: true` flare builds never
reached the worker. `worker::run` has no system parameter, so the text is prepended to the prompt;
the test drives a worker that echoes the prompt it received.

### A wrong-typed argument is refused, not dropped (`#2845`)

`transcribe` read the optional `language` with `and_then(Value::as_str)`, so a number or a boolean
went as "omitted" and the audio was sent with no hint. It goes through `opt_str_arg`, as the
sibling `SpeakTool` already did.

### A JPEG marker behind a fill byte is read (`#2846`)

The SOFn walker took `at + 1` as the marker and `at + 2..4` as its length. A fill byte
(`0xFF 0xFF 0xC0`) shifted every field, and `0x01` / `0xD0`–`0xD9` — markers with no length field —
had their absence of one read as data.

### A job snapshot is built inside its ceiling (`#2767`)

`JobSnapshot::render` formatted the whole snapshot into one `String` and only then capped it. The
parts are appended to the room that is left, and the marker is held back from the budget. The test
also pins `max = 0`, where the old `cap_lines` emitted the 19-byte marker under a zero-byte ceiling.

### A bootstrap phase does not move the verdict (`#2837`)

`Report::conclude` took the max over every phase outcome, `bootstrap` included — contradicting
`Phase::is_evidence`, which says setup never counts. A bootstrap that failed, or that `--only`
skipped, turned a passing build and test into `fail` or `unverified`. `start` still counts.

### `edition.workspace = true` is read from its own manifest (`#2843`)

`edition_of` applied its string test after the workspace fallback, so a manifest that is both a
`[package]` with that table and the `[workspace]` declaring the edition evaluated the first branch
to `None` and skipped the second — and `rustfmt` ran with no `--edition`.

### The clamp docs name their floor (`#2800`)

The reasoning module doc and the `LADDER` doc said clamping is "never upward", while `clamp()` has
a floor fallback an existing test already asserted. Docs only.

## [0.41.18] — 2026-12-29

Four issues off the 0.41.8 minor pile: the test-guard quartet, one per file. Two of them are holes
in the `docs_claims` gate itself — the parsers it runs every release — so the test file is the
product there, and each new assertion was watched red against the unfixed parser before the parser
moved. One is a lock test that proved nothing when the scheduler was slow, and one is a header
that claimed coverage the file it heads does not have.

No config key moves, so the config shape does not move and this build ships **40**.

### A `### ` heading names every issue group it carries (`#2874`)

`heading_issues` read only the first `(`#…)` group on a heading line, so a heading naming two
issues — ``### Fix A (`#2700`) and B (`#2701`)`` — lost `#2701` from both places that parse feeds:
the duplicate check in `every_release_names_each_issue_and_each_shape_once`, and the `shipped` set
`what_is_next_names_this_release_and_no_shipped_issue` builds. A release could name an issue twice
through a second group, and the plan could advertise a shipped issue as work to do, with nothing
saying so. Every group on the line is read now, each expanding its own sweep range.

### Every shape claim in a section is read, wrapped or not (`#2875`)

`shape_steps` lowercased one line at a time and called `split_once` on it, so a second
`config shape goes to **N**` on the same line and a claim whose sentence wraps across a line break
were both dropped from the list the duplicate-shape check is given. The section is unwrapped a
paragraph at a time — a blank line still ends one, so no claim can be stitched together out of two
paragraphs — and every occurrence of the marker is read.

### The cancel header says what its two tests check (`#2876`)

`crates/eclipse-core/tests/cancel_reach.rs` opened by claiming it covered the child agent a
`delegate` call started. It does not: its two tests are the in-flight model request and the verify
gate's approval card. The delegate half is proven, by
`tools_delegate::tests::a_cancelled_parent_stops_the_child_run` in
`crates/eclipse-core/src/tools_delegate.rs`, where the child is parked inside its own model call
when the parent's flag is set. That is a header to correct and not a coverage gap, so the header is
what changed — it now names both tests and points at the test that checks the rest.

### The per-path lock test handshakes instead of sleeping (`#2877`)

The `#2674` half of `two_checks_of_one_path_never_overlap_and_two_paths_never_wait` spawned a
holder of `/w/one.rs` and slept a fixed 20 ms before timing `/w/two.rs` and `/w/three.rs`. A
scheduler that delayed the spawned task past 20 ms left the half proving nothing: both other locks
were taken before `/w/one.rs` was ever held, so a registry with one global mutex passed it in
silence. The holder now notifies the test the moment its guard is in hand — `notify_one`, so the
permit is stored — and the timed block starts on that signal.

## [0.41.17] — 2026-12-29

Nine issues off the 0.41.8 minor pile, taken by file: one in `crates/eclipse-core/src/runtime.rs`
(two issues), one in `crates/eclipse-core/src/session.rs` (two issues), and five in the shipped
prose (`skills/eclipse-operations/SKILL.md`, `docs/TODO.md`, and the runtime note the 0.41.8 entry
made about pick probes).

No config key moves, so the config shape does not move and this build ships **40**.

### A failed describe route ends the turn on the fallback, not on an error (`#2763`)

`budget_summary` awaited `self.sight(..)` with `?`, so a describe route that could not answer —
after the iteration budget was already spent — returned `Err(Vision)` and threw away the run, its
transcript and the sentence that says where it stopped. A non-cancel failure now sets
`last_failure` and breaks, which is what `budget_fallback` reads; a `Cancelled` is still a cancel.

The same function assembled its request with a bare `None` for the note, so a compaction that fired
inside the budget summary dropped the middle turns out of the account the model was asked to write
with nothing saying so — it now compiles the note through `compiled_note` like any other request.
And the body-budget pass runs on it too: `reencode_older_pictures` first, then the eviction
backstop, so a long screenshot history does not reach an endpoint's byte cap unfitted.

### A silent pick probe is still a probe (`#2881`)

`advertised_context_window` and `advertised_context_window_for` returned `seen.window` without
marking the key probed, so a pick whose endpoint answered nothing left the key unasked — and the
run the pick preceded spent a request asking the same silence again. The 0.41.8 note already said
the pick probes record the key they asked; both now do, with the key resolved before the round
trip.

### A stored verdict is not walked backwards, and a missing session is refused (`#2803`)

`set_last_verdict` overwrote `last_verdict` unconditionally, so a resumed or out-of-order writer
replaying an older ending replaced a newer settled one — and a write naming a session that is not
there answered `Ok(())`. The stored verdict's `at_ms` is read first and a newer one stands; a
missing row is an error, the shape `set_pinned` and `set_archived` already answer.

### The prose the audit found out of step (`#2806`, `#2863`, `#2864`, `#2865`, `#2860`, `#2861`)

`tool_changes`' doc comment and schema comment called the column unified diff text; it holds the
JSON-encoded `diff::Row` entries `Change::encode` writes (`#2806`). `eclipse-operations` said the
command registry has 29 commands — it has 30 (`#2863`) — omitted the last recorded turn
(`turn_routes`) from its "which setting wins" list, where it sits between the session pin and the
lane default, superseded by `session_effort.model_cleared_at_ms` (`#2864`), and called the
`/reasoning` override process-memory-only and lost on a restart, where the dashboard writes a
durable per-session row into `session_effort` (`#2865`). In `docs/TODO.md`, the bullet labelled
`0.40.0` was the `0.39.0` release (`context.prune`, shape 37) (`#2860`), and `What is next` still
called `#2688`, `#2684` and `#2686` open after both releases closed them (`#2861`).

## [0.41.16] — 2026-12-29

Four issues off the 0.41.8 minor pile — three findings in `crates/eclipse-core/src/runtime.rs` and
the one major that was still open, in `crates/eclipse-core/src/stream.rs`.

No config key moves, so the config shape does not move and this build ships **40**.

### The reported model is the one answering, and the probe files under the key it asked

Three fixes in the runtime's view of "which route answered" (`#2760`, `#2761`) and one in the
resumed transcript (`#2762`).

`report_route` read `model_override` instead of `active_model()`, so a session pin naming a
different model paired the answering route's `base_url` with the lane's override — and
`reasoning_report`, and the `TurnStats` event that carries it, resolved the reasoning policy for a
model that was not answering the request (`#2760`).

The `endpoint|model` key a probe's answer is filed under was recomputed *after* the HTTP round
trip, so a `/model` pick or a route change during the await filed model A's answer under model B's
key and left B unprobed. It is captured before the await now. The same issue had
`learn_window_for_this_run` — the probe on behalf of a session pin — calling
`set_advertised_window`, which writes the **process-wide** atomic: one session's window was handed
to every later model with none of its own (`#2761`).

`resume_tool_calls` pushed its repaired and replayed tool results into `history` with `msg.seq`
still `None`. `span_of(history, &dropped)` answers `(None, None)` for a message with no `seq`, so no
stored handoff could cover a drop that started or ended on one — every later request recompiled it
and re-paid the judgement call (`#2762`).

### Every reasoning carrier a backend uses

Eclipse recognised one: `reasoning_content`. An Ollama Cloud route delivers its thinking as
`reasoning`, as `reasoning_details`, or inline as a think block inside the content, so its dashboard
showed no reasoning block and `expand all thinking` stayed disabled (`#2971`).

Inline think blocks are **moved out of the answer** into reasoning, by a state machine rather than a
`replace`: a tag can be split across two deltas, so a tail that could still become one is held back
rather than painted as text; a tag opens only at the start of the stream or right after a newline
(mid-line it is the model's own prose about a tag); and a block that never closes swallows the rest
of the stream as reasoning.

The scalar fields — `reasoning_content`, `reasoning`, `reasoning_text` — are one value under three
names, so the first non-empty one on a delta is it. `reasoning_details` is an array of objects
rather than a string and is flattened in array order, `text` then `summary` then a bare string, with
`encrypted` entries skipped — a signature to replay, not words to read — and read only when the same
delta carried no scalar field.

All three carriers go through one door, so the 8 MiB ceiling and the `Delta::Reasoning` event exist
once. `message.rs`, `runtime.rs` and the dashboard needed no change: the stored field already
serialises as `reasoning_content`.

## [0.41.15] — 2026-12-29

`develop` is gone: one long-lived branch, one place for a change to land, and one word for the
track a source install follows. The config shape goes to **40** — `update.track` takes `release`
alone, because the second word named a branch that no longer exists.

### One branch: `main` is where work lands and what is released

Every topic branch now goes straight to `main`, and `develop` is deleted on GitHub along with its
protection ruleset and the `from-develop` check the main ruleset required. The branch model was
two integration steps for one release: a topic merged into `develop`, then `develop` merged into
`main`, with a required check that refused any pull request into `main` from anywhere else. It also
cost the issues: GitHub honours `Closes #N` only on a merge into the default branch, so every fix
merged into `develop` shipped green and left its issue reading `OPEN`. `main` is bleeding edge now,
and the stable path for anyone who wants one is the release tarball or crates.io.

### `update.track` takes `release`, the only branch there is

`Track::Develop`, its branch arm and `DEVELOP_LATEST_URL` (`commits/develop`) are deleted, and
`update.track` accepts `release` alone: a file still carrying `track = "develop"` fails to load and
says what it read and what it takes, rather than falling back to the release track in silence. The
key itself stays — a file from the two-branch shape carries it, and a key that disappeared would be
a file that no longer loads. The starter key set is unchanged: shape 40 has every key shape 39 has
— the setting is the same, the values it accepts are not.

### `install.sh --track` writes `release` and switches nothing

The `follow_track_branch` block is deleted with the branch it moved a checkout onto. `--track`
still writes `[update] track` into the config, refuses `--upgrade`, and refuses any value but
`release`, naming it. A release tarball has no branch to follow, so the tarball refusal that used
to explain the develop track went with it.

### `eclipse upgrade` follows `main` with nothing else to name

`followed_branch` refuses a checkout on any other branch the same way, with one difference worth
reading: the refusal no longer offers `eclipse config set update.track` as the way out, because
there is no second value to set. It names the branch it found, the branch it follows and the
command that switches the checkout. A checkout left on `develop` is refused by that same sentence.

### The first fixes under the one-branch model

With `main` the only branch a topic lands on, the 0.41.8 audit's minor pile started merging there
directly. `docs/USER.md` lost three wrong claims: the build section named two binaries and omitted
`eclipse-gateway` (`#2879`); "the default config sends none of them" was false, because
`SHIPPED_SPELLING` writes `reasoning_effort = "medium"` on a live line (`#2878`); and "`plan` and
`docs` are the built-ins with no key at all" ignored seven others with fixed policies (`#2880`).
In `config.rs`, `key_of` rejected a dotted key, so
`extra_body.chat_template_kwargs.enable_thinking = false` left the field unseen and every save on
that route refused with `duplicate key extra_body` (`#2783`); `parse_text` validated before
`apply_env` where the loader applies it first, so a writer could prove and save a config the next
start refused (`#2784`); and `docs/TECHNICAL.md` still said `config_version = 3` (`#2862`).

### An index read is bounded, its ranges are read, a repeated name is refused

`plugin_index::fetch` read the body with `response.text()`, which grows a `String` for as long as
the server keeps sending — an index URL answering an endless stream was memory the gateway held
until the request failed. It is read chunk by chunk against `MAX_INDEX_BYTES` now (`#2807`).
`satisfies` documented "an unparsable range answers `None`" and did not: the text after `>=` or
`<` went straight to `version_gt`, whose `unwrap_or(0)` answered for it, so `">=abc"` satisfied
and `">=1.0 || >=2.0"` refused (`#2808`). And `Index::parse` allowed two entries of one name,
which `Index::find` then resolved to the first — an entry no command could select (`#2809`).

### A press nobody could show, a `MEDIA:` file read whole, a table inside a fence

In the Telegram lane, a gate-card press whose `editMessageText` fails denies the call at once —
right, nobody saw the choice land — but the drop guard then painted `⌛ expired — nobody answered`
over a press that had been made; it now says the press could not be shown on the card (`#2814`).
`send_file` read a `MEDIA:` file whole with `std::fs::read` before any ceiling, so a large file or
a directory was memory the gateway held until it died: the size comes from `metadata` first and is
refused by name past `MAX_FILE_BYTES` (`#2816`). And `tables_for_markdown` had no fence state, so
a GFM table inside a ``` fence was rewritten into bullets — the example a model shows, corrupted;
the rule now comes from `md::Parser` (`#2817`).

## [0.41.14] — 2026-12-29

The first runtime batch of the 0.41.8 whole-tree audit's minor pile, taken by file: six findings in
`crates/eclipse-core/src/runtime.rs`.

No config key moves, so the config shape does not move and this build ships **39**.

### The route in force decides the reply reserve (`#2759`)

`reply_reservation` read `max_tokens` from `effective_cfg()` — the route the run *started* on — so
a run that hopped to a fallback route subtracted the starting route's `max_tokens` from the
answering route's `context_window()`. `context_budget()` then compacted against a number belonging
to another endpoint, over- or under-compacting on the hopped route. It reads `active_route_cfg()`.

### The route in force decides the vision claim (`#2758`)

`turn_sees` read `stated_blind` from `effective_cfg()` too, so a fallback route configured
`vision = false` had the person's own claim overruled by the endpoint's `advertised_visions` entry
— and a route stating nothing could be told blind by the route it hopped away from.

### A model-only pin is not always the default route (`#2757`)

`pin_is_default_route` answered `true` for any route-less pin, ignoring the lane's own route. So
`advertised_context_window_for` handed it `[context] window_tokens` — a number that belongs to
`[provider]` itself (`#2438`, `#2617`) — and skipped the probe that would have answered for the
endpoint the pin really talks to. The `None` arm delegates to `route_in_force_is_default()`.

### The warm-cache gate weighs the planned request (`#2756`)

`reclaimable` and `request` were computed from `history` while the `Windows` indices they were
sliced with were computed against the pruned copy, so the gate weighed a request larger than the
one the turn would send. `planned` is bound above the check and both figures read it.

### A call whose answer moves is not a repeat (`#2755`)

The identical-call streak keyed on the name and the arguments and nothing else, so
`shell("date +%s%N")` repeating while its output changed was warned that "each one will return
what the last one returned" and then stopped at twice the threshold — pre-empting the `#1745` poll
guard that exists for exactly that shape. The result digest joins the key.

### A resumed call records the change of the row that ran (`#2754`)

`resume_tool_calls` passed `call.function.arguments` to `record_tool_change` instead of the
approved row's `arguments`. They differ whenever an `on_dispatch` hook repaired the call before the
gate saw it — and the row is the replay source, so the stored change record described a file
nobody wrote.

## [0.41.13] — 2026-12-29

The second batch of the 0.41.8 whole-tree audit's minor pile, taken by file: three findings in the
TOML and `.env` text editing of `crates/eclipse-core/src/config.rs`.

No config key moves, so the config shape does not move and this build ships **39**.

### A TOML header padded with spaces is still its section (`#2786`)

`[ provider ]` and `[tools ]` are valid TOML 1.0 headers — `toml` reads the first as
`{ provider = { … } }` — and `classify` sent them to `Header::Other` because `name.trim() != name`.
So `header_state` answered `None`, `toml_value` found nothing, `toml_comment_out` left the key
active, and `place_line` appended a duplicate `[provider]` at EOF: unparseable TOML from an edit
that reported success. The name is trimmed now; the bracket check stays, because `[[a]]` is an array
header and not a section. An existing assertion had `classify("[ spaced ]") == Header::Other`, which
was the bug written down; it is `Section("spaced")` now.

### A value drops its comment and reads a literal string (`#2787`)

`key_value` promises the value "unquoted" and stripped only surrounding double quotes after
trimming. `model = "a" # "b"` came back as `a" # "b"` — the quote inside the comment unquoted the
value across the comment — and `model = 'gpt-4o'` kept its quotes. The trailing `#` comment is cut
first and only outside quotes, so a `#` inside a string stays part of the value, and a TOML literal
`'...'` is unquoted without the escape pass a basic string needs.

### A `.env` save replaces the line the parser reads (`#2788`)

`save_dotenv_var` found an existing line by `trim_start().strip_prefix(key)` then `=`, so only
`KEY=` matched. `export OPENAI_API_KEY=old` and `OPENAI_API_KEY = old` are both assignments to that
key as far as `crate::dotenv` reads them, and the save appended a second line instead of replacing
the first: its read-back proof passed on last-one-wins while the old secret stayed on disk. The line
is identified through the same `crate::dotenv::strip_export` and `split_once('=')`/`trim` the parser
uses, so the two cannot disagree about which line is which key.

## [0.41.12] — 2026-12-29

The first batch of the 0.41.8 whole-tree audit's minor pile, taken by file: three findings in
`crates/eclipse-core/src/config.rs`. No config key moves, so the config shape does not move and
this build ships **39**.

### A named route carries no role keys (`#2785`)

`NamedRoute::new` stripped `route`, `fallback`, `aux` and `delegate` and stopped there: `#799` added
`approver`, `title` and `judge` afterwards and the constructor was never told. Every `NamedRoute`
therefore carried the `[provider]` table's three role keys — a route table that belongs to no route,
contradicting the doc comment's "what is left is exactly one provider's settings" and the
`ProviderConfig` docs' "only meaningful directly under `[provider]`". Role resolution reads
`self.provider.approver` directly, so none of them was ever needed on a route; all three are cleared
alongside the other four.

### The handoff floor refusal names the real default (`#2789`)

`ContextPolicyConfig::validate` refused a short `context.handoff_chars` with "200 is the floor and
6000 is the default". `#2594` raised the default to 12_000 and the message was not told, so the one
sentence a person reads while fixing the key named half the number the shipped config uses. The
message interpolates `Self::default().handoff_chars` now, so the two cannot drift apart again.

### `global_context_dir`'s doc matches its body (`#2790`)

The doc said "the config directory, whatever `--config` says" while the body delegates to
`config_file_dir`, which `#867` had already made the answer for the config **in force** — the file
this was loaded from first. `--config /other/x.toml` moves it, which is the whole point of `#867`.
The behaviour was already pinned by `the_directories_follow_the_config_file_the_loader_was_given`;
the doc now says what it does.

## [0.41.11] — 2026-12-29

A repair release for the full-screen interface. Six issues from the 0.41.8 TUI behaviour audit —
the six remaining majors, each reproduced with real keystrokes in tmux before and after. No config
key moves, so the config shape does not move and this build ships **39**.

### Typing during startup no longer echoes above the banner (`#2901`)

The banner is printed before the MCP servers start (`#1251`), so for a moment this process is an
ordinary program on an echoing tty: what is typed there is echoed onto the banner and held in
canonical mode until `Enter`. The interface then reads the whole line, `\n` included — and crossterm
reads a `\n` in raw mode as `Ctrl+J` (`#371`), so the submit became a letter in the composer. The
prompt stayed typed and unsent and its echo was stranded above the banner for good.
`term::StartupQuiet` arms before the banner and drops immediately before `tui::run`: it clears
`ECHO | ICANON | ICRNL`, keeps `OPOST` (the banner is written with plain `\n`) and `ISIG`, arms the
restore-and-reraise handlers `EchoOff` already uses, and restores with `TCSANOW` rather than
`TCSAFLUSH` — the keystrokes typed at the banner are the ones the guard exists to keep.

### A resize re-anchors the composer and puts the transcript back (`#2907`, `#2929`)

One root cause from two audit slices. The inline live region's origin is computed once from the
cursor, and `autoresize` keeps the cursor at the same *relative* row inside it — so a horizontal
shrink, which clears the screen, left the visible transcript gone and the composer and read-out
floating with dead rows under them; growing back kept the old 80-column rules above the active one.
`redock` runs on `UiEvent::Resized` and on the `/clear` wipe: it clears the visible screen (the
scrollback is the reader's and is not touched), prints the header and the tail of the *finished*
transcript at the new width, and recreates the inline terminal so the live region anchors at the
bottom. `above_lines` builds exactly as many rows as there are above the live region, so the count
can never leave the viewport short of the bottom.

### The approval card wraps a long command (`#2917`)

`#609` cut the summary to one line because a wrapped command pushed `Deny` off the bottom of the
card — which spent the same rows on a decision made from a command's first seventy characters: the
trailing flags, the path, the redirect were exactly what the ellipsis hid. `approval_summary` wraps
the command to the card's inner width, bounded by the rows the frame can spare, and says
`… N more lines` when the bound bites. The title, labels and key hint stay one row each (`#2080`),
so `Deny` and `enter confirm` stay on the card.

### `/clear` empties the screen (`#2924`)

`terminal.clear()` on an inline viewport clears from the *viewport origin* down — the live region
and everything under it, which is nothing the reader had been reading. The transcript is printed
above the viewport, into the ordinary screen, so `/clear` left every line of it in place and looked
like a command that did nothing at all. The wipe now goes through the same repair a resize does.

### A cancelled stream keeps the partial reply (`#2931`)

`reply.content` does not exist until the request finishes, so a stop pressed mid-stream dropped
every token already on screen: the store never heard of them and `--continue` reopened on the
question alone. The runtime assembles the deltas in `streamed_text` and, when the request is
cancelled with prose on screen, stores that prose as the turn's answer — the verdict already reads
`cancelled`, so a reopened session can tell a whole answer from a half one. Ctrl+D cancelled nothing
before: leaving with a run in flight killed the spawned run with the process, so the loop now
cancels and waits up to three seconds for the `Done` that carries the flush.

## [0.41.10] — 2026-12-28

A repair release for the dashboard's markdown renderer and one question card. Six issues from the
0.41.8 behaviour audits: four in the page's markdown, the attach-menu toggle, and a free-text
answer typed at a question card. No config key moves, so the config shape does not move and this
build ships **39**.

### A nested markdown list keeps its depth (`#2886`)

`LineKind::ListItem { depth }` is a struct variant, so serde hands the page `{list_item: {depth: N}}`
and the payload — not the number — is what `mdKind` returns. `Math.min(value || 0, 6)` on an object
is `NaN`, so every nested item drew as `md-li-NaN`, a class no rule matched: all three levels sat at
0 px and a wrapped continuation line snapped back to the left margin. The page reads the depth out
of the payload now (and still takes a bare number, because a surface may hand it the depth alone).

### A ragged table no longer scrambles the rows under it (`#2887`)

A table is one grid and a row is `display:contents`, so the browser places every cell in document
order and a row has no box of its own to end at: a row of one cell left columns 2..n free and the
next row's first cell slid into column 2. Measured on `| A | B | C |` followed by `| only-one |`,
`only-one` landed in column 4 and `1` in column 5 with `2` wrapped back to column 1. Every cell is
now pinned to its own row and column, so the columns a short row did not fill stay empty — and a
cell that contains a `│` is still one cell, split on the parse's `bar` span kind and never on the
glyph.

### A wide table scrolls instead of crushing its columns (`#2889`)

`.md-table` had no overflow of its own and `.md-cell` carried `min-width: 0` with
`overflow-wrap: anywhere`, which lets a column's intrinsic minimum collapse to a single character.
A fifteen-column table came out as fifteen 17 px vertical letter-strips at 800 px wide, and eight
columns of long identifiers at 103.6 px. The table scrolls (`overflow-x: auto`), and a cell's floor
is a word (`overflow-wrap: break-word`, `min-width: 8ch`).

### A markdown link is a link (`#2891`)

The parse validated the target and the page drew the label as a `<span>` with a link's colour and
underline and no `href`: it said "click me" and did nothing, leaving the reader to copy the
` (https://…)` beside it by hand. The target now rides on the link's spans — every run of the
label, emphasis and inline code inside it included — and the page emits a real anchor with
`target="_blank"` and `rel="noopener noreferrer"`. Only `http`, `https` and `mailto` ever pass
`allowed_target`, which is what makes assigning `href` safe; a refused scheme still renders as
literal text. The ` (target)` tail stays, because a terminal and a pipe print words.

### A second click on the attach `+` closes its menu (`#2895`)

The document mousedown handler dismissed `#attachmenu` with `e.target !== plus`, and `#plus` holds
an `<svg>` with a `<path>` in it. A click at the centre of the button — the only place a person aims
at — delivers the mousedown with that path as the target, so the test was true, `closeAttach()` ran,
and the `click` that followed found the menu hidden and opened it again. Clicking the outer two
pixels of the button worked, which is what made it look like a hit-test bug. The test is
`!plus.contains(e.target)` now, the same container test the model and effort menus already use.

### A letter typed at a question card starts the answer (`#2920`)

The card's free-text row opens on `e`, and every other printable key fell into `_ => {}` and was
dropped. Typing `custom_region_eu` straight at the card lost the first eight characters, the `e`
opened an empty box, and `gion_eu` went into the model's tool result. Any printable non-shortcut
key now opens the row with itself as the first character and moves the cursor onto the decline row,
which is the row the typed line is drawn on. `e`, `j`, `k` and the digits stay the card's own
shortcuts, so an answer beginning with `e` is still `e` then the rest.

## [0.41.9] — 2026-12-28

A repair release with one behaviour change the API promised and never made. Sixteen issues from the
0.41.8 whole-tree audit are fixed, plus the `plugins --json` index warning that was already closed
and had not shipped. No config key moves, so the config shape does not move and this build ships
**39**.

### The secret flow is for one simple sudo, not anything on the line (`#2764`)

`rewrite_sudo` decided at the leading word and only cleared `leading` after a separator turned up,
so a command that starts with `sudo` and reaches a `$(` or a `<` later on the line was already
mutated to `sudo -S -p ''` and took the secret flow. On the retry the plaintext password sat on the
stdin of the whole `sh -c`, where the substitution read it and printed it into the tool result and
the transcript — silently, when the secret was already cached for the session. A separator, pipe,
subshell, backtick, newline or redirection outside quotes now means the command is not one simple
invocation and never gets the secret flow at all.

### Every turn is protected when the history is shorter than `protect_last_n` (`#2847`)

`protected_from` answered `history.len()` when there were fewer turns than `keep`, which reads as
"the protected slice is empty". With the default `protect_last_n = 6`, a session with two to five
turns had *zero* turns protected, so every prune pass rewrote the live turn in progress — the tool
results the model had just been handed could be stubbed, deduplicated, or have their arguments cut.

### A disabled token rail is not a budget of zero (`#2849`)

`budget_tokens == 0` switches the token rail off. Once the count ceiling (`context.max_messages`)
brought the planner in on its own, every unit was still measured against a budget of zero:
`fill_tail` broke after the second unit, the ask was dropped from the head, the history collapsed to
a single unit, and the trim was reported as `Rail::Tokens` — blaming a rail that was disabled.

### A memory over budget can still be pruned one entry at a time (`#2850`)

`Memory::mutate` enforced the ceiling on the resulting size, so a hand-edited over-budget
`MEMORY.md` answered `Outcome::Full` to every `remove` and every shortening `patch` while the total
was still over, leaving one bulk `replace` as the only way back under it. The ceiling is on growth:
a mutation that makes the file smaller is always allowed.

### A quoted letter in the command flag no longer hides the payload (`#2765`)

`shell_payload` checked `-c` on the unescaped word but sliced the payload out of the raw one from
the first non-alphabetic byte. For `bash -"c" 'rm -rf build'` that byte is the opening quote, so the
payload read `c" 'rm -rf build'`, `program_position` answered `c` and `danger()` returned `None` —
a destructive command ran with no approval card under `shell_ask = "dangerous"`.

### A snapshot listing that failed or was declined is `Unknown`, not `Absent` (`#2854`)

`before_write` read an empty `self.list` as "fresh project, the file was not there". The store is
also empty when `capture_at` declines the directory for exceeding `MAX_FILES`, and when `git log`
fails inside `list_dir` — which returned an empty `Vec` for both. Callers then drew an overwrite of
an existing file as all additions. `MAX_FILES` joins `too_broad` as a guard, and a refused listing
is reported as `None` so a store that could not be read claims nothing.

### `cron run --json` reports the outcome the state file carries (`#2833`)

The JSON record hardcoded `ok`/`failed` while `cron.json`, `cron list` and the notice raised for the
same run all carry `fired`/`fired, failed` for a `Schedule::Once` job. The outcome string is bound
once and shared by all three.

### A failed `git worktree add -b` no longer leaks the branch it created (`#2856`)

`git worktree add -b` creates the branch ref before it checks the tree out, so a failed add (or a
timeout) left `refs/heads/eclipse/flare/<run>-<nonce>/<n>` in the repository, and the guard's `Drop`
could not clean it because the worktree is pushed into its list only after the add succeeds. The
branch is deleted when the add fails — but only when this add created it, so a name that was
already taken is left alone.

### A verify recipe cannot inherit a credential-shaped variable (`#2835`)

`pass_env` copied any name a recipe listed straight out of Eclipse's own process environment, so a
project's `.eclipse/environment.json` naming `OPENAI_API_KEY` or `GITHUB_TOKEN` got the agent's own
secret into the `verify` child — the `#842` allowlist undone by one line of project config.
`childenv::recipe_may_inherit` refuses `ECLIPSE_*` and any credential-shaped name (`*_KEY`,
`*_TOKEN`, `*_SECRET`, `*_PASSWORD`, `*_PWD`), and the approval card now carries one `env:` line
naming what the commands will be given and what is refused.

### `held_root` answers with the project the run recorded (`#2836`)

A stored recipe lives in `$ECLIPSE_HOME/recipes/<hash>.json`, so `verify::recipe_project` read its
parent as `recipes` rather than `.eclipse` and answered `None` — for a deleted or an unparseable
stored recipe alike — and `held_root` fell back to the workspace, the one answer its own doc comment
forbids. A run held to a stored sub-project recipe could be cleared by a passing recipe at the
widened root. The project recorded on the budget now comes first, still bounded to the workspace.

### A non-interactive question read is bounded (`#2825`)

`TtyApprover::ask` awaited `question_line` with no deadline, so a run with stdin on an open pipe
that sent nothing hung in `read_line` for ever instead of declining after `APPROVAL_READ_TIMEOUT` —
the same hang `#2650` fixed in `decide`. The bounding both call sites need is one `bounded` helper
now, so the two cannot drift.

### An index may only name a git repository (`#2810`)

`Index::parse` required a non-empty `version.source` and checked nothing else, and `source` is what
`plugins install` hands to `parse_origin` — where any existing path becomes `Origin::Path`. A remote
index could name a directory on this machine and have it copied into the plugins directory. Only a
`git:` source is installable from an index now. And the reason nobody noticed: a `git:` clone lands
in `eclipse-fetch-<pid>-<ms>-<n>`, which `place` took for the plugin's name, so `verify` refused
every such install — an index-resolved `git:` install had never worked, and a root-level checkout
now takes its name from the manifest it carries.

### A targeted `/cmd@bot` is routed instead of dropped (`#2813`)

Telegram's `/` menu sends the targeted spelling in a group, and in a lane with two or more bots that
line vanished: the leading-address parser returned `None` for a command word, the inline-mention
scan skipped the `@bot` because the character before it is an identifier, and `select_lead`
answered `None`. `/stop@nox` never reached the command table. The target names the bot and the whole
line is the answer, because the dispatcher strips the target itself.

### A DM message sent before the secret prompt is posted is not the secret (`#2815`)

`ask_secret` puts the waiter in the map before awaiting `send_message`, so for the length of that
round trip `prompt_message` is still `0` and there is nothing in the chat to reply to. A DM accepts
any plain text as the secret, so a message sent in that window was swallowed as the password and
deleted, the person never having seen a prompt.

### A multiline string closes at the end of its quote run (`#2782`)

TOML 1.0 lets a multiline string end with one or two quote characters that are content, so
`"""a""""` is `a"` closed by three quotes — five in a row. `scan_multiline`, `bracket_depth` and
`block_tail` all closed on the *first* three, leaving a stray quote that opened a single-line string
and swallowed the `]` behind it: `depth` stayed above zero, `value_end` ran to EOF, and `place_line`
replaced the rest of the file. `quote_run` returns the index past the whole run.

### Clearing a typed scalar on an overlay is refused when the base sets it (`#2818`)

`vision`, `max_tokens` and `temperature` are typed scalars, so unlike `api_key` a clear cannot be
written as an empty string. Commenting the key out on a profile overlay did nothing —
`load_from` merges the overlay over the base, so the base value came straight back while the handler
answered HTTP 200, against `RouteWrite`'s own contract that `null` clears it. A clear the base would
undo is now a 409 naming the key and saying it must be cleared on the base config instead.

### The index warning reaches stderr on the `--json` paths (`#2812`)

`plugins index add`/`list`/`search` under `--json`, and `plugins install` when the name resolved from
an index, dropped the "an index is a pointer list, not a trust signal" line. It goes to stderr now,
so stdout stays an exact payload. Contributed by jay23606 via `#2882`.
## [0.41.8] — 2026-12-28

A repair release: the stats row sometimes read `ctx 189K tokens · no budget` — no bar, no
denominator — and turns on a pinned route compacted against nothing. No config key
moves, so the config shape does not move and this build ships **39**.

### A pinned run learns its own route's window (`#2750`)

The context window belief is held per `endpoint|model` and lives only in memory, and every probe
that filled it ran off the run path: at startup for the lane's key, on a `/model` pick, or on a pin
written from the dashboard. A session pin is a store row that outlives the process, so after a
gateway restart nothing had asked the pinned route, and every turn until something else probed read
`ctx N tokens · no budget` on the stats row and wrote `window_tokens: null` on its cost row — 2678
turn rows and 26 sessions in the live store carried it. Worse than the missing bar:
`context_window() == 0` makes `context_budget()` 0, so `compact_at` had nothing to take a share of
and a 1M-window model ran uncompacted. `run_pinned` now learns the window before the first turn,
with the pin already in scope so the probe asks the route that will actually answer. Only for a
pin, only when no window is known for the key, and only once per key — a silence is an answer too,
and the startup and pick probes now record the key they asked, so a run never re-asks what the
process already knows.

## [0.41.7] — 2026-12-28

A repair release: a GFM pipe table is a table on every surface that draws markdown, not a block of
text with pipes in it. No config key moves, so the config shape does not move and this build ships
**39**.

### A table is columns, not a paragraph with pipes (`#2746`)

`#2718` taught the parser to read a pipe table and stopped there. The parse handed each surface a
row of spans and whether it was the head, and every surface drew the row as one run of prose — so a
cell began wherever that row's own text ended, the ` │ ` floated with it, and on the dashboard the
column alignment the delimiter row asked for went into a `dataset` no CSS rule read. The parse was
right and is untouched; what was missing is that a row is **cells**. `md::table_cells_of` splits a
row back into them on the `Bar` span kind the parse put between them — never on the `│` glyph, so a
cell that contains one is still one cell — and the three surfaces draw columns from it. The
dashboard gets one `.md-table` grid per table with a single `grid-template-columns` and
`display:contents` rows, so every cell of the table is an item of one grid and its edges land on the
same x on every row, each cell carrying its column's alignment as `text-align`. The interface and
the printer pad each cell to the widest cell of its column at the width they know — the pane the
interface draws into, stdout's terminal for the printer — spending the column's alignment on the
pad, and leaving a table wider than that width exactly as the parse wrote it. A table's rows are
buffered until the table ends, because a column width belongs to the whole table.

## [0.41.6] — 2026-12-28

A one-line repair: the model and effort pickers dropped their menus down over the composer. No
config key moves, so the config shape does not move and this build ships **39**.

### The model and effort menus open upward again (`#2717` regression)

`#2717` moved the two pills back from the header to the controls row, and that row sits *above*
the composer. Their menus were still anchored to the pill's top edge (`top:calc(100% + 6px)`), so
they dropped down and covered the box being typed into. The anchor is now the pill's own bottom
edge — the rule `#cmdmenu` and `#attachmenu` already use for a control at the bottom of the
column. The pill keeps its own right edge as the menu's, and nothing else changes.

## [0.41.5] — 2026-12-28

A feature release in four parts: the markdown parser every surface draws from learned tables,
nested lists, escapes and a real emphasis pass; the dashboard's notice button opens its session
again and its model and effort pills are back on the controls row; an upgrade now asks `doctor`
about the install it just produced; and the tool-schema block finally says what it costs, with a
plugin index to install a plugin by name. No config key moves, so the config shape does not move
and this build ships **39**.

### The markdown parser, one seam for four surfaces (`#2718`, `#2719`, `#2720`, `#2721`, `#2722`, `#2723`, `#2724`, `#2725`)

GFM pipe tables are parsed: a `|` row is held one line until the `|---|---|` under it settles it, so
a stray `| a | b |` with no delimiter is still prose, and `LineKind::Table { align, head }` carries
the alignments the delimiter row asked for. Emphasis moved from a `Kind` to a `Style { strong, em }`
flag on the span, so a link's label can be bold, the ` (target)` beside it stays plain, and
`[**bold**](url)` is a bold link rather than two literal asterisks. A list item carries its depth
(`LineKind::ListItem { depth }`) with the indent drawn as a `Bar`, the way a blockquote's is. Code
spans and link targets are consumed whole before the emphasis pass, so a `*` inside either is never
a delimiter; asterisk runs are paired by a CommonMark delimiter pass with the rule of three, which
is what `***x***` and `**a *b***` were getting wrong; a backslash before ASCII punctuation is the
character and not a marker; and a fence opener whose own character appears again on the line is
that line's inline code, not a fence that never closes. The CLI and TUI draw the new kinds through
the one palette, the dashboard draws a table row, a list depth and stacked emphasis classes, and
Telegram — whose legacy `Markdown` has no table syntax at all — gets a bold head row and a bullet a
row instead of raw pipes.

### The dashboard's notice button, and where the model and effort pills live (`#2716`, `#2717`)

`notice_json` passed `link` through as the serialised enum, `{"kind":"session","id":"…"}` — the
variant's own field name — which the page read as `link.target`, got `undefined`, and fetched
`/api/sessions/undefined`. The wire now carries `target` (`Link::target()`, the value every surface
routes on) beside `kind`, and the page falls back to the variant field for an older server. And the
model and effort pills moved back from the header to the controls row, after `judged` and before the
shell: the pane hide rules hide `#statsrow`, so with the pills there they go with the pane, which
they did not while they sat up in the header.

### An upgrade now asks whether the install it left is healthy (`#2715`)

`eclipse upgrade` migrated the config and rewrote the manual and stopped there. After the swap it
now runs `doctor --json --offline` through the new binary, prints only the findings that carry a
fix (`warn` and `problem`), and raises an `upgrade:<version>:doctor` notice so someone who was not
watching the terminal sees it. Never fatal — the swap happened — and `--check` and `--dry-run` write
nothing.

### What the tool schemas cost, and a plugin index (`#2714`, `#2713`)

The tool registry is the largest thing in a fresh request — 22 tools and 29,900 bytes of schema
against 3,896 chars of system prompt on a stock install — and nothing said so. `eclipse tools list`
grows a `BYTES` column and a total in its header, `eclipse context show` prints the block's size
beside the other budgets, and `docs/TECHNICAL.md` documents the measured `defer-heavy` sets, split
into a stock list and a plugin list because a stock install does not have most of a loaded box's
heavy tools. And a **plugin index**: one JSON file at a URL naming installable plugins and their
versions, with `eclipse plugins index add|list|remove`, `eclipse plugins search`, and
`eclipse plugins install <name>[@<pin>]`; a compatibility claim this build does not satisfy refuses,
a range it cannot read is a note, and the index is a pointer list and never a trust signal.

## [0.41.4] — 2026-12-27

A repair release: opening a session that had written files took seconds, from the dashboard and
from the Android app alike, and the diff it drew for an earlier write was sometimes the wrong one.
No config key moves, so the config shape does not move and this build ships **39**.

### A session's tool rows no longer re-run a `git diff` per row on every open (`#2709`)

`GET /api/sessions/:id` re-derived each call's change on every read. For a `write_file` that meant
`Checkpoints::before_write`, which answers a question only the checkpoint store can settle — and it
answered it with a `git diff` over the whole snapshot, through an index created for that one call
and deleted after it. Nothing was ever cached, so on a project of 31,801 tracked files one
one-file diff cost 4.7 s, and a session page paid it once per stored `write_file` row: two rows
was a ten-second open.

The same derivation was also **wrong**. `before_write` diffs the snapshot against the file *as it
is now*, not as the call left it, so one later write to the same path silently rewrote the diff of
every earlier row for that path — 29 of 102 sessions in the live store write some path more than
once.

The change is a fact about the call, so it is kept when the call happens: a `tool_changes` table
holds the rows beside the verdict (`set_tool_change` / `tool_changes`), written by the runtime on
both the live and the resumed path, and read by the dashboard, `blocks_from` on resume and the
Android app. A session recorded before the table existed answers empty and the readers fall back to
the old derivation. The rule itself moved to `eclipse_core::changes`, so the runtime, the page and
the terminal compute it in one place rather than three. `Checkpoints::diff` now seeds its index
with the one path it was asked about instead of the whole tree, which makes the fallback and the
live row 0.00 s and byte-identical to what they returned before.

## [0.41.3] — 2026-12-27

A repair release with one addition: a turn that died mid-tool and a cron job that failed at 03:45
were both facts in a store nobody opens, so both were found — if at all — by going and looking.
Now a **notices** feed says so without being asked. Nothing in it is a config key, so the config shape does not move and this build ships **39**.

### A notices feed: what this install has to tell you without being asked (`#2705`)

`eclipse_core::notice` is the rule, free of the store so it is tested without one: a `Notice` is a
`severity` (`info`/`warn`/`bad`), a `source` (`cron`, `turn`, a plugin), a `title`, a `body` and a
`link` to where it points — a session, a cron job, a path. Two rules keep the feed readable.

**Deduplicated by id.** A job failing every five minutes for a day is one notice with `×288` and a
fresh timestamp, not 288 rows; an occurrence that is not newer changes nothing, so a producer
re-reading an old run cannot inflate it. **Read state is the row's** (`ack_ms`): `unread` means
*not seen yet*, whatever the severity, so a finished job counts the same as a failed one and the
badge can reach zero. Severity colours the row; it never removes it from the feed. An answered turn
is the one thing that raises nothing — one row per question asked would be one row per turn.

Producers write where the fact is already decided: the turn settle point in `run_scoped` (a
non-`answered` verdict) and the cron tick (a job's outcome). `GET /api/notices` is the feed and its
unread count, `POST /api/notices/ack` the one write (`{"id"}` or `{"all": true}`); the dashboard's
Notices dock button carries the count and its pane links to where a notice points; `eclipse
notices [--ack <id|all>] [--json]` prints the same feed; and the terminal's read-out carries
`· ⚠ N notices` with `/notices` to print the list.

## [0.41.2] — 2026-12-27

A repair release: a session recorded what each turn *did* — route, model, tokens, effort — and
nothing about whether it came out whole, so one surface had to re-derive a verdict from row shapes
and did it, outside the product, from a proxy's access log. The verdict is now written where the
run settles and read by every front. Nothing in it is a config key, so the config shape does not move and this build ships **39**.

### How a turn ended is recorded with the session, not re-derived per front (`#2701`)

`eclipse_core::verdict` is the rule, free of the store so it can be tested without one:
`TurnVerdict::of(ended, at_ms, tail, note)` turns the run's own ending plus the transcript's newest
row into one word — `answered`, `budget`, `stopped`, `interrupted` or `failed` — and the word is
enough to say what happened. A `Stop` pressed between two steps and a turn that died holding an
unanswered tool call are both `Ending::Cancelled`; only the tail tells them apart, and it is the
same shape the next turn answers with `interrupted before the tool finished`.

`sessions` gains a `last_verdict` column — a nullable JSON snapshot, the shape and the reason
`last_cost` already has, with its own migration step so an older `sessions.db` opens and reads
absent rather than broken. The run writes it once, at the one place the loop already classifies its
ending; `/api/sessions` rows carry `verdict`; the dashboard's sidebar appends the word to the model
line, `eclipse sessions list` prints it as `[interrupted]`, and the Android app draws the same word
in the same place with the sentence behind it on the long-press. An answered turn draws nothing.

## [0.41.1] — 2026-12-27

A repair release with one feature-sized fix: the session list named a model only when a session had
pinned one, and named the pin when the pin disagreed with the last run, so a row could claim a model
that never answered it and a row with no pin said nothing. Nothing in it is a config key, so the config shape does not move (**39**).

### Every session row names the model and effort its last run used (`#2697`)

`turn_routes` gains an `effort` column, recorded from the dial that actually built the request rather
than from the route's configured level. A new `session_effort` table stores the level a session
chose, so effort is per-session and survives a restart — before this it was `Dial.session.chosen`, a
process-wide in-memory cell that a pick moved for every session and that died with the process.
`Agent::resolve_session_target` resolves `pin > last recorded turn > lane pick > chain head`, so
opening a session continues on what its row showed, with `model_cleared_at_ms` keeping an explicit
clear winning over the last turn. `/api/sessions` rows carry `served.effort`, and `/api/models?session=`
and `/api/reasoning?session=` answer from the same resolved target.

Every sidebar row draws the last run's model and effort under the title: the title keeps its own
line, `.pinmodel` becomes the second grid row in the same dim monospace register, a fallback hop is
the one variant that looks different, and a session with no recorded turn says so instead of drawing
nothing.

## [0.41.0] — 2026-12-27

The last two of the six-issue context-hygiene batch, both about the rail being honest about what a
request really costs. The config shape goes to **39** — `context.cache_window_secs` and
`context.picture_tokens`.

### A warm prefix cache defers a compaction, and says so (`#2684`)

Compaction rewrites the request's prefix, so a warm server KV cache is thrown away and the whole
prefix is re-paid on the turn that compacts — the difference between a turn that answers in seconds
and one that does not. Eclipse already measured that cache every turn (`cached_tokens` against
`prompt_tokens`, persisted per session) and consulted it nowhere.

`usage::Warmth` plus `usage::verdict` turn the reading into `Cold` / `Warm { share }` / `Unknown`
against the new `[context] cache_window_secs` (300 s, `0` = the gate off, which restores today's
behaviour exactly). A provider that reports no `cached_tokens` is `Unknown`, never `Cold`, so a route
without prompt caching compacts on the rail alone; a reading older than the lifetime is `Cold`,
because the entry is gone. `context::defer_for_warmth` is the gate, and it is not a veto: it defers
only while the reclaimable middle is under a quarter of the request and the request is under a fifth
of the rail past it — the same shape as `#2582`'s `OVERFLOW_MIN_SAVING_DIVISOR`, because a warm
cache is not worth a 400. It runs only when the planner genuinely wants to drop something and only
after the prune has had its turn, and a deferral holds for the whole turn; the forced path
(`/compress` and the overflow re-plan) is never gated. The deferral is an `AgentEvent::Notice`
naming the cache share, the age and the overrun, so every surface prints it.

### A picture's price is learned per `model@host` (`#2686`)

`PICTURE_TOKENS` is 900 flat. On a local llama.cpp lane with an mmproj projector the real price can
be several times larger, so the rail planned a compaction after the provider had already refused.

Every turn reports the server's real `prompt_tokens`, so the residual over the new pictures — the
previous turn's count and the text the estimator can price itself subtracted — is their price per
`endpoint|model`, keyed exactly as `window_key` keys a window and not by model name, because the
same model behind two servers has two projectors. A sample is kept only with at least one new
picture, a positive residual (a negative one is a stale anchor, not a negative price) and a figure
inside 100..32 768, smoothed as the mean of the last four, and written to
`<state>/picture-tokens.json` so a fresh session starts calibrated — the learned map only, never a
raw residual. Cold start is still exactly 900. `eclipse context show` prints the number in force and
where it came from, and `[context] picture_tokens` pins it outright for a lane that lies.

## [0.40.0] — 2026-12-27

The second rail: a session can now be held to a ceiling on how many messages one request carries,
not only on how many estimated tokens. The config shape goes to **38** — `context.max_messages`.

### A message-count ceiling beside the token rails (`#2688`)

Every decision about whether a request fits was arithmetic over `estimate_message_tokens`, which
charges a message four tokens of framing plus `chars/4`. A session of four hundred tiny turns — a
status check, a confirmation, a one-line tool result — costs 1 600 tokens of pure overhead against
a couple of hundred of content, and many OpenAI-compatible servers cap message count whatever the
tokens say. There was no count anywhere in the decision, only `dropped.messages` as an *output* of
a plan.

`context.max_messages` (0 = off, the shipped value) is the second rail: a ceiling, not a trigger.
Over it the plan gives up whole units, oldest first, until the request is at the ceiling, and the
tail rules are untouched — a cut falls on a turn or step boundary, so a tool call is never
separated from its result, and the newest turn is never dropped at any setting. `Windows.rail`
records whether the token budget or the message ceiling fired, so the trim note and the compiled
handoff say the true one; `eclipse context show` and `context show -s` print the ceiling before it
bites.

## [0.39.0] — 2026-12-27

Three of the six context-hygiene issues: the config shape goes to **37** for the batch, and only
`context.prune` is new in it — the other three keys the batch proposed are held back with their
issues, because a key the build reads and ignores is worse than a key that is not there. Each of
the three was proven red by reverting its fix in place.

### A tool answer past the cap is spilled, and the cut text names the file (`#2685`)

A tool answer over `[tools] max_output_bytes` was cut and the rest discarded, so the model re-ran
the command with a narrower filter — a second execution and, under `shell = "ask"`, a second
approval card. The whole pre-cut text is now written to
`<state_dir>/tool-output/<session>/<fingerprint>.txt` before the cut, the cut text names that file,
and the directory is a read root so `read_file` opens it. The name is the answer's own fingerprint
(a repeat of the same call is one file), the directory caps itself at 256 files / 32 MiB, and a
spill that cannot be written leaves the plain marker and claims no path — a tool answer never fails
because a spill failed. `plan`, `cronjob_manage list` and `skill_view` are deliberately not spilled.

### Pictures are re-encoded smaller before their pixels are given up (`#2687`)

`evict_older_pictures` retired an over-budget picture to its description, and the pixels went with
them — the most expensive thing in a context to lose, because a model can re-read a file but cannot
re-see a screenshot. `reencode_older_pictures` now runs first at both byte-budget sites: the same
pictures walked down a fixed table of edges (1536/1024/768 px, JPEG q80), the newest three
sheltered while that is enough to fit. `ImagePart.mime` is re-read off the bytes the helper wrote,
the result is cached by content fingerprint so a second request does not encode it again, a
person's attachment is never re-encoded, and a host with no helper re-encodes nothing — eviction
stays the backstop underneath.

### A deterministic prune before the planner compiles the middle away (`#2683`)

Between "the history fits" and "compile the whole middle away" there was nothing, so the first turn
past the rail paid a full handoff and a rewritten request prefix, with any warm server cache going
with it. A new `prune` module reclaims first with no model call, in four passes: byte-identical
tool results back-referenced to the newest copy, an oversized
`tool_calls[].function.arguments` cut, an old tool result stubbed to its head and tail, older
picture payloads retired. Every stub names the spill file **and** the `[#N]` row, a spill that
fails leaves that result whole, the newest `protect_last_n` turns (or the newest step, in a
one-turn marathon) are never touched, two floors stop a prune that reclaims less than it changes
the request for noise, and `context.prune = false` is the behaviour before the key existed.

## [0.38.20] — 2026-12-26

A whole-tree audit batch: the `audit-0.38.19` sweep's 64 findings, fixed and closed, plus the two
issues filed while watching the batch run. Nothing here is a feature — it is 66 corrections, and
the config shape does not move (**36**). Four of them are worth a sentence of their own: the shell
no longer feeds a password to the command in front of a `sudo` (`#2621`), the model pill and the
TUI's route readout follow the session's pin rather than the lane (`#2669`, `#2655`), route health
is read-modify-written under one lock so two concurrent runs cannot skip a ladder rung (`#2637`),
and the dashboard delivers the copy verb its file cards, tool rows and pane preview never had
(`#2678`).

### A shell command before `sudo` no longer gets the password (`#2621`)

`rewrite_sudo` turned *any* command-position `sudo` into `sudo -S -p ''`, and the secret was written
to the whole `sh -c`'s stdin. So `cat && sudo id` ran `cat` first, and on the retry `cat` read the
plaintext password off stdin and printed it into the tool output and the transcript, while `sudo`
still saw EOF. A `sudo` now has to be the **first word** of the command to be rewritten; anything
after `&&`, `;`, `|`, a newline, a subshell or a shell keyword is left as typed and never reaches
the secret flow. An environment assignment before it (`FOO=1 sudo id`) still leads, because it
reads nothing from stdin.

### The readout and the picker follow the session's pin (`#2655`, `#2656`, `#2669`)

`route_infos()`, `reasoning_control()` and `pinned_route()` all answer for the in-memory lane slot;
a pin is a row in `sessions.db` and is in force only inside a run. So a TUI `/route second` left the
status line and the effort readout describing the route the person had just moved off, `/model`'s
provider picker marked the lane's provider as current, and the dashboard's `pickModel` left the
amber `.hopped` mark and the fallback tooltip on the pill after a pick. The TUI asks the store for
the session's pin (`pinned_route_infos`, `reasoning_control_for_target`), `apply_model` adopts only
in the arm where the pin landed, and the dashboard's pick goes through `setModelTarget`, which also
drops the row's `served` record the mark is re-derived from.

### Route health is one lock, and a hop's readings describe the route that answered (`#2614`, `#2615`, `#2637`)

`#2637`: the router read a route's health row, waited on the network call, and wrote the result
back — two runs sharing `sessions.db` both saw `trips = 1` and both wrote `trips = 2`, skipping a
ladder rung, and a late failure could overwrite a success that had just cleared the row. The
transition is one `SessionStore::update_route_health` call under the store's own lock, and the clock
is read at write time rather than before the request. `#2614`: an off-chain pinned route now records
its failures in the same store, so `route health` and `doctor` no longer call a dead pinned route
healthy. `#2615`: after a fallback hop, the window key, the context reading, the vision plan and the
reasoning report describe the route that *answered* — the run's router rides in a task-local and
six readers follow it.

### A copy verb on every text surface (`#2678`)

Nothing in the transcript could be copied except a fenced code block: not the delivered-file card's
preview, not a tool row's command, arguments, output or diff, not the workspace pane's preview. One
clipboard helper now serves them all — `copyText` with the plain-`http` textarea fallback, and
`copyButton` for the label rule (`copied` only when the write landed, `no clipboard` otherwise) —
published on `window` because the pane is the page's second script block. The session menu's
`copy id`, which had no fallback at all and answered `could not copy: TypeError` on a LAN origin,
goes through the same helper. The card gains `copy` between `preview` and `download` and reads the
whole file from the server; every tool row gains one labelled by what it copies (`copy output`,
`copy command`, `copy url`, `copy path`, `copy results`, `copy content`), with a clamped diff
saying so.

#### The rest, by crate

**core** — `#2616` a stall line is said on the turn that can carry it, not on one that defers;
`#2617` a pinned default-route probe honours `[context] window_tokens`; `#2618` `spec_tokens` is
refreshed once a budget exists; `#2619` every payload already written to a path counts as putting it
back, so an alternating model trips the stall and cycle guards; `#2620` a resumed `sudo` reaches the
live gate's `ask_secret`; `#2622` one process table for the whole process, not one per registry;
`#2623` the first recalled fact is clipped to the cap; `#2625` the two breaker knobs are rendered by
`route_add`/`route_update`; `#2626`–`#2628` the TOML walkers know a `"""` block, a value that runs
past its line, and a fragment that starts with `[`; `#2629` a refused secret write is never echoed;
`#2630` `Cancel::cancelled` enables its waiter before checking; `#2631` cache share rounds the way
the dashboard does; `#2632` a content-policy refusal hops instead of failing the run; `#2633` the
`debug_assert` that panicked in debug builds is gone; `#2634` the benched-route skip runs at the top
of every attempt; `#2635` a chain exhaustion benches the primary briefly; `#2636` a stated cooldown
is not capped at 60 s; `#2638` a padded allowlist entry is normalised; `#2639` a digest keeps an
attached picture's label; `#2640` `fit`'s last two steps re-render with the tight marker;
`#2657`/`#2658` the held recipe's project is recorded on the budget, so a deleted or broken recipe is
still the exam; `#2659` the transcription read is bounded rather than trusting `meta.len()`;
`#2660` Gemini and Gemma are no longer told both to batch tool calls and to make one call per step;
`#2661` a dropped context file is not reported as fully kept; `#2662` a monitor script has a
timeout; `#2663` `before_write` answers `Unknown` where the store is deliberately empty.

**web** — `#2643` route health is read on the blocking pool; `#2644` the maintenance verb scans
lockfiles there too; `#2645` `put_file` refuses a `.git` component the way `remove_path` does;
`#2647` `/status` reports the session's pinned model; `#2668` the reset-health DELETE carries
`X-Eclipse-CSRF`; `#2670` a tool result whose call is on an older page is held, not dropped;
`#2671` draining the turn queue no longer discards a draft typed during the run; `#2679` the pane's
preview no longer claims to be hiding part of a file the server gave whole.

**gateway** — `#2641` a progress block that draws nothing settles without waiting out
`PROGRESS_SETTLE`; `#2642` a stopped run hands on no leftover steer, so `/stop` stops the chat's
work; `#2646` an upgrade interval too long for an `Instant` is refused instead of panicking in the
spawned task.

**cli** — `#2649` a `shell_allowlist` refusal exits 1 without `--strict`; `#2650` the non-interactive
approval read has a deadline; `#2651` `AgentEvent::Notice` goes through `sanitize`; `#2652` a bare
relative `deliver` filename no longer fails the run; `#2653` `web passwd --user ""` is refused;
`#2654` `gateway restart` loads the environment the installed unit pins; `#2664` the terminal guard
scans code, not comments.

**docs** — `#2665`, `#2666`, `#2667`, `#2676`, `#2677`: `git` and `find` are refused allowlist
entries and are no longer offered as examples; the fs table carries all six routes including
`/api/fs/stream`; the dashboard shows every route's model; and Eclipse does have a messaging lane —
the Telegram bot — which the `platforms: none configured` line denied.

**tests** — `#2672` a skipped test says so where `--nocapture` can read it; `#2673` the goals test
asserts on the turn requests, not the judgement bodies that embedded the reply; `#2674` the
per-path lock test holds one path while taking the other two; `#2675` `docs_claims` reads the
shipped set from the changelog instead of three issue numbers.

`#2648` was **filed-and-wrong** and is closed with the reason: `eclipse run -s <id>` creating the
session is what six tests depend on. `#2624` (browser egress) stays open — its own fix is a
netguard-enforcing proxy in the browser container, not a patch to this tree.

## [0.38.19] — 2026-12-26

A repair release in three parts: `context show -s` now says what fills the window rather than only
how full it is, `shell_allowlist` refuses to load when it names an interpreter, and a route that
failed stays benched across runs instead of every run re-paying its connect timeout. The config shape goes to **36** — `provider.soft_trip_after` and `provider.cooldown_secs` are new.

### `context show -s` names the parts that fill the window (`#2610`)

The readout said *how full* the window is and nothing about *what fills it*, so a person with a
full window guessed "compact" — which does nothing for a window held by tool schemas. Three lines
now print under the existing summary, one each for the tool specs (the schemas the model is
offered), the history and the system prompt (context files, skills index, prompt blocks), with the
share each holds. The summary line is unchanged and its number is the sum of exactly those parts,
so the breakdown cannot become a second opinion about the total.

### `shell_allowlist` refuses an interpreter at load (`#2609`)

`shell_allowlist` is documented as the way to constrain `shell`, and nothing stopped the list
itself from naming an interpreter: `["python3"]` was "run arbitrary Python", because
`python3 -c '…'` has no character in `SHELL_META` and the program is on the list. A code-owned,
non-configurable table now refuses an entry whose program's *flags* are a command — interpreters
and shells, launchers, package managers, hook runners, tools whose flags run code, destructive
tools — with the reason in the refusal. Names normalise by basename, lowercased, version-suffixed
stripped, so `python3.11`, `/usr/bin/env` and `mkfs.ext4` are caught and not only the exact
spelling. `doctor` and `config check` name the entry and give a fix for an install that already
carries such a list, read out of the raw TOML because the file itself refuses to open. `git` is
still refused — for running hooks, not for being dangerous — and arguments are not inspected at
all: that is a shell parser, and `risk.rs` says why this tree does not write one.

### A route that failed stays benched across runs (`#2608`)

`router.rs` kept `next` and the hop trail in memory, per run, and the chain was rebuilt for every
run — so every run, every cron tick, every flare and every `delegate` started at the front of the
chain and paid the dead route's connect timeout again, about fourteen seconds with
`max_retries = 3`. One row per route name now lives in `sessions.db`, beside `turn_routes` (which
records *which* route served a turn; this answers the future), and the router consults it.

The policy sits in one place, `route_health.rs`: a cooling-off ladder of 1, 5 and 30 minutes by
trip count; `provider.soft_trip_after` for the transient threshold, negative meaning transient
failures never bench a route; `provider.cooldown_secs` to replace the ladder; hard and soft trips;
a per-reason TTL, so a transient blip clears in about a minute while a depleted account keeps the
long window; `Retry-After` beating the ladder, because waiting half an hour for a limit that lifts
in ninety seconds is a self-inflicted outage; and a terminal state apart from a temporary one, so
a revoked credential is not re-entered into rotation to fail again.

The failure taxonomy the tree was missing folds in here too: a 402 or a body saying the account is
out of credit is now a **billing** trip that hops to a healthy route behind it instead of failing
the run, a revoked credential is terminal, a plain wrong key (401/403) benches nothing because it
is a config error and not an outage, a content-policy refusal hops without moving the score, a
stream that already reached the caller never trips, Ctrl-C leaves the state alone, and a run with
every route benched still tries them all in chain order and still fails with the provider's real
reason.

A skipped route says so in the hop line (`cooling off (52 s left)`). `eclipse route health` prints
the table and `--reset <name>` clears one; `doctor` reports every benched route with its window,
its last error and a fix naming the reset; and the dashboard's route list shows the same state
beside the route with the same reset on the page.

## [0.38.18] — 2026-12-26

A delivery release: a file a reply hands over on its `MEDIA:` line is served wherever its lane wrote it — a rendered clip under the render root streams and downloads in the dashboard and the Android app instead of drawing a card nothing can play — and the download route's 64 MiB refusal names the streaming route, which the Android app now fetches a delivered clip from; the config shape does not move, and this build ships **35**.

### A file a reply handed over is servable wherever its lane wrote it (`#2602`)

The read roots are four fixed directories (the workspace, the attachments store, the memory
directory, the Telegram lane inbox) and the dashboard's fs read routes refuse everything else, while
render lanes write where their skills say to write — so a `MEDIA:` line naming a rendered clip was a
card the dashboard and the Android app could not play, though the Telegram lane delivered it. The
session store now records every path its stored replies delivered (`<sessions>/delivered.txt` beside
`sessions.db`), and `resolve` accepts a recorded path when `confine_read` refuses it: the marker is
the permission for that one file, not a fifth read root. The secret-file and hidden-root refusals
still run on it, the write routes stay on the workspace, and a sibling nobody delivered is still
refused.

### The download cap names the streaming route, and the phone streams (`#2603`)

`GET /api/fs/download` reads the file into memory under a 64 MiB cap, so its refusal now names
`/api/fs/stream`, which serves any size in 8 MiB `Range` chunks. The Android app's delivered-clip
fetch moved to that route — one `Range` request per chunk into `.part`, renamed at the end, with the
declared total still the contract.

## [0.38.17] — 2026-12-26

A compaction and release-hygiene release: a stored handoff is reused instead of recompiled on every
turn and says why its judgement section is missing, an oversized newest turn is cut at steps even
when older turns exist, the shipped compaction defaults are a configuration that works, and a shell
result's own exit code decides what lands under `## Blocked`; a run that only reads reports a stall
and then stops, the dashboard draws one scrollbar everywhere, and the stray `.pr-body.md` is gone —
the config shape does not move, and this build ships **35**.

### A stored handoff is reused, and a missing judgement section says why (`#2591`, `#2593`)

Every reply, tool result and run-authored note pushed into the live history now carries the `seq`
the store allocated (`append_seq`), so `span_of` reports a real `covered_from`/`covered_to` and
`Handoff::covers` matches a repeated drop range: a session that compacts twice over the same range
writes one handoff and pays one judgement call instead of one of each per model turn. When the
judgement pass leaves no section, the record now keeps the reason (`Handoff::judgement_note`: a
timeout, a provider error, the validator's sentence, or no room for the section) and the same
sentence goes on the `compaction:` journal line; `eclipse context show` names the `[provider] judge`
route the pass actually uses rather than `provider.aux`.

### An oversized newest turn is cut at steps with older turns present (`#2592`)

`plan` only cut at steps when a session had a single user message, so a second message — a steer or
any later turn — put an oversized newest turn back on turn granularity and kept it whole, letting
the request grow past the rail. A newest turn larger than the tail budget (or the rail) is now cut
inside itself by the same `step_units` rule, keeping each tool call beside its result, in both the
budget plan and the forced plan (`/compress`, overflow recovery).

### Working compaction defaults and a rail check in `doctor` (`#2594`)

`ContextPolicyConfig::default()` now carries `judge_timeout_secs = 45` (a local thinking judge
answered in ~14 s off and not inside 45 s on) and `handoff_chars = 12_000` (a 574-message drop
already projected to ~5 750 characters before the judgement section); the schema-generated starter
shows both. `eclipse doctor` reports a rail that cannot fire before the provider refuses the
request — `compact_at × window` past 0.8 of the window, or a route's `context_budget_tokens` at or
above its own window — and `eclipse context show` prints the handoff budget beside the rail.

### A shell result's exit code decides its `## Blocked` entry (`#2595`)

`compact::result_from` read only a JSON `exit_code` from the tail, so a `shell` result's own first
line (`exit code: N`) was ignored and `has_error_text` scanned its stdout: three successful `sed`
and `grep` reads quoting `error:` were listed as blocked. The stated exit status is read first and
decides the verdict; the text heuristic remains only for results that state no status.

### A run that only reads says so and stops (`#2596`)

The repetition guard never fired when every call was different. Sixty tool calls in a row that
write no file and move no plan step now earn one transcript note, a `Notice` event and a `stall:`
journal line naming the mix of calls; at a hundred and twenty the turn stops with a sentence naming
what it was doing. A successful `write_file` or `patch`, or a moved plan revision, resets the
counter, and a run whose tool set has no write tool or plan step is exempt.

### One scrollbar for every container, and no stray `.pr-body.md` (`#2597`, `#2598`)

The themed scrollbar lived on `#sessions` alone, so the transcript, plan box, code previews,
popovers and panes drew the engine default. One shared selector list now applies the same 8 px
rounded thumb, transparent track and no arrow buttons to every scroll container in both engines.
The `.pr-body.md` that the 0.38.11 release commit carried into the repository root is deleted and
ignored, and `docs/TODO.md`'s release steps say to write a PR body outside the tree.

## [0.38.16] — 2026-12-26

A one-fix release: a clip a turn hands over is capped on both axes and centred in the dashboard's
card, so a 9:16 render is no longer a player two screens tall; the config shape does not move, and
this build ships **35**.

### A delivered clip is capped to the window, not the column (`#2586`)

`fileBox()` drew a video as a `.deliver .media` child at the column's full width and only the image
branch had a height cap (`max-height:320px`), so a portrait clip arrived 1114×1980 on a 1500×980
window and pushed the whole transcript off the page — and the element's own box was the letterbox,
putting the browser's controls across a band of black. The clip now sits in a `.mediaslot` of its
own (the name, size and verbs row keeps its place under it) and the player's box is capped on both
axes — `max-height:min(52vh, 460px)`, `max-width:100%`, ratio kept, centred in the card — the height
as a share of the viewport so it follows the window on resize. Measured in Chromium against the
shipped stylesheet: portrait 1114×1980 → 259×460, landscape 1114×627 → 818×460.

## [0.38.15] — 2026-12-26

A one-fix release: a session whose whole history is one user turn — the shape of a one-prompt
agentic run — now compacts at step boundaries, and `/compress` shrinks it; a provider
context-overflow refusal is re-planned once and retried, or the turn ends with the cause and the
next move; the config shape does not move, and this build ships **35**.

### Compaction for one-prompt sessions, and one recovery from a context-overflow refusal (`#2582`)

`plan` cut the outgoing request only at user-message boundaries, so one prompt followed by a
hundred assistant and tool messages was one turn and never compacted — `/compress` was a no-op for
the same reason, and `eclipse -s <id> context show` printed "everything fits" for a session past
its rail. A one-turn history now cuts between **steps** (an assistant message with its tool
results), under the same head, tail, `protect_last_n` and `tail_budget_tokens` rules and never
splitting a call from its result. A 400 or 422 whose body names a context-window overflow is
recovered once per turn by a forced re-plan and a retry that must be at least a twentieth smaller;
a quoted limit lowers the run's planning window; a second refusal, or a plan that cannot shrink,
ends the turn with a hint naming the cause, the estimate and the next move. A configured
`provider.max_tokens` is reserved out of the window before `compact_at` takes its share, a
judgement call refused as too long retries with half the digest, and `is_retryable`/the router hop
rule are unchanged.

## [0.38.14] — 2026-12-25

A one-fix release: the dashboard's model pill now says when a fallback route, not the session's
target, answered the last turn — and names it; the config shape does not move, and this build
ships **35**.

### The model pill names the route that actually answered (`#2425`)

`turn_routes` recorded what served each turn, but no surface read it, so after a fallback hop the
dashboard's model pill kept printing the session's target: a session whose `pc1/mistral-5-nano`
lane was down read as Mistral while every turn was answered by `ollama-cloud` and billed there.
`GET /api/sessions` rows now carry `served` (the newest recorded turn: `hopped`, the answering
`route` and its configured `model`, and the target it hopped away from), and the pill prints the
answering route in amber with the target in its tooltip whenever the last turn hopped; a pick
clears the mark for the next turn.

## [0.38.13] — 2026-12-25

A design release for the dashboard: the session rail, the transcript and the panes all wear one
glass material, the chat runs edge to edge, a call card names the tool and its argument, the mark
is a crescent, and the header pills are live read-outs; the config shape does not move, and this
build ships **35**.

### A new face for the session rail
The dashboard's sidebar was redrawn in the chat column's own material: a glass brand header with
a collapse chevron, `New session` as the one accented control, an inset find box, a switch for the
archive filter, 34 px glass rows with an accent hairline on the row being read, a menu that
carries the accent glass, and a dock of glyph rows with the view counts as chips. A running
session is no longer marked with the word `running`: it carries a breathing ember in a gutter every
row reserves and a slow glint on the row's left edge, and the bar above the transcript shows the
same ember beside the lock's holder. The composer keeps its accent-to-user gradient (with a soft
bloom under it), the mic and attach controls are glyphs, the stats chips sit on glass, and the
workspace and terminal toggles share one drawn-box material.

### The chat column and the views redrawn in the same material
The rail's redesign stopped halfway: the approved layout also had the chat column and the panes in
it. The header now carries the session title and the model and effort pills (with `expand all
thinking` at the left and the workspace toggle last); the controls row keeps the run's status line,
the modes and the terminal toggle. The transcript runs the full width of the pane — one gutter of
`clamp(16px, 2.4vw, 40px)`, no centred column — with the person's turn as a right-aligned bubble in
the user colour, the model's answer unframed, and reasoning folds as quiet glass cards. A call is a
card that names the tool and the one argument it touched (`shell cargo check -p eclipse-web`,
`read_file crates/…`) with a state light at the left and the tool's own count at the right; the
face glyph and the left rule are gone, and the argument is chosen on the server (`calls::subject`)
on both the live and the replayed row. Send is a glyph in the accent square, `Stop` stays its own
quiet button. The rail gains the mockup's last details: the crescent mark redrawn (`build_logo.py`
and both SVG masters), `⌘N` and `/` chips that are real keys, the find box's `Search transcripts`
placeholder, `Archived` as the filter's label, capitalised dock rows, a shadow onto the chat and a
warm top hairline. The gateway pill's dot, the version under the wordmark, the effort pill and the
model pill are live read-outs: the dashboard's tick now re-reads `/api/status` and
`/api/reasoning`, so a lane that failed, a restart on a new build, or an effort changed from a
terminal lands on the page without a reload. The views that replace the column (`flares`, bots,
`scheduled jobs`, `mcp servers`, `problems`, background runs) share one page shape — a title with a
path chip, pill buttons, one table card, one form card — and `settings` is the same material in a
dialog. The config shape does not move, and this build ships **35**.

## [0.38.12] — 2026-12-25

A bug-fix release for the full-screen interface: `folded` is folded on the terminal as it is on the page, a `/model` pick before the first turn pins the session it was made for and repaints at once, the tracing log leaves the frame, and a committed block scrolls the rows above the live region instead of clearing it; the config shape does not move, and this build ships **35**.

### Folded means folded, and the first pick pins (`#2569`, `#2567`, `#2568`)

`[cli] reasoning_display = "folded"` drew five wrapped lines of the block under a count, and `[cli] tool_display = "folded"` still drew the whole command block under the call row, while `folded` on the page is a summary and nothing else. The terminal matches the word now: reasoning is one row — `💭 reasoning · N line(s) · ^T shows it all`, or `· thinking` while it arrives — and a call is its phrase row with the command clipped onto that same line. `full` and `^T` draw the block and the argument JSON under the row, `/reasoning clamp <n>` still previews by characters, and the settings help text and `USER.md`/`TECHNICAL.md` say so.

A `/model` (or `/route`) pick in the welcome pane minted the session id the first turn would use and then failed the pin with `no such session`, because the row was only created by the first message: the pick was lost while the composer kept the id. The row is created first now (`SessionStore::ensure_row`). And `Action::PickModel` marks the screen dirty, so the picker closes, the read-out moves and the note is drawn on Enter — with a stated window no probe answers, and the frame used to stay stale until the next keystroke.

### The log leaves the frame, and a block scrolls instead of clearing it (`#2566`, `#2570`)

Any tracing record that reached the subscriber was written to stderr, which is the terminal the frame is drawn on: a `route pick:` info line or a `warn` landed over the composer and stayed until something else repainted those rows. While the interface owns the terminal, records go to `<state>/log/tui.log` instead, and back to stderr when it exits.

Blocks inserted above the live region went through ratatui's fallback `insert_before`, which ends with `clear()` over the whole region and a cursor query — so the bottom of the screen blanked and was repainted on every committed block and every streamed tail chunk. The workspace enables ratatui's `scrolling-regions` feature, and the insert scrolls the rows above the region (`DECSTBM` + `SU`/`SD`) without touching the viewport.

## [0.38.11] — 2026-12-25

A bug-fix release for the dashboard's header and stats strip: the cache field's glyph is `↺` on every surface, the context bar is one continuous line again, and the chat column's top row now carries the rail's toggle, the gateway's dot and the workspace toggle the way the phone client does — with the run's own line sharing the row under it; the config shape does not move, and this build ships **35**.

### The cache field's glyph, the context bar and the phone client's header (`#2559`, `#2560`, `#2561`)

The cache share printed `⚡` on every surface — the dashboard chip and its tooltip, the terminal's read-out above the prompt, the status line, the `/status` and `/help` legend. It is `↺` now, on the decision recorded for `#2439`: one cell where `⚡` is two, so the read-out no longer pays a column of padding for it, and no reader takes a share for a speed. The gateway's Telegram reaction is untouched — `REACT_ACCEPTED` is still `⚡`, a different fact on a different transport.

A turn's context bar had come apart. The server's `ctx 121K/262K ██▓▓░░░░│░ 46%` is split into a text node and a span per `│` and `▓` so the tripwire can be red and the fill past it amber, and the chip holding it was a flex box with a 4 px gap — every fragment a flex item, every gap between them 4 px, the yellow and the red floating apart instead of drawing one line. The context cell carries `.ctxcell` and is an inline block now: measured in the built dashboard, 0 px between its fragments where the old rule measured 4.

The chat column's header is the phone client's arrangement. The session rail's `☰` and `expand all thinking` sit at its left, the gateway's dot and the workspace pane's toggle at its right, and the settings — `judged`, `effort`, the model pill — with the terminal's toggle stay on the controls row below. The header could not keep hiding itself when a transcript held no reasoning block, because that took the rail's own toggle off the page; `expand all thinking` is what changes state now.

### The run's line on the controls row, and a fold button that stays put (`#2563`)

The two regressions that move surfaced, repaired. The run's own line — `thinking…`, the approval wait, the steer count, every ⚑ notice — had been on a row of its own between the controls and the composer, so after the header moved it sat on the line *under* `judged effort model` instead of beside them. It is a field of the controls row now, its first child: its vertical midpoint measures the same as the effort pill, the model pill and the terminal's toggle.

And `expand all thinking` no longer disappears. It hid whenever the transcript carried no `details.reasoning`, which on a model that stores no reasoning — `deepseek-v4.1-flash` writes none — meant the control was missing for the whole session. It is `disabled` instead, and served `disabled`, so the button is in the header and says by being grey that there is nothing to expand.

## [0.38.10] — 2026-12-25

A bug-fix release for the dashboard's bottom of the page: the run's own line (`thinking…`, the approval wait, the steer count, every ⚑ notice) moves out from under the stats strip to a reserved row right above the message box, in the accent; the config shape does not move, and this build ships **35**.

### The run's line sits above the composer in a reserved accent row (`#2552`)

`#status` was the last row of the column — under the stats strip — and `#status:empty { display:none; }` took the row away whenever it had nothing to say, so the composer jumped each time a turn started, waited for an approval, or ended. The row now sits between the controls row and the message box, painted in `var(--accent)` (the palette amber the phone client paints its working line in), and holds one reserved line (`min-height:calc(1.5em + 4px)`) whether or not it has text; a longer notice wraps and grows it. The stats strip (`ctx`, `first`, `wall`, `↑ t/s`, `⚡`) keeps its place under the composer. Measured in the built dashboard: the composer's top is the same with the row empty and with `thinking…` in it.

## [0.38.9] — 2026-12-25

A bug-fix release for the dashboard's sidebar: a run in flight no longer freezes it, so `+ New session` and every session row answer a click while a reply streams; the config shape does not move, and this build ships **35**.

### A run in flight lets go of the pane instead of locking the sidebar (`#2551`)

`+ New session`, `openSession` and `loadSession` all returned early on the page's one `busy` flag, so while a reply streamed the sidebar ignored every click with no message and no spinner — the only way to another session was to stop the run first. The page follows one run at a time, but a run belongs to the gateway: `+ New session` and a click on another session now let go — the pane's stream is aborted, and a quiet reader on `GET /api/runs/:id/stream?since=<u64::MAX>` is held open, which takes no frames and exists only to be counted in `Hub::readers` so the unread grace does not stop a turn nobody is watching. The run keeps going, its row keeps the live mark, and opening that session again goes `liveRun` → `attachRun` and replays it from the log, the same way a reload does; the attach puts the quiet reader down first.

## [0.38.8] — 2026-12-24

A bug-fix release for the dashboard's transcript: the pane keeps following the run after the first long answer and from one turn to the next, instead of stopping once there is scroll-up room; the config shape does not move, and this build ships **35**.

### The pane keeps following the run after the first long answer (`#2547`)

The scroll listener read every scroll event as the reader's intent (`pinned = atBottom()`), but the browser delivers the scroll from `pin()`'s own assignment a frame or two later — by which time a status line appearing below the transcript has shrunk the log's `clientHeight` by more than `JUMP_SLACK` (24 px), so `atBottom()` read false and following was switched off at the start of the next turn. `pin()` now records the offset it set (`pinnedTop`), a scroll at that offset is the page's own and leaves `pinned` alone, and while following a layout change that moved the bottom is answered by re-pinning to the end. A scroll away from `pinnedTop` is still read as the reader's intent, so scrolling up still gives the `↓ N newer` button and clicking it or scrolling back down hands the scroll to the run again.

## [0.38.7] — 2026-12-24

A release for the dashboard's bottom of the page and the voice fixes that landed on `develop` since 0.38.6: the composer is one card with its controls inside, the controls row returns above it with `effort` as its own picker, the stats are chips under the card, and voice mode speaks one reply once through an audio worklet; the config shape does not move, and this build ships **35**.

### The dashboard's composer card, controls row, effort menu and stats strip (`#2544`)

The composer is one rounded card: the `+` attach button, the borderless textarea, the mic and `Send` all live inside it, with a soft accent focus border and a thin accent→user gradient rule under the card. The controls row returns above the composer with `☰`, `gateway`, `JUDGED` (a tinted outline instead of a dashed red box), the model pill, the workspace pane toggle and the terminal toggle. Reading the model and thinking controls as different kinds of choice, `effort` is now its own button carrying the level in force and opening its own menu with the `Reasoning` switch, the route's levels, the `default` row and the note; the model menu lists providers and models only, one menu is open at a time, and `↑`/`↓`/`Home`/`End`/`Esc`/`Tab` walk and close both menus with focus returned to the opening button. The stats (`ctx`, `first`, `wall`, `↑ t/s`, `⚡ cache`, `ago`) sit in a chip strip under the card instead of one centred text line, and the transient status lines (`thinking…`, `retaining…`, the `🧠 1 fact` notice) clear when their turn ends.

### Voice mode fixes: one voice per turn, `blob:` media, audio worklet (`#2543`)

`media-src` now allows `blob:` so `/api/speak` sentence audio actually plays (a blocked `play()` used to be silent while tests saw a resolved promise), and a play rejection names itself on the status strip. The voice turn is voiced only after the turn is done and only when no speech card already took it — the doubled first words came from two producers of one reply — and the `[[voice]]` hint tells the model the dashboard reads the reply aloud. Capture, resample and VAD moved into the audio worklet (`static/voice-worklet.js`), one `Int16Array` per utterance, so holding the mic no longer runs a ScriptProcessor on the main thread and freezes the page; the mic button clears its state on the click that turns hands-free off.

## [0.38.6] — 2026-12-24

A feature release for voice mode: the dashboard gets a mic button — hold to talk (push-to-talk) or click for hands-free, replies spoken sentence by sentence through `POST /api/speak` (`#2538`); the config shape does not move, and this build ships **35**.

### The dashboard has a voice mode: push-to-talk and hands-free (`#2538`)

The composer gains a 🎙 button. **Hold** it to talk: the page captures 16 kHz mono PCM and wraps it as WAV (the transcribe route refuses `webm/opus`), sends the clip as an audio attachment through the normal chat path, and the stored user message is shown with its transcript once it lands. **Click** it to toggle hands-free: the microphone stays open, a spoken question is sent after 600 ms of silence, and the mic reopens when the spoken reply ends. The reply is voiced sentence by sentence as it streams through `POST /api/speak` — the same `[audio] speak` route the `speak` tool uses, so no model, voice or endpoint is named in the page. A strip above the composer shows `● recording…`, `◐ thinking…`, `🔊 speaking…`: click it while speaking to interrupt, or while idle to leave voice mode and close the microphone. The user bubble strips the `[[voice]]` hint and the transcript header and shows the spoken words. Voice input needs a secure context (https or localhost); the button says so instead of failing silently. The config shape does not move, and this build ships **35**.

## [0.38.5] — 2026-12-24

A feature release for voice mode: `POST /api/speak` voices any text through the `[audio] speak` route, so a dashboard or an app can speak a reply as it streams without the `speak` tool's round-trip, approval and file; the config shape does not move, and this build ships **35**.

### Voice mode: `POST /api/speak` voices any reply

The dashboard gains `POST /api/speak` — `{"text": "…", "voice": "…"?, "format": "wav"|"mp3"?, "session": "…"?}` — answering the audio bytes with the `Content-Type` the `[audio] speak` route named (`audio/wav`, `audio/mpeg`). It resolves the route from `config.toml` on every request (`AudioRoute::speak_from`, so an edited route needs no restart) and makes the same call the `speak` tool makes (`eclipse_core::audio::speak_audio`, now returning bytes beside the route's media type; `speak_bytes` stays a thin wrapper for the tool). Empty or over-long `text` (the tool's own 16 384-character ceiling) and a format other than wav/mp3 are 400, no configured route is 503, a route that fails is 502 with its reason; the route sits behind the same login and CSRF/origin guard as every other POST. The config shape does not move, and this build ships **35**.

## [0.38.4] — 2026-12-24

A bug-fix release for long sessions of pictures: older tool pictures go out as their description once a request body passes 24 MB, and a 413 costs one retry planned against the cap the endpoint declared (`#2530`); the config shape does not move, and this build ships **35**.

### A long session of pictures no longer outgrows the request body (`#2530`)

Pictures were charged a flat 900 estimated tokens and nothing for their bytes, so a session of 39
screenshots read as 22 % of a 1 M-token window while its request was 32 MiB of base64 — and an
endpoint with a body cap answered HTTP 413, then the same 413 on every retry and every `Continue`.
The request body is now a second ceiling: past a 24 MB estimated body older tool pictures go out as
their description (`[name (mime)]` and the stored description), oldest first, the newest three kept
whole, and a picture a person attached is never rewritten. A 413 costs one retry, planned against
70 % of the cap when the answer declared one, and the refusal itself names the size sent, the cap
and what the send path did about it. The config shape does not move, and this build ships **35**.

## [0.38.3] — 2026-12-24

A bug-fix release for the dashboard: a huge session opens at its last page and reads older pages when you scroll up (`#2525`), and the flares and background sidebar buttons use the same sidebar button style as every other view (`#2526`); the config shape does not move, and this build ships **35**.

### A huge session opens at its end and pages upward (`#2525`)

Opening a session now reads its newest page (50 rows) through `GET /api/sessions/:id?limit=50`
instead of `store.load` serialising and replaying the whole transcript. `?before=<seq>&limit=N` reads
the page above it, the response keeps the same array body with an `X-Eclipse-Has-Older` header, and
the page inserts older pages above the viewport while holding the scroll offset — triggered by
scrolling near the top, clicking the `↑ load earlier messages` row, or a pane too short to fill.
Live tails (`?since=`), run frames and reattached runs keep their own rows. The store gains
`load_records_page` and `has_records_before`. The config shape does not move, and this build ships
**35**.

### The sidebar flares and background buttons use the sidebar button rule (`#2526`)

`#flares` and `#tasks` had pane styles but no button rule, so the flares tab rendered as the browser's
native grey button and had no hover/open state; they now share the `#cron, #bots` rule and its
`:hover, .on` treatment (`#tasks[hidden]` stays hidden until a background run exists). The config
shape does not move, and this build ships **35**.

## [0.38.2] — 2026-12-24

A bug-fix release for the dashboard: the live context bar and effort read-out follow the session's target (`#2517`), the composer draft and its attachments stay with the session they were typed in (`#2519`), and a message carrying attachments waits in the queue for the next turn instead of being refused (`#2521`); the config shape does not move, and this build ships **35**.

### A message with attachments waits in the queue for the next turn (`#2521`)

While a run is in flight, **Send** with attachment chips queues the whole draft (text and picture,
file, audio, path or link chips) as the next turn instead of refusing it — the steer path is
words-only and attachments cannot ride the running turn. The queued entry is drawn as
`· queued for the next turn` with its attachment names and a ✖ to take it back; the queue is per
session, persisted across a reload, and drained through the ordinary `/api/chat` path when the run
settles or the session is opened idle. The config shape does not move, and this build ships **35**.

### The composer draft and its attachments belong to the session on screen (`#2519`)

The composer's text, attachment chips and paste chips are scoped per session (`drafts` /
`enterDraft` / `adoptDraft` / `forgetDraft`): switching sessions, `+ New session`, `/new` and
deleting the open session stash the draft under the session it was typed in and load the target's,
and a sent or steered draft drops its saved copy. An attachment left behind by a refused steer in
one session (the page-global arrays were emptied only on a send) no longer rides the next session's
`Hello :)` to the model and into that session's store. The config shape does not move, and this
build ships **35**.

### The live context bar and the effort read-out follow the session's target (`#2517`)

The `stats` frame the dashboard paints during a turn carries the run's own `contextbar::Reading`
and `reasoning::InForce` (`AgentEvent::TurnStats` gained `reading` and `report`, computed on the
run's task with the session pin in scope), so a session pinned to `ollama-cloud` shows
`ctx 468K/1.0M █████░░░│░░░ 45%` and `effort high` instead of the configured chain's `ctx 468K/524K`
and `effort low`. The boot page's `{{EFFORT}}`, `GET /api/reasoning?session=` and
`POST /api/reasoning {session, level}` read and turn the session's target route's dial, control
and configured level; the page passes its session and repaints the strip when the session or its
model target changes. The config shape does not move, and this build ships **35**.

## [0.38.1] — 2026-12-23

A bug-fix release for the dashboard's model read-outs: the stats pill and the picker name the
session's target instead of the configured chain's first route; the config shape does not move, and this build ships **35**.

### The model pill and the picker read the session's target (`#2513`)

`Agent::session_target` resolves the route and model a session's next turn asks for — its pin,
else the lane's pick, else the chain head — and `GET /api/sessions` rows carry it as `target`.
The stats pill paints that instead of falling back to the configured chain's first route, so a
lane-level pick (a pick made on the blank pane or in a terminal) no longer puts the file's model
over the session; `GET /api/providers?session=` and `GET /api/models?session=` mark `current`
from the session's pin, and a route-only pin answers with the route's own model.

## [0.38.0] — 2026-12-23

Two Telegram progress-block enhancements: the block gets a dial of its own, and a block that fills
stops dropping the rows a person is reading. The config shape goes to **35** — `[gateway]
progress_display` is new.

### A dial for the progress block (`#2508`)

`[gateway] tool_display` could hide the call rows but nothing could quiet the block around them, so
even the quietest setting a file could ask for still read like a running log: the model's
commentary, the verdict under each call, the recall and retain lines and the notices all survived
`tool_display = "hidden"`, and no key of any name touched them. `[gateway] progress_display` is the
dial for the block itself, in the same three-word shape as every other display key: `full` is the
default and draws exactly what shipped before it, `quiet` keeps the call rows and drops everything
around them, and `off` draws no block at all — the typing tick and then the answer. The filter sits
in `Progress::apply`, the one place every event enters, so an arm of the block cannot forget to
read it. `config keys`, `config explain`, the settings catalogue and the dashboard's form all get
the key and its three values.

### A full progress block rolls instead of trimming (`#2509`)

The block kept itself under `PROGRESS_BUDGET_UNITS` by dropping its oldest entries and prepending
`… N earlier lines`, and every `ToolResult` inserts a verdict under its call and pushes another old
line out. On a tool-heavy turn — 194 pieces in the Basalt upgrade turn — roughly 140 lines were
dropped while the run was still going, so a row the person was reading vanished the moment a tool
finished. A full block now **rolls**: `Progress::frozen_prefix` takes the longest leading run of
pieces that fits a message, the tick freezes it into the message already on screen as its last
edit, and the rest of the turn goes into a new message sent below it, which is the only editable
one from then on. The chat reads as an append-only log. The cut stops before the earliest call
still waiting for its verdict, so a verdict keeps a row to sit under; the `… N earlier lines`
marker survives only as the clipped fallback it always was for a single entry over the budget by
itself. `docs/TECHNICAL.md` and `docs/USER.md` say so, and `a_trimmed_block_says_how_much_it_left_out`
is now the fallback's test beside the four that drive the roll.

## [0.37.19] — 2026-12-22

A bug-fix release for the dashboard on a phone: a dropped run stream reconnects to the same turn
instead of ending it, and the model pill follows the session's own pick across a reload —
the config shape does not move, and this build ships **34**.

### A dropped run stream reconnects (`#2503`)

Every frame of a run's SSE stream carries its log seq as `id:`, and a page whose socket died — a
frozen background tab, a network hand-off — asks `/api/runs/:id/stream?since=<next>` for the next
frame instead of painting `TypeError: network error` and dropping the run. A stream silent past
45 s (the server sends a keep-alive every 15 s) is closed on `visibilitychange`/`online` and
re-asked, and only a missing run (404) ends the attachment — a notice, then the transcript read
back. A message whose send died before any frame first checks whether a run started for the
session and attaches to it, or gives the words back to the composer. `attachRun` takes the same
path, so a reload that catches a live run recovers from a drop too.

### The model pill follows the session (`#2504`)

After a reload the `#model` pill read the lane default, and any routes read put it back, while the
session still answered on its own pin. The pill is painted from the open session's pin (the
sidebar row carries it) and falls back to the lane default only when the session has none.

## [0.37.18] — 2026-12-22

A bug-fix release: the dashboard's live clock survives a stalled request, and a named route's
settings are writable from the CLI — and the config shape does not move, and this build ships
**34**.

### The live clock (`#2500`)

One stalled read no longer latches the dashboard's 3 s timer. Every clock request (`/api/live`,
the session list, the transcript tail, the activity panel) carries a 10 s `AbortSignal.timeout`
deadline, the busy guard is dated so a tick older than 15 s is superseded rather than blocking
the next one, and the four reads run under `Promise.allSettled` so a slow panel does not hold
the list and tail behind it. `online` and `pageshow` join `visibilitychange` as triggers, so a
reconnected or restored tab ticks at once — a backgrounded Android Chrome tab whose fetch was
frozen across the resume no longer stays stale until a reload.

### Named route settings (`#2499`)

`eclipse config set`, `config unset` and `config explain` accept `provider.route.<name>.<key>`,
resolved through the same `route_update` the dashboard's route editor uses. The write edits
only that `[[provider.route]]` block — `[provider]` and every other route stay byte-identical —
and `max_parallel` and `group` join the route's own keys. An unknown route is refused naming
the routes the file declares; an unknown key is refused naming the keys a route reads; and a
key that belongs directly under `[provider]` (`fallback`, `aux`, `approver`, `title`, `judge`,
`delegate`, `route`) is refused there instead of being steered to `provider.<key>`.

## [0.37.17] — 2026-12-22

A bug-fix release: the gateway's reachability probe no longer loads a model behind llama-swap, and
the config shape does not move, and this build ships **34**.

### The window probe (`#2495`)

`advertised_model` sends `autoload=false` on both `/props` URLs. llama-swap refuses a model it is
not running only when `autoload` is present and not `true`/`1`; with the parameter absent it
dispatches, and a dispatch starts the model the request names and stops whatever else was resident
in the swap group. The gateway asks its route's model once a minute, so a local lane that was not
the configured default could not stay resident for a minute — the probe loaded the default and
evicted it. With the guard llama-swap answers `409` for a lane it is not running (the bare dialect
`404`), the existing non-2xx skip falls through to `/models`, which already carries
`context_length` for every lane, so the window still resolves. `docs/USER.md` says the `/healthz`
probe is a question and never a dispatch, and the new tests assert the request line the server
actually received — the count-only helper could not see a URL, which is why no probe test caught
this.

## [0.37.16] — 2026-12-21

A bug-fix release: all 43 findings of the 0.37.15 whole-tree audit, repaired across `eclipse-core`,
`eclipse-gateway`, `eclipse-web` and `eclipse-cli` — and the config shape does not move, and this build
ships **34**.

### The sight check and the window (`#2449`–`#2453`)

A known `endpoint|model` never borrows the process-wide advertised window, and
`set_advertised_window_for` no longer writes that atomic; `sight_refused` is a set keyed by
`window_key()`, so one backend's image refusal is a claim about that backend and no other (moving
route or model clears nothing); a new repeat streak drops the previous streak's pending warning;
`budget_summary` runs the sight check and files cost, route and hops like any other request; and
`route_pick` falls back to the lane route for a pin that names only a model.

### Config walkers, routes and redaction (`#2460`–`#2464`, `#2466`)

`route_in_force` and `stated_window` follow `[provider] fallback` and compare the *resolved*
route's name instead of the raw pin spelling; `mcp_spans`/`route_spans` parse through `${VAR}`
interpolation; `inline_value` quotes table keys so an odd `extra_body` key survives the save;
`api_base` is redacted in `Debug` and `to_toml_redacted`; and `fold_escape` knows the tab escape.

### The ollama probe, cassettes and reasoning (`#2465`, `#2467`, `#2468`)

`window_from_ollama_show` reads `general.architecture` instead of the first alphabetical arch key;
`asks_off` honours an off-switch map target on bool and body policies; and cassette
`request_settings` name `stream`, `send_reasoning` and `tool_images`, so a replay under another
setting is a divergence and not a hit.

### Tools, processes and the shell (`#2454`–`#2459`)

A process `wait` notice fits inside the response cap; `ProcessTable::spawn` reserves its slot under
the same lock that counts; a cached sudo secret is tried only *after* sudo asks for a password and
is never pre-fed to stdin; `words_of` splits an acronym from a following TitleCase word and a query
of only stop words matches nothing; and `.env` writing folds CR-only line endings.

### Skills, compact, cron, worktree, checkpoints and the doctor (`#2448`, `#2470`, `#2471`, `#2480`–`#2484`)

Compact fit no longer re-renders the long log marker after trimming against the tight one; the
skill-install shadow check walks nested `SKILL.md` files; `doctor`'s vision check resolves a
label-named route; cron `names_job` matches single-quoted names and a `once` job that re-arms
itself keeps its new schedule; flare branch names carry the nonce; and `restore` reports only the
directories it actually removed.

### The verification gate (`#2478`, `#2479`)

A deleted held recipe is refused instead of falling back to an ancestor or store recipe, and a
write outside the held subproject no longer loses the held recipe when `project_root` widens.

### The gateway lane (`#2469`, `#2472`–`#2474`)

The approval card's HTML is clipped inside its tags (entities and tags travel whole, an open
`<code>` is closed, the budget is reserved before the cut); the model picker marks the session pin
rather than the lane default; a Continue press no longer drains another turn's steer origin; and
`owns_bot_row` propagates a store error instead of reading it as "not mine".

### The dashboard (`#2475`, `#2476`, `#2486`–`#2488`)

An empty route string unpins instead of selecting; a concurrent config write can no longer swap an
older runtime in (rebuilds are serialised); one `notice` handler dispatches on the payload so the
status line is reachable again; the ctx stats field carries its own title; and the pinned-model tag
is a sibling of the session name, not inside it.

### Documentation and test guards (`#2485`, `#2489`–`#2491`)

`docs/TECHNICAL.md` describes the current `tool_search` ranking; the web README says a session pin
persists in `sessions.db`; the 0.37.15 changelog notes that whole-word matching drops accidental
substring matches; and `docs_claims`' `shape_steps` matches case-insensitively (which is what
caught a duplicate shape claim in the 0.37.14 section).

## [0.37.15] — 2026-12-21

A bug-fix release: `tool_search` ranks a deferred tool by the words that mean something instead of by how many query words its description happens to contain. Nothing here is a config key — the config shape does not move, and this build ships **34**.

### `tool_search` ranks by the words that mean something (`#2444`)

`ranked()` matched a query word as a **substring** anywhere in the name or description and ranked a
candidate by how many matched, with ties broken on the tool's name. A long description therefore beat
the tool the query was asking about: "cut out the background of a photo" answered `check_affected`
first — five of five on "cut", "out", "the", "of", "a" — and `pdf_text` was buried under five CVE
tools for "read a pdf and pull out the text". Substring matching also let `cut` match `executed` and
`a` match `same`.

Three changes inside `ranked()`, no new dependency and no config key. A query word is matched as a
whole word. Stop words are dropped from the query unless a tool *name* uses the word — "off" is
grammar in "turn off the lights" and the whole verb in `intent__HassTurnOff`. Within a tier a match
is weighted by inverse document frequency with a name match counting three times, so the tool named
after the question outranks one that merely mentions the words. A camelCase name is read as its
words, so `llm__GetDateTime` answers "time". The four tiers are unchanged for whole-word and
camelCase matches, but whole-word matching intentionally drops accidental substring matches — a
query of `cut` no longer matches a tool whose description merely says `executed` — rather than
moving them inside a tier.

## [0.37.14] — 2026-12-21

A bug-fix release: a window stated for one route no longer answers for every model, and the probe learns the one dialect Ollama Cloud publishes. The config shape goes to **34** — `provider.window_tokens` is new.

### A window belongs to a route, and the probe learns Ollama's `/api/show` (`#2438`, `#2439`)

A session pinned to `deepseek-v4.1-flash:1214` on route `ollama-cloud` — a model that says its
window is 1,048,576 — read `ctx 140K/328K` and compacted at 21.9 % of what it could hold, because
327,680 is `mmnuc/qwen4-35b-a3b`'s window and that route happens to be `[provider]`.
`[context] window_tokens` was one number for the whole process and short-circuited every probe, and
there was nowhere else to put it: `ProviderConfig` carried a rail and no window. So
`provider.window_tokens` states this route's own, `[context] window_tokens` keeps its old meaning
for `[provider]`'s own route and answers for nothing else, and a named route that states no window
is asked about instead of being told another model's number. A `[[provider.route]]` table and
`--route NAME` on `eclipse context show` now name the window that will answer — one box states a
327K local model and a 1M cloud model at once.

`advertised_context_window` learns the native dialect it was missing: `POST /api/show`, reading
`model_info.<arch>.context_length`. Measured against `ollama.com`, `/props`, `/props?model=` and
`/v1/props` all answer 404 and `/v1/models` carries no context figure at all, so a route pinned
there found nothing at all — the cheapest dialect that answers still wins, and `/api/show` is asked
only when the other three said nothing. The same answer's `capabilities` array is where a model
says it can see: a vision-capable endpoint model is no longer refused a picture just because
neither the route nor its profile declared one (`vision = false` in the config is a person's claim
and a server's capability list does not overrule it), recorded per model and per session pin like
the window. `eclipse context show` asks the endpoint when nothing is stated and says where the
number came from — a stated window and a published one are both "the window" and only one of them
is a promise — while `doctor` and the pre-turn plan read the same precedence.

And a cache share of `99.58%` is no longer printed as `100%`: all three surfaces rounded to whole
percent, so 497 of 1038 recorded turns on the reporting install claimed a full prefix hit they had
not had. `eclipse_core::usage::cache_share_text` is the one arithmetic now, `100%` prints only when
`cached >= prompt`, and below a full hit a share that would round up takes one decimal capped at
`99.9%`. The `⚡` field had no name on any surface — the dashboard concatenated every field after
the context cell into one text node — so each field is its own span with its own `title` now, and
`/status` prints the legend.

## [0.37.13] — 2026-12-20

A bug-fix release: a turn that spends its iteration budget answers with a summary instead of a bare count. Nothing here is a config key — the config shape does not move, and this build ships **33**.

### A turn that spends its budget answers with a summary (`#2431`)

When a box sets `[agent] max_iterations` and a turn spends it, the run used to end on
`Error::MaxIterations(budget)` — a count where the work done, the stopping point and the way to
carry on should have been, and every surface that treats an error as a dead turn (cron delivery, the
goal judge, delegation) dropped it. The loop now makes one final, **tool-less** request carrying
`BUDGET_SUMMARY_NUDGE` — a `pub const`, so a session or compaction projection recognises the row it
was stored as, with `is_scaffolding` matching `BUDGET_NUDGE_PREFIX` and a test pinning the two
together — and the reply is that summary: what was done, where it stopped, what is left. An empty
summary is retried once, a `think` span is stripped from what is delivered, and a summary call that
cannot answer at all lands on `budget_fallback`, whose sentences are built from the command registry
and name only the `/retry` and `/resume` the fronts actually serve, plus `/set agent.max_iterations
<n>`. An interrupt during that call is `Error::Cancelled`, never the fallback.

The ending is its own thing: `RunResult.ended` is `RunEnd::Completed` or `RunEnd::BudgetReached`, and
`Ending::BudgetReached` says the same to a `run_settled` hook — so cron delivery and a goal judge
deliver the summary instead of dropping the turn as dead. A `delegate` child that runs out of budget
returns its summary as a partial result: `ChildRun.partial` (a new column of `child_runs`, default
`0`, so every row written before reads as a child that finished), `failed` left false, the readout
counting `; K at its budget`, the panel's delegates section marking the row and its header, and
`GET /api/sessions/:id/children` serving the flag. On a lane with cards, the budget-exhausted reply
carries a ▶ Continue button that queues `BUDGET_CONTINUE_PROMPT` as the next turn of the same
conversation, on a fresh budget.

## [0.37.12] — 2026-12-20

A bug-fix release: the audit of `0.37.11`'s fixes, landed. Nothing here is a config key — the config shape does not move, and this build ships **33**.

### A /model pick belongs to the conversation (`#2426`)

A pick was written to the bot agent's in-memory slot, so it applied to every chat on the lane, was
inherited by the next `/new`, and died with the gateway process. The pin is now a row in
`sessions.db` (`session_pins`): `/model`, `/route` and the dashboard's picker write the *session's*
pin, a pick in a conversation with no row yet mints the row its next turn will use, a turn resolves
it ahead of the lane default, and `/new` starts unpinned on the configured default. It survives a
gateway restart because the store is the source of truth, and two conversations on one bot cannot
move each other. A pin whose route is no longer configured falls back to the configured default
with the pin's model dropped too, a notice in the reply, and a log line; a store that cannot be
read is a `warn` and a notice rather than a silent drop. A pin can be cleared — `{"model": null}`
with a session on `POST /api/model` — and the `SESSION_PIN` task-local is scoped on both arms so a
delegated child does not inherit its parent's pin.

### The record a finished turn leaves (`#2425`)

A pick, a fallback hop and the route a turn served were invisible once the turn ended. `turn_routes`
records one row per turn — the route in force, its model, `served_by` (the route that actually
answered, not always the primary), and the token counts — so "which model served session X turn N"
is a query. The hop is logged once per turn on every arm of a fallback, a `route pick:` line comes
from the one path every front shares with the session's previous pin as its "from", a compaction
names the rail that fired once per compaction, and `save_config_text` logs one line per changed key
(old → new, a secret `[changed]`, a URL through `redact_url`, a table `[changed]`) while keeping a
stamped backup per changing write. `config_changes` parses the TOML rather than diffing lines, so
an array of tables (`[[provider.route]]`) is keyed by its name and two routes no longer collide.

### A reply-language prompt block (`#2424`)

A long Qwen run drifted into Chinese and stayed there: nothing in the prompt named the answer
language. An ungated `reply-language` block now says to reply in the language of the person's latest
message, that a tool result, path or document in another language does not change it, and that a
request for a language is that language from then on. Its text and its empty gate are pinned by a
test, so it reaches every model and not only the family the drift was seen on.

### A shipped eclipse-operations skill (`#2428`)

An install shipped no knowledge of its own runtime: what `/model`, `/new` and a restart do to
state existed only in source an agent cannot read. The `eclipse-operations` skill states the
precedence (session pin > lane default > config), the persistence map, which commands write what,
the log lines worth grepping for, and a diagnostics ladder that names the `sqlite3` queries which
actually show a pin.

## [0.37.11] — 2026-12-19

A bug-fix release: four audit findings on the core, repaired. Nothing here is a config key — the config shape does not move, and this build ships **33**.

### Netguard and the IPv4-translated prefix (`#2417`)

`v6_block_reason` promised to refuse "anything that embeds an IPv4 address" and did not refuse
`::ffff:0:0:0/96` — the RFC 2765 IPv4-*translated* prefix, one of the three embedded-IPv4 forms.
`to_ipv4_mapped()` matches only `::ffff:0:0/96`, the `::/96` arm requires segment 4 to be zero, and
every remaining arm tests segment 0, so the address fell through to `_` and `blocked_reason` answered
`None`. It is refused now, and the test list carries `::ffff:0:127.0.0.1`, `::ffff:0:7f00:1` and
`::ffff:0:8.8.8.8` beside the mapped ones.

### A CR-only `.env` (`#2418`)

`str::lines` splits on `\n` and `\r\n` and never on a lone `\r`, so a CR-only `.env` was parsed as
one line: silently dropped whole when it opened with a comment, or read as a single key whose value
was two values glued together — the failure mode being "no credentials, no error". Every terminator
is folded to `\n` before the split now, so CRLF still counts once and the line numbers in an error
stay exact for all three endings. (Not `split(['\n','\r'])`: that treats a CRLF as two separators
and drifts a number per line.) A lone CR inside a quoted value is now an `unbalanced double quote`
error rather than a value handed to the caller — a raw CR must never reach a value.

### A symlinked config is written through (`#2419`)

`rename(2)` does not follow the destination's final symlink component, so a `~/.eclipse/config.toml`
symlinked into a stow tree or an encrypted volume was replaced by a regular file: the link destroyed,
the real file stale, and the secrets written in the clear beside it. The chain is resolved first and
the rename lands on the resolved path, so the link survives and the file it names is the one updated
— which is what the truncating write before it did. A rename across filesystems cannot be atomic; it
fails and leaves the link alone.

### A cgroup teardown that cannot finish says so (`#2420`)

`leave_to_reaper` retried `remove_dir` alone, and `rmdir` on a populated cgroup is always `EBUSY` —
only the kill makes it removable. So a first `cgroup.kill` write that failed (`EPERM` on a remounted
or delegated parent, `EIO`, a leaf systemd reaped under us) meant ten seconds of retries that could
not succeed and a process tree that outlived the cancelled call, with nothing said. The reaper
re-issues the kill as it retries, warns once if the write fails, and reports a leaf still standing
after its budget. A `Builder::spawn` failure no longer discards the retry either: it runs inline.

## [0.37.10] — 2026-12-18

A bug-fix release: the Telegram approval gate is drawn as a card in the shape of the progress
block's tool cards. Nothing here is a config key, so the config shape does not move, and this build
ships **33**.

### Telegram approval card (`#2413`)

The gate was a plain Markdown message — a header line, the summary as prose, the arguments as
inline code. It is now an HTML card: a bold `🔐 <tool> wants to run` title, the arguments in a
`<pre>` block (one `key: value` line per JSON field, string escapes resolved) that the client draws
with its copy-code bar, and beneath it a `<blockquote>` carrying only the summary lines neither of
those already says — a line naming the tool is the title over again and a line contained in the
arguments is the code block over again, so `execute_code` keeps its policy lines (`may call
without another card: …`, `shell: yes — …`) and a card whose summary adds nothing renders no quote
panel. Backticked words in a summary line become `<code>`, and every interpolated value is escaped
for HTML, so a command carrying `<`, `>` or `&` renders instead of muting the card to plain text.
The question card and `/new` card stay Markdown; a press still redraws with the Markdown `done`
sentence.

## [0.37.9] — 2026-12-18

A bug-fix release: three defects raised on the tracker, plus the audit findings on the fix. Nothing
here is a config key, so the config shape does not move, and this build ships **33**.

### Masked password prompts (`#2407`)

`shell` no longer fails silently when a `sudo` command needs a password: the command's failed
stderr raises a masked prompt — dots in the TUI and REPL, a password field on the dashboard, a
reply in Telegram — and the answer is fed to the retry's stdin with `sudo` rewritten to
`sudo -S -p ''` (and `-n` dropped). The secret is held in memory per session only, never in the
transcript, the session store, logs or argv; unattended runs decline with a sentence instead of
hanging, and piped or quoted `sudo` is left untouched.

### Session locks and maintenance back lines (`#2408`–`#2409`)

A finished run unlinks its `<id>.lock` on drop and stale locks are swept when a front starts or the
gateway comes up, so `doctor --fix` is no longer needed for them. Restart and upgrade messages now
carry the facts a person checks: before→after version, duration, turns affected, sessions intact,
config shape, stale locks cleared and the gateway pid; `eclipse upgrade` migrates config before
restarting and prints the same facts.

## [0.37.8] — 2026-12-18

A bug-fix release: every finding of the audit-0377 delta sweep, repaired. Nothing here is a config
key, so the config shape does not move, and this build ships **33**.

### Shell background jobs and containment (`#2382`–`#2385`)

A background job's exit is now reported only after both readers have drained its output to EOF; the
child is reaped and its process group signalled under the process-table lock, so a group id the
kernel has taken back is never signalled; `shell` with `background: true` enters the per-call
cgroup like a foreground call (`memory.max`, `pids.max`, `cgroup.kill` on kill or exit); and the
table is capped at 32 jobs, dropping the oldest finished ones first, with `list`, `status` and
`wait` bounded by `max_output_bytes`.

### Config parsing, redaction and cassettes (`#2386`–`#2387`, `#2397`–`#2398`)

An escaped triple quote inside a `"""` block no longer ends a multiline value or merges the next
array span; a JSON-escaped newline, carriage return or tab now counts as a word edge so a secret
behind one is still redacted; and a recorded cassette's settings name `tool_choice` and whether the
backend takes tools.

### Dashboard (`#2389`–`#2392`)

The question card stops its expiry clock on a failed delivery instead of overwriting the error;
`reload_runtime` reads the configured model before adopting a runtime pick, so "back to the
configured model" stays available; a cleared role list is reported as unset rather than as
`(none)`; and a message held during the `starting` window keeps its `[Pasted #N]` chips.

### Tools and cron (`#2393`–`#2396`)

`memory` `reflect`, `skill_view` and `docs check` count their heading and cut notice inside
`tools.max_output_bytes`, and `docs check`'s header counts only the rows it returns. A cron
`monitor` URL is fetched under the `fetch` netguard policy — public hosts only, no redirect, at
most 8 MiB of body — and a reading past the cap fails the check rather than being stored.

### CLI, setup and plugins (`#2399`–`#2401`)

A `verify` `start` shell that exits non-zero now tears down the group it started; `eclipse setup
--profile` validates the profile name before writing anything; and `eclipse plugins test` honours a
trusted `override = true` entry the way the registry does.

### Telegram, skill and docs (`#2388`, `#2402`, `#2403`)

A follow-up turn that re-runs an unconsumed steer is answered under the steer's own message without
re-ingesting the first turn's attachment; the orientation skill and `docs/USER.md` describe
background jobs and the `process` tool, including that `process` has no `[tools]` policy key.

## [0.37.7] — 2026-12-18

A bug-fix release: a foreground `shell` call no longer blocks a turn for the whole timeout ceiling —
it takes a per-call `timeout`, can be started as a background job managed by the new `process` tool,
and yields to a steered message; the config shape does not move, and this build ships **33**.

### Shell timeout, background jobs and steering (`#2378`)

`shell`, `script` and `execute_code` take a per-call `timeout` in whole seconds, capped by
`[tools] shell_timeout_secs`; `shell` takes `background: true`, returning a job id immediately and
handing the command to a per-registry `ProcessTable` that the new `process` tool lists, reports,
waits on or kills; `Shell::description()` names the configured ceiling; and a message steered into
a run while a foreground shell command is blocked stops the command, returns what it printed so far,
and joins the conversation at the next iteration boundary.

## [0.37.6] — 2026-12-17

A bug-fix release: a message sent to a Telegram lane mid-turn now steers the run in flight, and
the dashboard can steer a Telegram run; the config shape does not move, and this build ships **33**.

### Telegram mid-run steering (`#2374`)

The Telegram lane kept no steer queue: `lane_options` built every run with `RunOptions::default()`
and a message sent while the turn was working waited behind it as a second turn, while the
`LiveRun` row `ForeignRun::register` stored held a queue nothing drained. The turn now owns its
`Steer`, registers it per `(bot, chat)` while the model works, passes it to the run and registers
the same handle with `ForeignRun`, so `POST /api/runs/:id/steer` reaches a Telegram run too; plain
words sent in that window join the run at its next iteration boundary, a command, a photo or a
file still takes its place in the FIFO, and words left in the queue when the run returns become
the next turn.

## [0.37.5] — 2026-12-16

A bug-fix release repairing all 57 findings of the audit-0373 whole-tree sweep (`#2311`–`#2369`),
plus a per-bot Bot API root for Telegram lanes and a `/model` pick that survives an agent rebuild;
the config shape does not move, and this build ships **33**.

### Telegram Bot API root and model pick retention (`#2311`–`#2312`)

A bot may name its own `api_base` (a self-hosted `telegram-bot-api --local` server); two bots
sharing a token must share one base, and the second base is refused at lane build. A model or route
picked in the dashboard survives a settings write or `/api/routes*` rebuild, reporting a dropped
pick on stderr.

### Runtime, risk and tool answers (`#2313`–`#2323`)

`run_settled` is raced against cancellation; interrupted writes from earlier tool rounds of the
same turn are kept; cycle guards compare parsed call identity; a pinned off-chain route is the only
one a run tries while the picker still lists the chain; `glued_payload` stops reading a value flag's
attached value as `-S`/`-c`; cron/doc/skill/memory answers reserve their header and cut notice
inside `max_output_bytes`; and the browser/web-search URL redactor treats commas and parentheses as
part of an address instead of truncating a credential.

### Config and TOML scanner (`#2324`–`#2331`)

`route_update` keeps a nested sub-table's field name and merges same-field headers; block strings
opened on an array continuation line and escaped `\"""` closers no longer end a value or a block
early; string-body lines are never read as headers; `toml_set_string` escapes newlines and control
characters; and `parse_text`/`entry_from_fragment` normalise the profile the way the loader does.

### Providers, redaction and compaction (`#2332`–`#2343`)

Name capping reaches its word boundary; `RecordingProvider` forwards usage and `ReplayProvider`
compares request settings (model, temperature, cap), tolerating older cassettes; a bool reasoning
policy omits an unknown word; JSON-escaped CRLF/PEM folds are redacted whole; a tool-less profile
drops `tool_choice` from a request patch; compaction merges log lines by pair id and the verifier
treats a missing row and a non-tool result as violations; `Db::open` falls back to LIKE only when
FTS5 is genuinely absent; the compile budget doc matches the 200-character floor.

### Dashboard and loop sweeper (`#2344`–`#2348`)

Server-rendered panel headers leave the fold caret to CSS; endpoint probes read ports after a
bracketed host; an emptied flare route list reads as every declared route and empty role slots as
unset; route-test key resolution matches the listing; and the gateway sweeper sleeps between passes
so `/loop` and `/goal` turns fire on schedule.

### CLI, TUI, core operations and docs (`#2349`–`#2365`)

The update-check doc matches the release channel; a keyless `setup` clears a stale API key variable;
a missing sessions directory reads as no sessions yet; the TUI reply flush parses from the reply top
and route switches update the status endpoint; the verify gate scopes its promise to the held file;
a judge that denied every call is not reported as an escalator; teardown kills a start shell's
leftover group; the maintenance marker has a spawn grace window; the LSP reaper takes the gate;
`generate_image` loads its template before uploading; a retimed calendar cron job is re-anchored at
the edit; flare dry-run and TUI guard tests are strengthened; `TECHNICAL.md` notes the shipped write
policy and the orientation skill names `ECLIPSE_HOME`/`--config` instead of a nonexistent flag.

### Dashboard page script (`#2366`–`#2369`)

Removing an opened directory counts its rows one level below the wrapper; `clearLog` drops a queued
steer; a press during `starting` empties the box and joins a repeat press; and a failed approval
delivery stops its countdown clock before writing the error.

## [0.37.4] — 2026-12-16

A bug-fix release adding one CLI verb: the config shape does not move, and this build ships **33**.

### Plugin tools (`#2307`)

`eclipse plugins test <tool> [args]` runs one command plugin tool outside a run with the exact argv, cwd, environment and `{tool, arguments, plugin, workspace}` stdin envelope a real call sends, and prints the exit code, stdout and stderr (`--json` for a script). `doctor` and `plugins list` read only the manifest, so a driver that rejected the envelope looked healthy until a live turn failed; `Plugins::run_tool` and `command_payload` now share the real call's path, and `eclipse tool`'s no-bridge message points at the new verb.

## [0.37.3] — 2026-12-16

The whole-tree audit that followed 0.37.2 filed 57 findings (`#2247`–`#2303`), and Telegram's
`/model` picker now marks the provider and model in force (`#2246`). It is a bug-fix release:
the config shape does not move, and this build ships **33**. `#2276` was investigated and closed
not-planned: `eclipse run -s <id>` creating a session is the documented contract its tests depend
on.

### Telegram /model and runtime (`#2246`–`#2250`)

The provider row and model row of Telegram's `/model` picker carry `· current` (`#2246`); a stop
reaches a run through `on_run_start` and `on_completion_call` (`#2247`); a verify-gate retry is
answered before the turn announces LSP notes or its diagnosis, and the diagnosis rides on the retry
note (`#2248`); a run resumed after an approval deferral restores the interrupted turn's write
ledger (`#2249`); and an idempotent write inside a repeated cycle no longer resets the cycle
guards (`#2250`).

### Config, wrappers and redaction (`#2251`–`#2267`)

`xargs --max-lines` no longer swallows the program behind it (`#2251`) and an `env -S` payload that
starts with `env`'s own long flags is re-classified with `env` in front (`#2252`); route and MCP
writers keep a newline-bearing string on one escaped line (`#2258`), `value_end` reads a closing
bracket written after a block string's delimiter (`#2259`), a bracket-leading line inside a
multiline string no longer hides an MCP entry (`#2260`), `settings` renders a list holding a newline
on one line (`#2261`), and clearing a path setting is not reported as an unknown key (`#2262`).
Redaction catches JSON-escaped URL passwords and absolute paths and treats a percent escape that
spells a word byte as part of a word (`#2263`–`#2265`); a denial naming a path under an extra read
root escalates (`#2266`), and store errors are not reported as `no such session` (`#2267`).

### Compaction and tools (`#2268`–`#2271`)

Merging an older handoff keeps call/result pairing and does not restack omission notes (`#2268`),
two identical tool calls in one message keep both rows (`#2269`), and commands dropped by
`max_commands` are counted (`#2270`). `shadowed_by` finds installed skills in category folders
(`#2271`).

### Telegram and shutdown (`#2272`–`#2282`)

The full tool display stops clipping approval-card arguments at 400 characters (`#2272`), a reply to
an edited message in a forum topic stays in that topic (`#2273`), and a reply carrying only a
`MEDIA:` file is marked done (`#2274`). The dashboard server drains in-flight `/loop` and `/goal`
turns on SIGTERM (`#2275`); `tools list` and `mcp list` sanitize server-supplied text (`#2277`);
every approval menu row is clipped to the terminal width (`#2278`); a silent `systemctl` reads as
unknown rather than down or disabled (`#2279`, `#2282`); the startup panel describes a
provider-pinned context rail as such (`#2280`); and a monitored cron job whose route no longer
resolves fails alone instead of aborting the tick (`#2281`).

### Core probes and stores (`#2283`–`#2286`)

`doctor` stays offline, with the memory-bank probes moved to its online pass (`#2283`); an LSP
baseline header sanitizes its path (`#2284`); a symlinked subfolder cannot open a file outside the
ComfyUI output directory (`#2285`); and a disabled checkpoint store answers unknown even with a
snapshot on disk (`#2286`).

### Tests, dashboard and docs (`#2287`–`#2303`)

Tool-listing tests take their baseline from the registry (`#2287`), setup re-run tests stop starting
a discarded mock server (`#2288`), and the monitor test is not tied to `/bin/cat` (`#2289`).
`TECHNICAL.md`, `USER.md` and `TODO.md` match the tree on the memory default, the title role,
`call_scoped`, the 0.70 compaction rail and the deferred default (`#2290`–`#2293`, `#2301`).
The dashboard stops approval cards and timers on `clearLog` (`#2294`), measures lane age against
the paint clock (`#2295`), writes a new session id to the URL (`#2296`) and draws the fold caret
once (`#2297`). `docs_claims` requires the newest release to be this build (`#2298`), expands sweep
range headings in its duplicate check (`#2302`, with the overlapping historical headings repaired),
and the cancellation and vision tests assert their real outcomes (`#2299`, `#2300`). The 0.37.2
notes now account for `#2205` (`#2303`).

## [0.37.2] — 2026-12-16

The whole-tree audit that followed 0.37.1 filed 78 findings (`#2165`–`#2242`), and the shipped
default compaction rail moves to 70% of the window (`#2164`). Every confirmed finding is repaired
here; `#2205` was investigated and closed not-planned because `eclipse run -s <id>` creating a
session is the documented contract its tests depend on. It is a bug-fix release: the config shape goes to **33** because the shipped default of
`context.compact_at` moved from 0.85 to 0.70 (the key set itself is unchanged).

### Context rail and the runtime loop (`#2164`–`#2172`)

`context.compact_at` now defaults to 0.70 and `doctor` suggests the default share (`#2164`);
`context_window()` states the `[context] window_tokens` precedence its comments describe
(`#2171`) and the roles table and `gen_ai.request.model` go through the chosen route
(`#2172`). A turn's hook verdicts and malformed-call guard are read for the whole batch before
the first `tool` row is written (`#2165`), a deferred call waits for approval before a loop stop
can fire (`#2166`), overflow retrimming is charged the request's non-history cost and
re-measured (`#2167`), guard warnings are marked told only when stored (`#2168`), a single-call
streak is not a two-call cycle (`#2169`), and `*turns` is kept fresh on `?` exits (`#2170`).

### Tools, config and redaction (`#2173`–`#2189`)

The wrapper walk treats `xargs -e`/`--eof`/`--replace` and `env --block-signal`/`--default-signal`/
`--ignore-signal` as booleans (`#2173`, `#2174`); named session search lists every row read
(`#2175`); plan rendering budgets its header and revision line (`#2176`); `web_search` redacts
its configured URL (`#2177`); the browser endpoint keeps a query string (`#2178`);
`mcp_set_disabled` stays out of `[mcp.policies]` (`#2179`), config edits parse interpolated
entries (`#2180`), line walkers skip multiline strings (`#2181`), literal strings keep a trailing
backslash (`#2182`) and `extra_body` renders inline (`#2183`). Token counts saturate (`#2184`),
an unreadable `setup.json` is not overwritten (`#2185`), a secret readback mismatch never prints
the value (`#2186`), a streamed truncated reply retries only with `retry_after_send` (`#2187`),
and redaction catches escapes before `Authorization` and JSON-escaped slashes (`#2188`, `#2189`).

### Sessions, compaction, skills and the CLI (`#2190`–`#2215`)

Reasoning defaults normalize before comparison (`#2190`), recordings refuse a patch they cannot
store (`#2191`), store errors are not "no such session" (`#2192`), compaction keeps tool-result
pictures (`#2193`) and drops log rows whole with a count (`#2194`), installs keep their nested
subdirectory (`#2195`), plugin verify checks the directory name (`#2196`) and skill placement
refuses a shadowing name (`#2197`). Telegram acknowledges a provider press before awaiting its
list (`#2198`) and both Routes arms keep the slot guard (`#2199`); the dashboard leaks no cancel
row (`#2200`), reports an overlay key (`#2201`), refreshes the checkpoint store (`#2202`), moves
store work off the async worker (`#2203`) and binds before starting pollers (`#2204`). CLI
names are sanitized in approvals and event output (`#2206`, `#2207`), echo-off failure warns
(`#2208`), the post-fetch lock honours `--wait-for-idle` (`#2209`), and `--json` prints `[]` when
nothing updates (`#2210`, `#2211`). The TUI fold key includes the whole face (`#2212`), cards
clear the stale menu (`#2213`), `app.rs` links a real item (`#2214`) and the tool diff doc names
both sources (`#2215`).

### Verification, checkpoints, LSP and the rest (`#2216`–`#2242`)

The verify gate holds identical recipes at another path (`#2216`), judges a recipe under a held
ancestor by `holds_recipe_at` (`#2217`) and names the held recipe in retries (`#2218`). LSP
baselines carry a digest (`#2219`) and budget header/fence/trailer (`#2220`); ComfyUI joins
endpoint paths without corrupting a query (`#2221`), validates optional inputs and empty COMBOs
(`#2222`); `speak` accepts an Ogg Opus reply (`#2223`). Checkpoints match trailing-star excludes
(`#2224`) and defer prune/sweep until a rollback checked out (`#2225`); route/gateway tests stop
using a released port (`#2226`, `#2227`); `docs_claims` fails malformed headings (`#2237`,
`#2238`) and the goal-judge test asserts the prompt is absent (`#2239`); the dashboard fixes
panel stop feedback, card folding, placeholder collapse, steer paste restore, cross-session
submit, late retain and failed-listing removal (`#2230`–`#2236`); and `USER.md`/`TECHNICAL.md`
match the tree on history, probes, tool counts, shipped policies and the default rail (`#2228`,
`#2229`, `#2240`–`#2242`).

## [0.37.1] — 2026-12-15

The whole-tree audit that followed 0.37.0 filed 112 findings, and every one of them is repaired
here: the runtime guard and rail accounting, the dashboard's page script and run lifecycle, the
Telegram gateway's card and turn paths, the config family, the tools and the skill store, the
verification gate, the CLI/TUI surfaces and the prose that describes them. It is a bug-fix release:
the config shape does not move, and this build ships **32**.

### Audit-0370: every finding repaired (`#2049`–`#2160`)

The runtime's cycle guard, rail re-check and cancellation path follow their own promises
(`#2060`, `#2061`, `#2106`–`#2111`); the dashboard no longer repeats copied paths, retries a
failed root list in a loop, drops a queued steer or hijacks a pane, and replay draws words before
tool calls (`#2062`–`#2064`, `#2142`–`#2152`); the Telegram gateway keeps markdown after a
deleted quote, stops stale cards overwriting a slot, corrects an `allowed` card when the run
stopped waiting, and does not spend a turn on a sticker (`#2136`–`#2141`); config redacts URL
fragments and `*-key` headers, parses interpolations in `parse_text` and inserts a new key above
sub-table headers (`#2051`–`#2054`, `#2093`–`#2095`); tools cap responses, validate UTF-8 on paged
reads, prove a directory inside the workspace before creating it, and show a refused `script` call
as malformed (`#2049`, `#2118`–`#2129`); the risk walk reads quoted and attached flag values and
redaction catches percent-encoded and next-line assignments (`#2055`–`#2059`, `#2100`, `#2105`);
the verify gate names the held recipe, and skills, LSP, MCP, compact, sandbox, setup and the
CLI/TUI tests follow the contracts their comments state (`#2055`, `#2090`–`#2141`, `#2153`–`#2160`).
Every fix carries a sentence-named test where a seam exists and the prose in `docs/USER.md` and
`docs/TECHNICAL.md` was corrected to match.

## [0.37.0] — 2026-12-15

The whole-tree audit that followed 0.36.0 filed 133 findings, and every one of them is repaired
here — the security surface first, then the config family, the runtime and session loop, the
gateway and dashboard, the tools, the verification gate and the shipped prose that described them.
No config key moves: the config shape does not move, and this build ships **32**.

### Security: credentials, the risk walk, tool images and memory (`#1913`–`#1917`)

ComfyUI's error sentences print the route address with credentials removed (`#1913`); `env
VAR=value` before a wrapper no longer ends the wrapper walk, and bundled or post-operand flags no
longer escape the risk tables (`#1914`, `#1915`); a tool-returned picture goes through the sight
plan so an image the model cannot see never reaches the store (`#1916`); the memory taint check
reads `old_string`/`new_string` (`#1917`).

### Config, redaction and the other critical findings (`#1918`–`#1945`)

An empty `Option<PathBuf>` setting is unset, not `~/.eclipse` (`#1926`); config debug printouts
scrub tokens and URL credentials (`#1927`); an empty overlay array clears base named entries
(`#1928`); the musical `key` prints while `authorization` headers are redacted (`#1929`); route
sub-tables stay inside their block (`#1930`); `tool_images` survives read-back (`#1931`); a newer
`config_version` is refused (`#1932`); an overlay write works before a base file exists (`#1918`);
every `UNLIMITED` synonym stores as `unlimited` (`#1989`). Redaction sees `%XX` name edges and a
folded gap after `Bearer` (`#1940`, `#1941`); mid-word escapes hide no program and a wrapper before
`chroot` hides no command (`#1942`, `#1943`); a non-SSE reply body is capped and a send retry loop is
not doubled (`#1938`, `#1939`); the window probe asks the route that will answer (`#1944`); resumed
dispatch and the compaction judge race cancel (`#1945`); `is_lost` reads an outage as not gone
(`#1924`); a corrupt `maintenance.pending` clears itself (`#1937`); an overlay `[]` loads as unset
(`#1962`); `parse_text` runs the loader's validation (`#2040`).

### Runtime, streams, session locks and the resume path (`#1946`–`#1965`)

A write replayed on resume reaches the run's ledger and language-server attachment (`#1946`);
approver wrappers forward a standing allowance (`#1947`); the `flock` helper is `unix`-only
(`#1948`); empty `data:` lines count at the stream ceiling (`#1949`); an over-rail request is
planned again against its real cost (`#2004`); native-image and describe fallbacks get separate
retries (`#2005`); the poll warning is keyed per write epoch (`#2006`); the cancel-reach test
isolates `HOME` (`#1958`); CI reads contents only (`#1965`).

### CLI, TUI, web app and the gateway (`#1966`–`#1989`)

Cron, verify, bang and release texts match the commands the build has (`#1966`, `#1976`, `#2037`,
`#2038`); the failure summary counts jobs (`#1967`); stderr diagnostics use stderr (`#1968`,
`#1969`); the TUI clears a timed-out card and notes a late key (`#1921`), moves store reads off the
worker (`#1971`) and keeps picker/readout/header cells inside the pane (`#1972`–`#1975`). The
dashboard proves an MCP edit before saving and reloads after (`#1961`), clears role lists under an
overlay with `[]` (`#1962`), answers with the newest live hub (`#1963`), refuses `.git` paths
(`#1964`, `#2035`), moves disk work off the async worker (`#2032`), counts link/path budgets
(`#2033`) and takes the chat slot before storing files (`#2034`). The Telegram gateway redacts the
bot token in download errors (`#1959`), orders one chat's turns through a FIFO (`#1960`), waits for
turns at shutdown (`#2028`), keeps a refused `Back` card's slot (`#2029`), marks a turn failed when
its answer did not send (`#2030`), clips an empty-block call header (`#2031`), prunes sessions
without a provider (`#2026`) and probes the live config every tick (`#2027`). Audio and attachment
bounds are fixed (`#1984`–`#1986`), checkpoint temp sweeps run (`#1987`), compaction keeps the
judgement (`#1925`), hanging and silently-passing tests are fixed (`#1977`–`#1983`), the global
`AGENTS.md` is editable (`#1933`), cron block matching reads the assigned name (`#1934`), a
formatter that deletes or empties a file fails (`#1935`), a deleted file drops its baseline
(`#1936`), compact overflow keeps the surviving pair (`#1988`), a FIFO row is refused (`#1990`), a
started `Once` job has no next due (`#1991`) and leading `..` normalises (`#1992`).

### Tools, verification and worktrees (`#1990`–`#2021`)

Browser failures print the redacted address (`#1950`), the navigate schema names only accepted
schemes (`#2012`) and the web-research skill says when the browser tools exist (`#2042`);
generation refuses a newline path before a render (`#1952`), lands files under the edit lock
(`#1953`), validates all video frames before upload (`#2016`) and keeps the alias in a skill
patch's approval card (`#1955`); skill patches re-indent to the file (`#1954`) and the size limit
is checked before write (`#2018`); `explain()` names `provider.max_tokens` (`#2000`), an oversized
tool-call fragment is not delivered (`#2001`), the header-wait timeout obeys `retry_after_send`
(`#2002`), reasoning `effort` omits an absent field (`#2003`), truncation keeps its marker inside
the cap (`#2009`), paged reads measure long lines without buffering (`#2010`), fetch copies bounded
chunks (`#2011`) and plan/cron/skill outputs are capped (`#2014`). The edit card names its
arguments (`#1951`), a wrong `language` type is refused (`#2015`), plan merges are locked per
session (`#2017`) and `docs`/`skill_search` are composable (`#2013`). `verify` carries a failing
syntax check past cleanup (`#1956`), a mid-run recipe rewrite costs a retry (`#1957`), a held
recipe deleted with nothing to spend reads as a deletion (`#2019`) and docs describe `serve`
truthfully (`#2043`).

### Tests and shipped prose (`#2022`–`#2045`)

Tests state their skips, drop over-constrained claims, measure from the real event and pass a real
`Arc` (`#2022`–`#2025`); the doctor warns once (`#1993`); flares refuse a zero cap and an
unconfigured worker (`#1994`, `#1995`); a dead language server answers at once (`#1996`); markdown
parses titled links and shares span tables (`#1997`); paste chips do not expand twice (`#1998`);
present says `done` (`#1999`); setup-record writes are locked (`#2007`); an unreadable skill file
is an error (`#2008`); worktrees pre-flight a non-directory and kill the process group at the
deadline (`#2020`, `#2021`); the orientation skill stops claiming the filesystem is hidden
(`#2036`); attachment docs match the store (`#2039`); hook docs state the chain order (`#2041`);
`docs/TECHNICAL.md` names 0.37.0 and every module (`#2044`); and the recent-releases table starts at
this release (`#2045`).

## [0.36.0] — 2026-12-14

Two reference modes on the lanes 0.35.17 built — `generate_image` edits a picture instead of drawing
one, and `generate_video` keeps a subject's identity from a reference frame — plus the verb that
says where the graph behind either one comes from. No config key moves: the config shape does not move, and this build ships **32**.

### The image edit lane (`#1868`)

`generate_image` takes an optional `image`: a picture inside the workspace or an attachment the
install can read, PNG, JPEG or WebP. With it the prompt is an instruction — *replace the red mug
with a glass of orange juice, keep everything else* — and the lane renders the `-edit` stem beside
the configured model, which ships inside the binary as `qwen-image-2.1-edit.json`. The graph is the
proven Qwen-Image 2.1 edit recipe: the source goes through `LoadImage` into
`TextEncodeQwenImage21`'s `images.image_1`, reference tokens ride the text encoder, and the sampler
starts from the encoder's third output — the source's own latent grid — at denoise 1.0. That last
number is the whole point: at 0.45 the output is a different picture that merely shares a palette
(correlation with the source 0.076), while 1.0 edits the one you handed it (0.945).

The canvas follows the source and never an aspect bucket: `reference_grid` sizes it to the source's
aspect at about a megapixel, snapped to 32, which is the rule the encoder itself applies. Asking for
`aspect` and `image` together is refused by name, because a bucket would centre-crop the composition
(measured: a quarter of a 3:4 photo); naming an edit template without an `image` is refused too. The
source's pixel size is read from its header by `image_dims` (PNG, JPEG, WebP) **before** the upload,
so a file that is not a picture costs no transfer and no GPU minute, and an edit whose canvas cannot
be read is refused rather than guessed. Without `image`, the call is byte-identical to 0.35.17.

### The video reference mode (`#1869`)

`generate_video` takes an optional `ref_image`, and it is a different mode rather than an edit of
the frames: reference-to-video conditions identity, not motion. The lane renders the `ref2v` stem
(`minimax-h3-ref2v.json`, compiled in) whose diffusion model is the existing
`[generation.video] unet_ref2v` key — the surface was there and dead, now filled — onto
`MiniMaxH3ReferenceToVideo` with `ref_images.ref_image_0`, so the reference tokens ride every
sampling step. Everything else is the variant family the other three modes use: the turbo LoRA at
four steps, the chunked low-VRAM chain, the learned two-pass upscale with one 0.2-denoise refine.
`ref_image` with `image` or `last_image` is still refused — that refusal was already right, only its
reason changed from "this build cannot" to "pass one". The prompt names the picture as
`<Picture 1>`; the tool description says so.

### The graphs are files, and now you can see it (`#1909`)

`eclipse generation templates` resolves every lane the way `Template::load` will and prints what it
finds: the template directory, then each graph marked `file` when a file of that name is there and
`built in` when the copy compiled into the binary is what would run, then the stem each lane is
configured to use. `--export` writes the shipped graphs out — `--dir` somewhere else — creating the
lane directories; a file already there is kept unless `--force`, because the file may be the graph
being edited. `builtin_templates()` becomes the single list the `model` enum, the report and the
export read, and `Template::models_in` gains the image lane's shipped graphs, which it was missing:
on a fresh install the enum named neither the default nor the edit.

## [0.35.17] — 2026-12-14

The generation epic: Eclipse draws pictures, renders clips and writes songs on a local ComfyUI, and
hands the cards back to whatever else lives on them. The four lanes landed as four steps, ending at
shape **32** — 29 for `[generation]` and `[generation.image]`, 30 for the hook pair, 31 for video and
32 for music — and a file that never names `[generation]` gains none of it. An audit of the epic
(five read-only passes over the new code) found real defects, fixed here rather than left for a
release to discover, and two Telegram ordering bugs are on top.

### The generation foundation (`#1850`)

The generation foundation (`#1850`): a `[generation]` section, a ComfyUI client that submits a
template graph and collects the artifact, and the `generate_image` tool. Video and music (`#1851`,
`#1852`) and the GPU hand-off (`#1853`) build on it and ship in the same release.
the config shape goes to **29**: `[generation]` and its `[generation.image]` table ship sixteen
keys — the route, the cloud gate, the artifact ceiling, the template and output directories, and the
image lane's knobs — and every one of them is off or inert by default, so a file that never mentions
the section gains no behaviour and no tool.

#### A graph is a template file, not Rust (`#1850`)

`[generation] comfyui` names a route whose `base_url` is a ComfyUI root; an unknown name is refused
**at load**, and a non-local endpoint needs `[generation] allow_cloud = true` first — the rule
`[audio]` and `[vision]` already keep. The workflow a model runs lives in
`<template_dir>/<lane>/<model>.json` in ComfyUI's API format: `{{name}}` placeholders for the
prompt, seed, canvas, model filenames and sampler knobs, and a `_meta` block declaring the slots,
the buckets and an optional upscale tail. The shipped `image/qwen-image-2.1.json` is embedded in the
binary and used whenever the template directory has no file of that name. Adding a model is
dropping a file and changing `model`; `generate_image`'s `model` enum is the stems in that
directory, and the Rust holds no node structure of any model.

`Template::fill` fails, naming the file and the slot, on a missing template, a document with no
`_meta` or no save node, and any `{{placeholder}}` left after substitution — all before a single
HTTP call. `Renderer::render_image` then fetches `/object_info` and refuses a graph the server
cannot run (unknown class, missing required input, a value outside a COMBO list), naming node and
input, so a typo no longer costs an evict-queue-interrupt cycle (`#1852` explains that cost).
`POST /prompt` carries ComfyUI's own refusal body verbatim; the `/history` poll treats a failed
request as transient, checks `/queue` after repeated misses so a restarted server is a named
failure rather than a hang, and on the deadline interrupts and dequeues the job. One process-wide
lock means one render at a time for every lane, and `RenderHook` is the before/after seam the GPU
hand-off plugs into instead of client code.

Output is collected from the host-side `output_dir` when the operator named one (a `stat`, a stale
guard and a copy) and otherwise from `GET /view`; the `max_bytes` ceiling applies to both, because a
host copy that skipped it would make the ceiling advisory. A `filename` or `subfolder` ComfyUI
returns is hostile input — one leaf name, and the resolved path must stay inside `output_dir`.

`generate_image` is registered only when the route is named — an empty key adds no tool and `doctor`
says nothing — and sits under `[tools] write_file` because it writes, which is the `#780` rule.
`path` is confined the way `speak` confines it and an existing file is never overwritten; the
default name carries a prompt slug and a short id, so two renders in one session do not collide. The
result names the file, the size, the prompt id and the `MEDIA:` line, and never inlines the bytes —
a 4K PNG is 10+ MiB, and a model that wants to look can `view_image` what it drew.

`[generation]`'s keys are in the settings catalogue (`generation.image` itself is a structure, its
scalars are settings one level down), each with an `ABOUT` row, and `[generation.image]
aspect_buckets` stays config-file-only because it is a map. `eclipse setup` asks for the ComfyUI URL
after the audio questions and probes `/system_stats`; `doctor` checks the route shape, the cloud
gate, the ceiling, `output_dir`, the template file and every bucket spelling.

### The video lane (`#1851`)

The video lane (`#1851`): `generate_video` renders a MiniMax H3 clip — joint audio and video — on
the same local ComfyUI, from the same client, behind the same one-render-at-a-time lock.
the config shape goes to **31**: `[generation.video]` ships twelve keys and `enabled = false`, so
an install that never asked for video registers nothing and gains no tool that can hold the cards
for an hour.

#### The lane, and why it is a switch

Every other generation lane is opt-in through the route it names. Video needs a switch on top:
`enabled = false` means no tool at all, because a clip is the longest job on the box (a 15 s
two-pass render runs into hours) and the failure mode of shipping it by default is a tool that
quietly occupies the cards a resident model needs.

**The graph is a file, three of them.** `minimax-h3` (text-to-video), `-i2v` (first frame) and
`-firstlast` (motion between two frames) are extracted from the verified plugin graph and compiled
in, so a fresh install renders without copying anything. Three near-identical files is the honest
arrangement: the modes differ by wiring — a `LoadImage` node and a conditioning input — and a
static graph cannot drop a node, while an empty filename is not an absent one. The turbo LoRA, the
author's chunked low-VRAM chain and the learned two-pass upscale are **template** wiring, not
settings: no config key turns them on, and the measured recipe is what ships.

**The arithmetic is the model's.** `frames` snaps the asked duration to H3's `17n + 5` (1 s at
24 fps is 22 frames, not 24) rather than refusing arithmetic the caller cannot see, and the
duration range is checked before anything is staged, evicted or dialled — the lesson from the music
plugin's unbounded duration holding a shared card until the timeout expired.

**The lane's deadline is its own.** `wait_for` takes it explicitly: 5400 s measured against the
image lane's minutes, and an expiry says the clip was still rendering rather than that it failed.
A `SaveVideo` output is collected by shape rather than by the picture lane's `images` key, and
conditioning frames are staged through `POST /upload/image` with a name Eclipse chooses.

Reference-to-video (`ref_image`) is refused by name: it needs a `<model>-ref2v` template with the
ref2va checkpoint and the reference conditioning node, and this build ships none. The refusal names
the file to drop in, which is the `#1850` template contract doing its job instead of rendering with
the wrong weights and calling it the same thing.

### The music lane (`#1852`)

The music lane (`#1852`): `generate_music` writes and renders a full song — vocals and
instrumental — with YuE 2 3B on the same local ComfyUI, from the same client and behind the same
one-render-at-a-time lock as pictures and clips. the config shape goes to **32**: `[generation.music]`
ships fifteen keys and `enabled = false`, so an install that never asked for music registers nothing.

#### One template, a saver per format

`music/yue2.json` is the graph, compiled in like the video lane's three: eleven nodes, the ABC
planner and the music node sharing one seed and one style. What is new in the engine is
`_meta.savers`: a map of `format` → the `Save…` node that writes it (`SaveAudio` for FLAC,
`SaveAudioMP3` / `SaveAudioOpus` with their own `quality` COMBO). The lane swaps the node by id and
builds nothing itself, so a music model with a different saver is a template edit, not a commit, and
a format the template does not offer is refused with the list it does.

#### Everything numeric is refused before the GPU moves

BPM 30..300, `duration_s` up to the smaller of 300 and `duration_cap_s`, `steps` 4..64, a key that
matches `E major` / `C# minor`, a language code the shipped list has, and a `quality` the mp3/opus
node lists. All of them are checked in the tool before any HTTP call, because the alternative is a
refusal from ComfyUI after the resident model was already evicted for the render.

#### The starter stopped writing multi-line strings

`default_tags` and `default_lyrics` are the first settings this build ships with a newline in them,
and `toml`'s own writer spells those as a `"""` block — whose `[Chorus]` line every reader that walks
a config file by lines (the migration's key map, the shape fixture, `config keys`) reads as a table
header. The starter now writes such strings escaped on one line, which is what makes the new shape
list parseable at all.

### The GPU hand-off (`#1853`)

The GPU hand-off (`#1853`): `[generation.gpu]` is a `pre_render`/`post_render` argv pair that frees
the cards before a render and hands them back after it, so the image lane runs on a box whose
render cards are also home to a resident model — and so an unattended run can render at all.
the config shape goes to **30**: `[generation.gpu]` ships `pre_render = []`, `post_render = []` and
`timeout_secs = 300`, and both commands empty is the off state, so an install with no shared card
gains no behaviour.

#### The hand-off is a command pair, not a GPU driver (`#1853`)

The thing sharing the cards is a container on one box, an API on another, a unit on a third; an argv
pair is the honest abstraction, and the live box points it at the `pool_llm.py evict|handback` script
it already has. **argv, never a shell**: no interpolation surprise, and the hook runs in its own
process group so `timeout_secs` kills the group — a wrapper that backgrounds a worker cannot leave
it running past the deadline (the `#1800` lesson). The pair runs inside the client's existing seam,
between validation and submit, so the one-render-at-a-time lock covers a hand-off too and no second
lock was added.

A failing `pre_render` aborts the render before `/prompt` — the cards are not free, and starting
anyway is the OOM — with the command and its stderr in the sentence. A failing `post_render` is a
warning on the finished render instead: the artifact is written, the tool result says nothing was
handed back, and the next run is told the cards may still be held. `doctor` resolves each hook's
program the way the kernel would and warns when it cannot be found or executed, because a hand-off
that silently does nothing is the failure the Hermes install shipped for weeks.

### The generation surfaces (`#1854`)

The generation surfaces (`#1854`): every key in `[generation]`, `[generation.image]` and
`[generation.gpu]` now has a row in the settings catalogue, so it appears in `config keys`,
`config set`, `config explain`, the TUI's `/settings` and the dashboard's settings page like every
other setting.
the config shape does not move, and this build ships **30**: no key is added, renamed or removed,
so nothing here needs a migration.

#### A table of settings is walked one level (`#1854`)

The catalogue derives itself from `Config`, and it stopped at `section.key` — so `generation.image`
and `generation.gpu`, being tables, were *structures* and none of their scalars could be set. They
are tables **of settings**: the walk now descends one level, which gives
`generation.image.model`, `generation.gpu.pre_render` and the rest a row, a description, a default
and a working `config set` (`generation.gpu.pre_render '["python3", "hook.py"]'` round-trips as a
list). Anything two levels down — the bucket map, a hook's own options — stays out, and
`provider.route`'s array of tables is skipped exactly as before.

The one thing that had to move with it was the "did you mean" advice: with a nested `model` in the
catalogue, `config set web.model` had two candidates and picked the wrong one. The shallowest path
wins, so the suggestion is still `provider.model`.

### The audit pass, and `/resume` behind it (`#1865`)

An audit pass over the generation epic (`#1850`–`#1854`) found real defects, fixed here rather than
left for a release to discover. The two that would have bitten a user: a `[generation.gpu]` table
that set the hook pair but not `timeout_secs` loaded as zero and was then refused by `validate`, so
the file stopped loading entirely; and `String::truncate(600)` on a song's style string panicked
mid-render whenever a multi-byte character sat on the boundary — every language the music lane
accepts puts one there.

Also fixed: the artifact is collected from the node the template named (the `@save` marker was
written and then stripped unread, so a preview node with a lower id won); a slot value is
substituted literally, once, so a prompt containing `{{…}}` can no longer pull another slot's value
into itself; an oversized first frame is refused from `metadata` before it is read; a symlink in
the output directory is not an artifact; a failed hand-back is reported even when the render failed;
the migrator walks nested `generation.*` paths instead of looking up `image.model` as a key name;
`config set` refuses a `[generation.*]` value the loader would reject; every optional argument is
type-checked instead of silently ignored; and `ref_image` is gone from the video schema rather than
advertised and always refused.

Fixed on Telegram: `/resume` and the message that follows it in the same poll were handled by two
tasks, so the move could run before `/resume` had recorded what it listed, and the next message
could resolve the old pointer and land in a new session. `/resume` is answered in the poll loop
now, in arrival order.

### The Telegram test races (`#1864`)

Two test-harness races that reddened unrelated pull requests, both fixed in the code rather than
retried in CI. The gate-card edit registry is now scoped to the runtime that filed each edit, so a
shutdown waits for its own and leaves a neighbour's alone — a process hosting two runtimes (one per
`#[tokio::test]`, in parallel) previously shared one list, and `a_dropped_gate_card_edit_is_waited_for_by_the_shutdown`
failed on a loaded runner with nothing wrong. And a test that proves a turn was filed now waits for
the row instead of the reply: the send lands first, so reading the store straight after it was a race
that `a_resumed_conversation_takes_the_next_message` lost on CI. Twelve saturated runs of the module
are green, and the new `a_drain_takes_only_the_edits_this_runtime_filed` goes red against an
unscoped drain.

## [0.35.12] — 2026-12-14

The last seven findings of the `0.35.2` delta audit (`audit-0350`), one commit each and a test per fix that was watched failing against the unfixed tree: a Telegram card whose side effects ran before its answer was on screen, a formatter that left its wrapper's children running, a trash slot two removals could choose at once, a redaction exemption a sentence's full stop could switch off, and a browser that was a second, ungated way out.
the config shape goes to **28**: `[browser] allow_local` is the one new key and it ships `false`, so `browser_navigate` is vetted like `fetch` until an operator says their own network is what their browser is for.

### A formatter's children die with it (`#1800`)

`format::run` waited with `wait_with_output`, which reads the formatter's stderr into an unbounded
`Vec` and returns only after every process holding the pipe has exited — so a wrapped formatter
(`prettier`, `elixir --format`, a shell script that backgrounds a watcher) handed its children the
inherited stderr and the run blocked until they died, minutes after the deadline it was given, with
the output of all of it in memory. The child now gets its own process group, its stderr is drained
into a bounded buffer while it runs, and the deadline kills the group.

### A trash slot is chosen and filled under one lock (`#1784`)

`remove_path` checked `dest.symlink_metadata()` for uniqueness and then moved the file, so two
removals of the same name in one dashboard session both found the slot free and one overwrote the
other's backup — the file that was supposed to be recoverable gone. The probe and the rename are one
critical section, and the loop that numbers slots retries with the truth the move returned.

### A sentence's full stop is not part of the key (`#1787`)

The redactor's exemption for a dotted reference — `crates.foo.bar` is code, not a secret — read the
trailing `.` of an English sentence as another segment, so `password = hunter2.` was not redacted
when the key happened to look like a path. A key's full stop is now stripped before the exemption is
asked, and the value is redacted either way.

### A navigation is vetted before the transport opens (`#1753`)

`browser_navigate` accepted `file:`, `data:`, `about:` and any `http(s)` host with no vetting at all, so a run with a browser could read the container's own files and reach loopback, link-local and LAN endpoints that `fetch` refuses. The address is now checked before the driver is opened: `http(s)` only, then `fetch`'s own policy — an IP literal by spelling, and a name only if every address it resolves to is public. `[browser] allow_local` lifts the host half for the operator whose browser exists to reach their own dashboards.


### A press is the answer only once the card says so (`#1770`)

The `Gate`, `Models` and `NewSession` cards acted before the message was rewritten: the run was answered, the model switched, the conversation filed — and only then did `editMessageText` try to turn the buttons into the sentence reporting it. When Telegram refused that edit (a message too old to edit, a bot removed from the group, a chat that was deleted) the side effect stayed and the sentence did not: a tool ran under a card still asking whether to allow it, and a picker still offered the model it had already replaced. Every one of them now rides `Pressed::after`, which `deliver_press` awaits only after the edit succeeds; a switch or a filing that fails corrects the card it sits on, because the card has already promised it.

### The lane's shutdown waits for the card it cancelled (`#1772`)

`PendingGate::drop` rewrote the expired card on a spawned task nobody held, so `/restart` and `/upgrade` could exit with that `editMessageText` in flight and leave a live gate card in the chat for the next process to answer as stale. The join handles are filed in a small registry and `TelegramAdapters::shutdown` is now async: it drains them, two seconds each, before the binary replaces itself.

### A command's mark describes the answer it sent (`#1773`)

A slash command was marked done when the table answered it, before the answer was sent, so a reply the Bot API refused still left 🔥 on a message nobody answered — and nothing painted a failure at all. The mark is now painted after delivery: done when the answer reached the chat, failed when it reached none of its destinations.

## [0.35.11] — 2026-12-14

Sixteen repairs from the `0.35.2` delta audit (`audit-0350`), one commit each, every fix carrying a test that was watched failing against the unfixed tree. They are the small, localised defects the audit found: a guard that names the signal instead of the reason, a redactor that misses a clause, a walk with no bound. Two changes have no unit test by construction — the page-side fold (`#1783`) has no JavaScript harness in this tree, and the poll note's scope (`#1777`) was made impossible to leak rather than cleared after the fact.
the config shape does not move, and this build ships **27**: no key is added, renamed or removed, so nothing here needs a migration.

### A record from an unknown shape is not read (`#1768`)

`SetupRecord::read` never checked `"version"`, so a `setup.json` from a future shape — or one that had lost the field — was read through whatever fields it happened to share, and `config check` reported drift from a schema nobody could interpret. A file whose version is not this build's now reads as `None`, which is what the doc comment already promised.

### A kill we sent reports the cancellation (`#1774`)

`#1679` taught `Worker::stop()` to remember a `SIGKILL`, but `verdict()` still entered the crash branch when a cancelled or timed-out worker had no `done` — and reported "was killed by signal 9" over the reason the run ended. A recorded failure now wins, so the sentence names the cancellation or the deadline.

### Escapes are consumed whole, not one byte at a time (`#1795`)

`strip_ansi` took one byte after `ESC` outside `ESC [`, so an ISO-2022 charset shift (`ESC ( B`) left `B` and an OSC hyperlink left `8;;…` at the head of the line — and the diagnostic behind it was dropped. CSI, OSC to `BEL` or `ESC \`, and the intermediate+final designator are now consumed whole.

### Only a path actually taken off the tree is a deletion (`#1793`)

A `--all` rollback pushed every entry of its `remove` list into the ledger's `deleted`, including a path that is now a directory or one that could not be stat-ed. The ledger then described a tree the disk did not, and the next safe restore read a file that was still there as one the run had removed. The decision lives in `removal_outcome`, and a stat failure fails the restore instead of silently recording a deletion.

### The verify promise is the recipe that was read (`#1796`)

`budget.promise` was hashed after the approval card was awaited, so an edit that landed during the wait became the text the run was recorded as having approved: `inspect` ran the older recipe from memory, the promise named the newer file, and a rewrite compared equal to itself. The digest is now taken when `nearest` loads the recipe.

### A stale pending marker is cleared only if it is still that marker (`#1797`)

`queued_already` unlinked `maintenance.pending` unconditionally when the entry it read was stale or inactive. Two fronts racing that check could have the loser delete the winner's just-written marker and both spawn a unit; the file is now re-read and removed only while it still holds the entry the caller read.

### Audio failures name the endpoint, not its credential (`#1788`)

`check_routes` formatted `base_url` raw into every warning detail, and a cut audio stream formatted the `reqwest` error raw — both print the URL the request failed on, credentials included. They go through `shown_url` and `redacted_error`, as transcription failures already did.

### A note sent in the timeout window is recovered (`#1801`)

`after_write` handed its receiver to `tokio::time::timeout`, so expiry dropped it. A check that sent in the window between the timer firing and the receiver being dropped saw `tx.send` succeed, cleared its note from the store, and the message died with the receiver. The receiver is borrowed now, and `try_recv` recovers a just-sent note.

### The ledger takes the path the write tool named (`#1775`)

`written_path` cut at any trailing `(...)` and trimmed spaces, so `notes (1).md` was recorded as `notes` and `/w/foo ` as `/w/foo` — paths that do not exist, which the verify gate and `diagnostics` then looked at. Only the four note shapes `format::Outcome::note` writes are removed, and spaces in the path are kept.

### A cycle at one repeat warns before it stops (`#1776`)

`trailing_cycle` cannot see a cycle before its second lap, so with `max_identical_tool_calls = 1` the stop threshold was reached on the first lap reported — the run ended "after a warning" that had never been sent. One repeat warns at lap two; the stop waits for lap three.

### The poll note lives for one turn (`#1777`)

`poll_warning` was declared outside the turn loop. A turn in which the cycle or streak note won the note chain left it set, and it was appended on the next turn beside calls it said nothing about. It is now declared beside `repeat_warning`, inside the turn.

### The docs walk is bounded in depth and bytes (`#1766`)

`descend` had no recursion limit and `prose`/`code` had no total byte budget: `MAX_FILES` × `MAX_FILE_BYTES` was the only bound, so one action could exhaust the stack or load gigabytes before `search` filtered them. The walk stops at `MAX_DEPTH` and each pass at `MAX_TOTAL_BYTES`.

### Doctor asks whether the docs roots hold prose (`#1767`)

`check_docs` printed "prose from <dir>" as a healthy note without checking that a `.md`/`.txt` file existed, while the tool's own `index` answered `nothing` for that install. An empty `<config>/docs`, or a recorded checkout whose `docs/` is gone, is now a warning naming the repair; an install with no root at all stays silent.

### The 501st entry is unseen (`#1785`)

`remove_path` compared unseen entries against every drawable entry rather than the `count` rows the page was given, so entries past the listing cap were listed here and never drawn there — and could be removed without the `unseen` confirmation.

### A collapsed call records the second outcome (`#1783`)

When `addCall` folded a second running call into an existing `×N` row, `recordOutcome` had only run on the discarded element. The row went green when the first call finished while the second was still in flight, and a result naming the second id had nowhere to land.

### Every release section is checked (`#1806`)

`docs_claims` read only the newest `## [0.` section, so a duplicate issue heading or a repeated shape step in any older release could never fail it. It now walks every release section for those invariants and keeps the shipped-shape check on the newest alone. The `0.34.0` intro also no longer claims a test for a finding that was closed as filed-and-wrong.

## [0.35.10] — 2026-12-14

Six repairs to one rule: a tool answer has a single byte ceiling, and the sentence that explains a
cut is part of the answer rather than a receipt stapled to the end of it. Every page here spent its
whole budget on rows and then appended its notices on top, so a capped answer came back over its own
cap and it was the registry that trimmed the tail — usually the notice, which is the one line the
reader needed. `search_files` at a 150-byte cap answered at ~200. A page now pays for its explanation
before it spends a row, a message bigger than the whole read is cut to fit instead of being replaced
by a notice, and the page behind a `[#N]` is sized from the anchor backwards, so its heading names
the rows it printed. A version string one character longer (0.35.9 → 0.35.10) also left the TUI header
exactly eight cells for the workspace and dropped it; the row keeps the workspace whenever two cells
are left for it, cut to the tail.
the config shape does not move, and this build ships **27**: no key is added, renamed or removed,
so nothing here needs a migration.

### A message bigger than the read is cut to fit (`#1778`)

`SessionSearchTool::render` cut only the prose of the first row — `compact::clean` is a character
window, not a byte cap — and `render_body` appended every tool call after it, so a row with a dozen
calls grew past the `cap` its caller had counted and the row was then dropped whole for a notice.
The body is capped once, on a character boundary and marked, and the first row of a page is always
printed: a read that answers with a notice and nothing else has not read anything.

### The notice is counted in the page it ends (`#1779`)

The truncation notice was appended after `used` had reached the budget, so an 8,000-byte read
answered at ~8,066 and the registry trimmed the sentence. `more_notice` is built and subtracted
before each row is measured, and it is written only if it fits the budget it belongs to.

### A page behind a row ends at the rows it names (`#1780`)

`before_message_id` and the newest-rows read sliced by row count and rendered oldest first, so a
wordy page dropped the rows nearest the anchor while its heading claimed the whole slice and its
`older` link pointed past rows it had never shown. `page_back` walks backwards from `end` against
the budget, so the range a page names is the range it printed.

### A file listing fits its cap with its notices (`#1781`)

`list_files` kept the first path whatever it cost and appended `[N of M files …]` and the cap
sentence after the room was gone. The cap sentence and the file counter are reserved first, and a
path too long for the room is cut and marked with `…` rather than returned whole.

### A content page fits its cap with its notices (`#1782`)

`search_content` budgeted the page with `page_room` and then added "more may remain" and the skip
counts unconditionally. Those are optional now: they are written while they fit, and dropped before
the sentence that explains the cut.

### The docs tool's answers end on a line (`#1764`)

`search` reserved nothing for its "N more line(s)" notice, and `index`/`check` read no budget at all,
so a large tree was cut by the registry mid-line. `cap_lines` measures its own notice first and both
answers end inside `max_output_bytes`, saying they were cut.

## [0.35.9] — 2026-12-13

Four repairs to the argument surface and the path facts, and the first of them is the one a
person feels: `skill_manage patch` refused arguments it had been given. `str_arg` read "absent"
and "present but not a string" as the same thing, so a `patch` call whose `old` was a number, a
list or a mangled value was answered *missing string field `old`* — a sentence that sends a model
round the same call again, or to rewriting a whole `SKILL.md`. It now names the field and the
kind and quotes what arrived, and `skill_manage patch` reads the harness spellings beside its own.
The other three keep meaning on paths: a `~/` literal reaches the approval page at last, a `..` in
a missing tail no longer falls out of the edit lock, and the browser verbs are durable state.
the config shape does not move, and this build ships **27**: no key is added, renamed or removed,
so nothing here needs a migration.

### A refusal names the field and the type it wanted (`#1833`)

`str_arg` collapsed absent and wrong-type into one sentence. Absent now says which field and that
it takes a JSON string; present-but-wrong says what kind arrived and quotes it. `skill_manage`
`patch` also reads `old_string`/`new_string` beside `old`/`new`, as `memory` has since `#1584`,
and its schema advertises both — two patch surfaces in one harness should not disagree on
vocabulary.

### A `~` literal is a place on the page (`#1791`)

`judge::path_literal` refused any literal that did not start with `/` or `./`, so the `~/`
expansion inside `literal_on_disk` could never run: a program naming `~/.ssh/id_rsa` put nothing
on the approval page. `~` is accepted, and the fact line expands it rather than joining it to the
workspace, which had called a home path "inside the workspace".

### `..` in a missing tail is not dropped from the edit lock (`#1792`)

`Path::file_name()` answers `None` for `..`, so `existing/missing/../new.rs` locked under
`existing/missing/new.rs` — a key for a file nobody was editing, and two edits of one file could
interleave. The key is normalised lexically first, and folds ASCII case where the filesystem does.

### The browser verbs are durable state (`#1790`)

They drive a container outside this process and write screenshots into the attachment store, which
is what `DURABLE` exists to name. Absent from it, a script composing `browser_navigate` was told to
add it to `[tools] compose` and then refused for asking.

## [0.35.8] — 2026-12-13

One repair, and it is the one a person notices: `/restart` and `/upgrade` answered *this chat gets
one line, with the version, when the gateway is back*, and the line was never sent on any release.
`systemd-run` builds a transient unit's environment from the manager, so the marker's variables set
on the `systemd-run` process reached nothing, the detached binary found no verb, and no marker was
written — quietly, because that is the earliest of the quiet exits. the config shape does not move,
and this build ships **27**: no key is added, renamed or removed, so nothing here needs a
migration.

### The marker environment rides the argv, not the spawn (`#1829`)

`detach_argv` now emits one `--setenv=NAME=VALUE` per pair `detach_env` returns — the verb, the
front, the state directory and, when there is one, the chat and the bot — and the `Command::env`
loop that could not work is gone. The unit tests of `note_before_restart` were green through all of
this because they fill the environment in themselves; the handover to systemd had no test, and now
has one that asserts the names and their position before `--`.

## [0.35.7] — 2026-12-13

Ten repairs from the 0.35.2 delta audit, all in the browser client and the three tools and
settings rows beside it: a CDP call that could hang for as long as the page kept talking, a
`contenteditable` field that threw instead of being filled, a read that serialised the whole DOM
before cutting it, a relative debugging socket handed to the socket library as a schemeless
string, an approval card that said how long the text was but not what it was, a tab list whose
failure read as an empty container, a tab that belonged to someone else, an endpoint address
printed with its credential, a policy key that was free text where every other tool is a closed
set, and a `patch` diff that showed the caller's indentation rather than the file's. Only
`browser_read`'s answer changes shape for a person — the rest are what a failure says and what a
card shows; the config shape does not move, and this build ships **27**: no key is added, renamed
or removed, so nothing here needs a migration.

### One deadline per CDP exchange (`#1754`)

`Session::call` timed each frame read separately, so a page that emitted CDP events or websocket
pings faster than `timeout_secs` restarted the clock on every `continue` and blocked the call for
as long as it kept talking. The deadline is taken before the loop and every read is measured
against it, like `wait_event`.

### The value setter comes from the element's own prototype (`#1755`)

`browser_type` reached for `HTMLInputElement.prototype` on every element that was not a
`<textarea>`, and `HTMLInputElement.prototype` always defines a `value` setter — so on a
`contenteditable` div the branch was taken, the setter threw `Illegal invocation`, and the
`textContent` fallback below it was unreachable.

### `browser_read` is capped in the page, and its notice fits the budget (`#1756`)

The read serialised the whole `outerHTML`/`innerText` over CDP, collapsed blank runs with a
`replace` loop and only then cut at `max_output_bytes` — appending the truncation notice past the
budget and counting bytes as characters. The slice now happens inside the evaluated script, the
collapse is one pass, and the notice is measured before the cut is chosen.

### A relative debugging socket is joined onto the configured address (`#1757`)

A container that prints `webSocketDebuggerUrl` as a path (`/devtools/browser/abc`) got it handed
back verbatim, so the attach failed on a schemeless string instead of connecting to
`ws://<configured-host>/…`.

### The approval card quotes the text it would type (`#1758`)

`browser_type`'s card said `type into #q (12 character(s), then submit)` — a person approving a
submission could not see what was being submitted. The card now quotes the text (clipped), and a
whole-page screenshot says so.

### A failed tab list is said, not read as an empty container (`#1760`)

`find_or_open` swallowed `GET /tabs` with `unwrap_or(Value::Null)`, so a transient error looked
like a container with no tabs and opened a duplicate one over the page the caller was holding.

### A tab is only reused when this install owns it (`#1761`)

The `tabs.first()` fallback attached to whatever another user or session had left open and then
drove, read and screenshotted their page.

### Endpoint addresses are redacted in failure sentences (`#1762`)

A `[browser] url` may carry a userinfo or a token in its query; the error sentences printed it
verbatim into a tool result. They now go through `config::redact_url`, which keeps the shape and
drops the credential.

### `tools.browser` is a closed set (`#1769`)

`settings::choices` omitted `browser` from the `tools.*` arm, so settings forms and completion
treated the one browser policy as free text.

### A relaxed `patch` returns the diff of what was written (`#1794`)

`render_diff` was handed the caller's `new_string`, so an edit `reindent` adjusted at a different
indentation was reported at an indentation that never reached the file.

## [0.35.6] — 2026-12-13

Seven repairs from one pass over the delta audit, and none of them moves a key: a manual sentence
that promised half a query where the tool asks for all of it, a module table missing the row for a
tool a release already shipped, a tails paragraph that called three shipped features unscheduled,
a workspace edition that a member crate's `edition.workspace = true` hid from `rustfmt`, a note
about a file that no longer exists that kept the baseline it was diffed against, a prose root read
out of a checkout the machine no longer has, and a fix hint that named one of the two browser
transports this build drives; the config shape does not move — six of the seven are a sentence, a
table row, a walk that continues, a baseline cleared, a root skipped and a hint rewritten — and this
build ships **27**: no key is added, renamed or removed, so nothing here needs a migration.

### `docs` search asks for every term, and the manual says so (`#1803`)

`docs`' `search` has always required every query term (`covered < terms.len()`), and
`docs/TECHNICAL.md` described "at least half the terms required" — a person tuning a query against
the manual dropped terms that only made the hit disappear.

### The module table names `tools_docs` (`#1809`)

`tools_docs` shipped with `#1729` and never reached the `eclipse-core` module table, which listed
`tools_web_search` and `tools_browser` beside it and read as if the docs tool did not exist.

### The tails paragraph names three asks that shipped (`#1805`)

`docs/TODO.md` still said write-capable flares, `shell_isolate` cgroups and a chat-bot adapter were
"filed and never scheduled"; all three shipped, so the paragraph now says so and points at what each
left open instead of inviting the work again.

### A workspace edition is reached through the member that inherits it (`#1799`)

`edition_of` stopped at the nearest manifest that had a `[package]`, so a member declaring
`edition.workspace = true` answered nothing and `rustfmt` was run without `--edition` — for a 2024
workspace, the wrong edition for every file. A `[package]` that names no edition at all still stops
the walk: 2015 is that crate's answer, not its workspace's.

### A note dropped for a deleted file takes its baseline with it (`#1802`)

`Check::run` records the baseline a verdict was diffed against *before* `deliver` looks at the disk,
and a note for a path that is gone is dropped (`#1658`) — which left that baseline behind, so the
next edit of a recreated file was diffed against the pre-delete text instead of `Before::Missing`
and reported nothing.

### A recorded checkout that is not this tree is not read (`#1765`)

`prose_roots` added `<checkout>/docs` from the `install.json` marker without asking `checkout_dir()`,
so a marker pointing at a tree that no longer exists — or was never this project — answered `docs`
searches out of a stale copy the person cannot see. The code half already went through that check;
`doctor` still reports the missing checkout, and the prose now says nothing rather than quoting it.

### The browser hint names both transports (`#1808`)

`config check` printed "point `[browser] url` at a reachable DevTools port" for every failure,
including the camoufox container that answers its own HTTP API and publishes no DevTools port at
all — the hint sent a person to a port that would never answer. Both hints (`config check` and
`doctor`) now name the two transports this build drives.

## [0.35.5] — 2026-12-13

Four repairs in one run, and none of them moves a key: a dashboard row that had been painting the
wrong function since `#1595`, an approval card that printed a call's arguments in a group, a docs
citation that could follow a symlink out of the tree, and two failure messages that named an
endpoint with its credential still in it; the config shape does not move — these are a renamed
function, a card that prints less, a canonicalised path check and two redacted messages — and this
build ships **27**: no key is added, renamed or removed, so nothing here needs a migration.

### The dashboard's stats row repaints itself again (`#1817`)

`#1595` added a `paintLive()` for the session rail beside `#344`'s `paintLive(d)` for the stats row.
Both are `function` declarations at depth 1 in the same function body, and `index.html` is served as
a classic script, where a duplicate name is legal and the **later** declaration wins without a word.
From `#1595` onward the `stats` frame therefore called the rail painter with a frame it ignored, and
the row kept the last stored turn's numbers — dimmed, wearing the `… ago` suffix a live turn drops —
until the page was reloaded. The rail painter is `paintRunning` now, and
`no_two_functions_in_the_page_share_a_name` refuses the class rather than the instance: no name is
declared twice anywhere in the page.

### A group's card keeps the call's arguments for the DM (`#1771`)

The approval card is sent with `Markdown` and printed `clip(&call.args, 400)` in every chat, which
put a command line — a path, a flag, sometimes a credential — in front of everyone in a group, the
privacy `#1670` had kept for DMs. The arguments are a DM's business now, and both they and the
summary are escaped for the parser the card carries: a filename with an underscore was a `400`
waiting to happen, and the downgrade that followed re-sent the same words with the backticks still
in them.

### A citation cannot leave the tree through a symlink (`#1763`)

`docs`' `resolve` refused `..`, a root and a drive prefix, then joined the rest and asked
`is_file()` — which follows a symlink, so a link inside a docs root named a file outside the tree
and `check` quoted its first line back. Both sides are canonicalised now and the answer is served
only when the target still sits under the root it was asked for.

### A dropped reply names its endpoint redacted (`#1789`)

`#1700` put every failure message through `deepest_cause`, which redacts; the two paths that read a
reply a chunk at a time formatted `{e}` straight into the message, and reqwest's own sentence
carries the URL — userinfo and a secret-named query parameter included. `OpenAiProvider`'s `Debug`
printed the raw `url` for the same reason. All three go through the redactor now, beside the field
`printable_url` was already applied to.

## [0.35.4] — 2026-12-12

One repair, and it is a repair to the page rather than to the model: a config that named a language
server without an `initialization` table came back from `GET /api/settings` with zero rows, so the
dashboard drew "the config could not be read" over a file that loaded cleanly everywhere else. A
repair only: the config shape does not move, and this build ships **27** — no key is added, renamed or
removed, so nothing here needs a migration.

### A language server that names no options still lists every key (`#1813`)

`Config::settings()` builds its catalogue by re-serialising the whole `Config` to `toml::Value`, and
answers a failed serialisation with an empty `Vec`. `lsp::ServerSpec::initialization` is a bare
`serde_json::Value` whose default is `Null`, and TOML has no null — so **one** `[[lsp.server]]` entry
without an `initialization` table made that serialisation fail, and every key this build reads
vanished from the settings page, from `/api/settings`, and from `eclipse config keys` (which printed
nothing and exited 0). `config check` and `doctor` stayed green throughout, because neither
re-serialises the config. Present since the lsp client landed in 0.32.0; it fires the first time a
config names a server and leaves the key out.

A null `initialization` is now skipped when serialising; `#[serde(default)]` on the struct already
restores it on read, so the file's shape and the `initializationOptions` a server is sent are
unchanged — `null` still means "send none at all". `a_language_server_without_initialization_still_lists_every_key`
failed on the unfixed code with the assertion "a null `initialization` must not empty the catalogue"
(0 rows) and passes on this one, on the same config that reported it: 169 rows, seven of them `lsp.*`.

## [0.35.3] — 2026-12-12

Three defects the 0.35.2 audit found by reading the tree back against what its own comments promised:
a language server that died was never replaced, a masked `click` reported a press the container had
refused, and two spellings of one `Authorization` header left the credential in the clear. A repair
only: the config shape does not move, and this build ships **27** — no key is added, renamed or
removed, so nothing here needs a migration.

### A dead language server is replaced by the next edit (`#1798`)

`Registry::client_for` answered with the cached `Arc<Client>` for a `(server, root)` without asking
whether the server was still running, while `client.rs` promised the opposite in its own comment
("the connection ends here and the next edit re-spawns"). After a server exited — a crash, a framing
error, an OOM kill — every later edit in that root wrote into a closed channel, so `publish_after`
waited out its budget, answered `None`, and the write verdict silently stopped for the rest of the
session: a check that reads as clean because it never happened. The cached key is now asked first. A
client that answers `!is_alive()` is dropped from `clients` and from `last_used` — that order, never
both locks at once, the order `reap_idle` already keeps — and the call falls through to the spawn
path. The multi-root lookup skips a dead client too, because attaching to a server that is gone
hands the new root a key pointing at nothing. The dead client is not shut down there: its reader task
and child have already ended, and another root may still hold the `Arc`, so `Drop` is what closes it.
`a_dead_server_is_replaced_by_the_next_edit` starts the fake server through the registry, `SIGKILL`s
the pid the fixture traced, waits for `is_alive()` to turn false, and asks for the same key again:
the answer is alive, is not the dead `Arc`, sits alone under that key and came from a second process.

### A refused click is an error, not a click (`#1759`)

`Camofox::post` carried the doc sentence "One `POST` that must answer `ok`, with the container's own
error kept when it does not" and then handed `post_json`'s answer back unchecked. Camoufox states a
refusal as HTTP **200** with `{"ok": false, "error": "…"}`, so the status line said nothing and
`click` and `type` reported work the container had refused — a press nobody made, a field nobody
filled. `navigate` and `evaluate` looked correct only because they check `ok` themselves, which is
why the gap was invisible in use. `post` now reads the field: a refusal returns an error naming the
verb and quoting the container's own `error`, falling back to "the container refused it" when the
field is absent, while `post_json`'s `{raw} answered {status} — {said}` shape stays for a non-2xx.
`navigate`'s own `ok == false` arm became unreachable and is gone; its `navigationOk`/`httpStatus`
check stays, so a navigation the container made that then failed to load still says "did not load:
HTTP 405". `a_refused_click_is_not_reported_as_a_click` answers both verbs with a 200 refusal — the
unfixed code reported `clicked <button> "#go" ("Sign in")` — and both now fail with the container's
sentence.

### An encoded or folded `Authorization` header still carries its credential (`#1786`)

Two spellings of one header went out in the clear. A percent-encoded gap —
`Authorization:%20Bearer <token>` — was never read at all: `word_edge` looks at the byte before the
scheme, which there is the `0` of `%20`, and `is_word('0')` is true, so the scheme was never tried,
while the header walk could not cross the escape from the other side. A folded header —
`Authorization: \r\n Basic <blob>` — stopped that walk at the `\r\n`, which dropped the floor back to
sixteen characters and re-required `varied`, so a short token, an all-lowercase key or a
12-character `Basic` blob passed through. `try_at` now treats a complete `%XX` escape ending
immediately before the match as a non-word byte by reading back over it — `is_word` is unchanged,
because an escape is a delimiter rather than a character class — and the gap walk is one function
that also steps over `\r`, `\n` and the `%20`/`%09`/`%0d`/`%0a` spellings of those bytes, on both
sides of the colon. The `NAME` walk and its word boundary are untouched, so the gate still has to
spell `authorization` and `Bearer of this letter` stays a phrase; the exemption for ordinary prose
is not widened, and the idempotence guard still has the last word.

## [0.35.2] — 2026-12-12

A repair of what 0.35.0 shipped, and the gap was invisible rather than loud: the five `browser_*`
tools spoke Chrome's DevTools protocol, so the browser this install actually runs — camoufox, a
Firefox build with `-juggler-pipe` and no DevTools port — answered `404 Cannot GET /json/version`
and handed the model the body. A repair only: the config shape does not move, and this build ships
**27** — no key is added, renamed or removed, so nothing here needs a migration.

### The browser drives a camoufox container as well as a DevTools one (`#1749`)

The transport is discovered rather than declared. `/json/version` answering with a debugging socket
is CDP, `/health` answering `engine: camoufox` is the container, and the second speaks an HTTP API
of its own — `POST /tabs/{tab}/navigate`, `/click`, `/type`, `/evaluate`, `GET /screenshot` — driven
from `crates/eclipse-core/src/tools_browser/camofox.rs`. There is no `backend` key, because the
address already names one browser and a second way to say it is a way to be wrong. `read` and
`describe` run the *same* scripts on both transports, so a CSS selector and `format: "html"` mean
what they meant before, and `click`/`type` go through the container's own endpoints because those
are trusted Playwright input events. A container whose browser is stopped is started by the first
call that wanted it, while `eclipse config check` only reports — and it now names the backend it
found. An endpoint that speaks neither protocol answers with one sentence naming both, each probe
cut to its first clause, instead of a 404 dump. Proved against the live container as well as the
fakes: `ECLIPSE_LIVE_BROWSER=http://127.0.0.1:9377 cargo test -p eclipse-core --lib live_ --
--ignored` drives probe, navigate, read, screenshot and a refused selector end to end, and it found
what the fakes could not — `POST /tabs` refuses `url = "about:blank"`, so the tab is created with no
`url` at all.

## [0.35.1] — 2026-12-12

A repair, not a feature: the loop guard's first shape (`#1632`) counts one kind of loop and a
two-call alternation is not it. So the ledger's own sentence holds: the config shape does not move
— it stays at **27**, no key is added, renamed or removed, and nothing here needs a migration.

### The repeated-call guard counts laps, and the rate, not only a streak (`#1745`)

`max_identical_tool_calls` kept one slot and counted calls that equalled the one immediately before
it, so a model alternating A, B, A, B reset the counter on **every** call and could run to
`max_iterations` with the guard reading zero. A real session did exactly that on 2026-12-12: 154
iterations in one turn, two `shell` probes alternated by a model waiting for a 1.3 GB download, 107
of those calls being the same two commands, and not one repeat in a row for the guard to see — the
longest consecutive identical run in the whole session was one call.

Two tests join the streak. `trailing_cycle` keeps the last 64 observations as
`(call identity, result digest)` and looks for the shortest period 2–4 whose trailing laps are all
identical to the final one: a frozen cycle earns one sentence at three laps and ends the run at six.
A second count covers the shape the first cannot: one call asked again and again in a turn whose
answer keeps *moving* — a file growing, a log advancing — is not a cycle by that test and must not
be called one, because an honest wait looks the same, so the rate is what is judged: twelve identical
calls in one turn is a sentence naming the count and the way out (`sleep` inside one call, within
`shell_timeout_secs`), twenty-four ends the run; a successful `write_file` or `patch` resets that
count, so the edit-test-edit rhythm a real fix needs is never called a poll. Both thresholds are
multiples of
`max_identical_tool_calls` rather than keys of their own; `0` still turns the whole guard off. The
tests pin the negatives as hard as the positives — two laps is below the warning, a moving result is
never called a cycle, and a turn whose calls differ keeps no note in its transcript.

## [0.35.0] — 2026-12-12

The last five asks on the roadmap, and the one auxiliary that was still missing. Two of them were
`docs/TODO.md` items and three were the open list; the browser was the last thing on it. Nothing here
is a repair of something shipped.

This release **moves the config shape**, and it is the only mover: `[browser]` (three keys) and
`[tools] browser` — the config shape goes to **27**. A browser is a connection a person configures
and a capability they gate, so it is a section and a policy rather than a build-time feature; the
block ships empty, which is why an install that does not want one sees no new tool and needs no
migration beyond the stamp. Everything else in this release keeps 0.34.0's keys.

### The formatter table, three languages short (`#1727`), and what the Bots tab opens (`#1733`)

`rubocop -a`, `php-cs-fixer fix` and `ktlint -F` join the built-in formatter table, so a `write_file`
in a Ruby, PHP or Kotlin project is formatted by the project's own tool instead of not at all. The
evidence rule is the one `prettier` already passed and is now written down: the manifest has to name
the formatter — `Gemfile` and `composer.json` are read for `rubocop` and `friendsofphp/php-cs-fixer`,
`build.gradle(.kts)` for `ktlint` — because nearly every Ruby and PHP project carries one of those
files and no opinion about formatting. A config the formatter owns (`.rubocop.yml`,
`.php-cs-fixer.php`) is evidence by existing. The table lives in two places (`format::BUILTINS` and
`doctor`'s `FORMATTERS`) and both moved: a formatter `doctor` does not know is one it tells you the
project has no formatter for.

`#1733` is a sentence, not code. `docs/USER.md` described the Bots tab as if a bot had one
conversation, which stopped being true when a bot gained several; the paragraph that describes
`POST /api/bots/<name>/open` now says which one the tab shows — the most recent.

### The rest of `session_search`: paging, adaptive reads, ranking, lineage (`#1728`)

Four pieces over one session store. **Paging** — no query, page backwards, which is what `around_message_id`
and an empty query already nearly were. **Adaptive hydration** — the window used to be a fixed four
messages and the render budget split per message; it now fetches what the budget allows. **Ranking** —
an automation source (`bot:`, `subagent:`, `flare:`) no longer fills the page: a hit of a person's own
session is ranked above it, and the read widens four times over while the page holds nothing but
automation rows, up to 200 — because a ranking done inside the store's page can only reorder what was
already read, and the person's row was never in it. **Lineage** — checked rather than assumed: a
compaction describes a trimmed middle into the session's own `memory` row and never forks, so a
session compressed twice is one row and the duplicate this was meant to catch cannot exist. The
lineage the store does hold is the `origin` prefix, and hits are grouped by it (decision 20 in
`docs/TODO.md`).

### The setup wizard that probes and remembers (`#1726`)

`setup` has always probed its connections; the answers lived only in one run's scrollback. Every
probe now writes what was asked, when, and what answered into `<state>/setup.json` — one entry per
connection, merged on the name — and its own state file rather than a config key, because it is
bookkeeping nobody would set by hand. `config check` and `doctor` compare that record with the live
config and report three drifts, each naming the day the record is from: an address that moved, an
endpoint recorded as not answering and still configured, and a connection the file no longer has.
**Nothing re-probes** — `config check` stays local and instant, and its sentences say "nothing has
re-checked since" rather than claiming a present state. `[vision]` is deliberately not recorded: it
has no URL of its own, so "probing" it would mean sending a picture somewhere.

### The program's own manual, answered with a citation (`#1729`)

A `docs` tool, not a skill index: the issue asked for an answer *checked against the tree*, and an
index is prose nothing can check. `search` finds the lines that carry the question's words — every
term in reach, on the line or in the heading over it, or it is not a hit — and prints them as
`path:line`. `check` takes the `{path, line, quote}` rows an answer rests on and reads them: a quote
the line does not hold is **flagged, not served**, and a quote that has moved is reported at the line
that does hold it. `index` says which halves the install has, from the same function `doctor` reads.
It reads `<config>/docs` and the checkout `install.json` records — no config key, because those are
two fixed places — and it checks the citation, not the inference: a quote that holds is a sentence
the tree does not contradict.

### The browser, as a client for a container (`#1725`)

Five tools over Chrome's DevTools protocol — `browser_navigate`, `browser_click`, `browser_type`,
`browser_read`, `browser_screenshot` — driving a container you already run, with nothing bundled and
nothing installed. `[browser] url` empty means no browser tool exists at all. `type` fills a field
through the element's own value setter and fires `input`/`change`, so a framework's form is really
filled in; a click reports what it pressed and where the page went; a selector that matches nothing
is an error naming it and what the page *is* showing. A screenshot is a picture on the same path as
every other: kept in the attachments store under the session, attached to the result, refused rather
than shrunk past 2 MiB. The socket takes its host from `[browser] url` and only its path from the
browser, because a container that prints `ws://localhost:…` is right about itself and wrong about the
LAN. One `[tools] browser` key gates all five (decision 23 in `docs/TODO.md`), and `config check`
dials it — the one line in that report that asks a machine rather than comparing the file.

## [0.34.0] — 2026-12-12

The audit of `0.30.0..0.33.0` filed 66 findings and this release is all of them: nine batches against
one tree, each fix that landed carrying a test that fails before it, one commit per issue, and one
PR per batch — the findings closed as filed-and-wrong carry no fix, because there was nothing to
fix.
Nothing here adds, removes or renames a key — the config shape does not move, and this build ships
**26**, the number `0.33.0` ended on — so an upgrade is a set of repairs rather than a migration. Two of the repairs change behaviour a person can see: a group chat
no longer draws a tool's raw arguments, and a chat now has a conversation of its own instead of
sharing the bot's. Both are described where they are fixed.

### The turn, the transcript, and the run nobody was reading (`#1673`–`#1674`, `#1685`–`#1693`)

A multi-call turn used to be split by its own warning: the repeated-call sentence was appended as a
`Message::user` inside the per-call result loop, so a two-call turn was committed as `assistant →
tool(1) → user → tool(2)` — an order no OpenAI-compatible provider accepts, and a 400 waiting for
the next request. It is held in the loop and appended once every result of the turn is in (#1685).
Two smaller lies in the same ledger: `identical_in_a_row` started at 1, so `max_identical_tool_calls
= 1` warned about a call that had repeated nothing (#1686); and `written_path` cut a `write_file`
sentence at the first `" ("` to strip the `#1619` formatter note, so `notes (1).md` was recorded as
`notes` — a path that does not exist — for the verify gate and the diagnostics tool (#1687).

The dashboard's stream could lose the frame that ends a run. `attach_stream` built its waiter as an
un-polled `async` block and awaited it only after `hub.after(…)`; `Notify::notified` registers on the
first poll and `notify_waiters` leaves no permit, so a frame pushed in that window was lost — and if
it was the finish, the tab hung for ever. `Hub::notified` now hands back the future and `enable()`
registers it before the read (#1673). A run nobody is reading has a deadline again: removing
`CancelOnDrop` left it calling the model, holding one of the `MAX_CONCURRENT_CHATS` slots until
`max_iterations`, and waiting for ever on an approval card when `approval_timeout = 0`. `Hub` counts
its readers and the chat front cancels the run once it has had none for two minutes; a reload clears
the clock, so reattaching never shortens a run (#1674).

Three ways the transcript drew the wrong thing. With `[web] tool_display = hidden` the row was built
and never appended, so `callRow` searched a transcript it was not in and every result fell through
to printing its raw output — the one thing the mode exists to keep off the page; the row is kept by
`call_id` instead, and a result with no row at all is dropped (#1688). A `×N` row kept every
`call_id` it swallowed but one set of state, verdict and diff slots, so a failure followed by a
success read ✓ and an earlier write's diff was wiped; each result is recorded against its own id,
the row's mark is the worst of them (#1689). And the send path did not wait for `displayReady`, so a
blank session painted its first frames `folded` and kept that shape for the whole turn whatever
`[web] tool_display` and `[web] reasoning_display` said (#1691). The page can also remove a
directory holding entries it cannot draw, by saying what it is not showing (#1690), and two
same-named dangling links both reach the trash instead of one renaming over the other (#1692). On
the terminal, a hidden call takes its result with it (#1693).

### A credential is a value, and every surface that printed one (`#1694`, `#1696`–`#1698`, `#1700`–`#1702`)

Four surfaces printed secrets they were supposed to hide. A provider's transport error printed the
credential its `url` field redacts (#1700); a redirect hint printed the token from the `Location`
header (#1701); an audio failure printed the endpoint's credential (#1702). The redactor itself was
the fifth and worst: its scheme matcher read `Bearer` only, demanded a space, and held every token
to sixteen characters with a digit or mixed case — so a lowercase key, a short one, a URL-encoded
header line and every `Basic` line went out in the clear. `Basic` is read now, `%20` counts as the
space, and in front of `Authorization:` the `***` test is not asked because there the word is a
scheme, not a sentence (#1697). A key's value is no longer cut at the first `.` or `:` either, which
had read `?token=v1.abcdef0123` as the two characters `v1` (#1698).

Two caps that undid each other: `page_room` floored the page at `MIN_ROOM` whatever `max_bytes` said,
so a budget of 64..=150 bytes was spent on the page and the notice explaining the cut went over it —
where the notice fits, the room is what is left after it (#1694). And `fetch` truncated the body
*before* the outcome hook ran, halving a secret before any length-bounded pattern could see it and
then pushing the result back over the cap with its `status` line; the read is bounded, and the
runtime caps what the model reads, after redaction (#1648).

### The language server: a write that never waits, and a stall with a ceiling (`#1654`–`#1658`, `#1664`–`#1665`, `#1703`)

`Hook::after_write` awaited `client_for_edit` before spawning the check and outside `wait_timeout`,
holding `Registry::gate` while a cold server handshake ran — so the write, and every write behind it,
waited on a server that might never answer. The registry is asked inside the spawned task now and the
write path only checks `enabled()` (#1654, major). `reap_idle` evicted a `(server, root)` key and told
the `Arc<Client>` to stop even when another root still held it, so an in-flight check there read
`None` — clean — and the key left behind pointed at a dead process; the process stops only when no
key holds it (#1656, major). An inline verdict now clears the `pending_baseline` it superseded, so
the next edit diffs against the verdict rather than reporting the same error twice (#1655);
`snapshot()` answers `Before::{Missing, Text, Unreadable}` instead of an `Option`, so a file over the
1 MiB read cap is no longer reported as a file that never existed (#1657); and a deferred note is
dropped when the file it names is gone, at the queue and again when notes are taken (#1658).

Two more in the same file. A server that died during `initialize` was reported as "it exited during
the handshake" while the reason sat in 4 KB of drained stderr nothing ever read: a handshake failure
now waits briefly for the pipe to close and quotes the server's own last words (#1664). And
`request()` checked `is_alive()` before taking the pending table while the reader marks the client
dead and clears that table under the same lock, so a connection that died in the window left a
sender in a table nobody would drain; the check happens holding the lock (#1665). The server
catalogue is a table a person writes, which needed the config parser to treat an empty array of
tables as a structure rather than a list setting (#1703).

### The check a run runs on itself (`#1659`–`#1663`, `#1675`–`#1679`)

The diagnostics tool passed `SystemTime::now()` and the `paths`-narrowed slice as the ledger, so
`written_by_this_run` could not see a recipe the run had written: naming one source path was enough
to have a self-written `build` command executed. `RunWrites` records when the run's scope was made,
the run loop uses that same clock, and `paths` narrows only what the block reports on — the plan
question is asked of the whole ledger, exactly as the run-end rung already asked it (#1659, major).
A narrowed check no longer marks the whole ledger answered (#1660); a failed block strips its
closing fence tag as well as its opening line (#1661); a build that forces colour is parsed instead
of reporting "no diagnostics" because every line begins with an escape (#1662); and the block's
ceiling counts the fence, the header and the `…and N more` line before the first finding, which is
what its own doc comment always claimed (#1663).

The verify gate asked people to approve nothing, and passed things nobody wrote. `ask` built a card
from an empty command list — a summary ending in a colon and nothing after it (#1675); `test: ["  "]`
drew a card line with no command and then ran `/bin/sh -c "   "`, which exits 0, so a phase nobody
wrote reported a pass (#1676); a held recipe the run deleted was asked for again, which is the model
writing the exam it is sitting (#1677); `verify --save --json` printed the recipe before saving, so a
write that failed left a document with no verdict and a bare `Err` on stderr (#1678); and a worker
this process had killed was reported as one that crashed on signal 9 (#1679).

### Formatting: a formatter that is missing, wrong, or silent (`#1649`–`#1653`)

A file with no formatter is unsupported, not an approval request (#1649). `rustfmt` is told the
edition the manifest declares, or none at all (#1651). A formatter's stderr and a missed deadline
each say what happened instead of being folded into one sentence (#1652). A file outside the root
resolves against its own directory and stops there (#1653). And the version probe `config check` and
`doctor` run has a deadline, so a stalled formatter can no longer hang the report (#1650).

### Tools at their edges: a flare, a lock, a failed write, a path with no extension (`#1644`–`#1648`)

`flares` sat in `COMPOSABLE`, so `[tools] compose` could grant it — though a flare writes
`flare_jobs` rows and, with `write: true`, hands each child `write_file`/`patch` at `Allow`, which is
the boundary `delegate` sits behind. It moves to `DURABLE` (#1644). The approval page of a program
that names `/etc/passwd` or `./Makefile` listed neither, because every literal whose last segment
had no `.` was dropped unless it was an existing directory; the extension test still drops a URL's
path (#1646). `lock_for_edit` keyed on `canonicalize(path)` with a raw-path fallback, so a file that
does not exist yet took a different lock reached as `link_dir/new.rs` than as `real_dir/new.rs`, and
two edits of one file ran at once — the key is now the deepest existing ancestor, canonicalised, with
the missing tail appended (#1647). A failed `write_all` left the `0700` executable it had already
created sitting in a directory on `PATH`; the failed write removes it (#1645).

### Maintenance, loops, goals, and the record a rollback leaves (`#1680`–`#1684`, `#1695`, `#1699`, `#1705`)

Three findings in the maintenance path. The systemd unit nonce came from `now()` at one-second
resolution, so two presses in the same second computed one unit name and collided on
`systemd-run --unit=`, and `write_pending` overwrote, so the loser of the `queued_already` race won
anyway — the nonce carries a counter and the pid now (#1681); the pending marker is exclusive
(#1682); and a check that failed is an error rather than a "no news" (#1683). A gate note — a
compiler dump, a judge's paragraph — reached the prompt whole and inline, so a thousand lines of
diagnostics arrived as top-level instruction; it is bounded the way `judge_prompt` bounds a reply,
and quoted line by line, because a fence would be the wrong container for a note that has its own
backticks (#1680). A one-shot loop whose turn ran and whose bookkeeping then failed was re-armed and
could run the same prompt three times; the sweep now ends it through `record_ended_once` (#1684).

A rollback that could not finish deleting returned before saving its ledger, so the working tree came
back rolled back while the ledger still described the tree as it was — and the next safe restore read
the rollback's own work as a hand-edit and skipped it (#1695). An attach whose copy could never fit
pruned other sessions' files first and *then* measured, so an impossible copy still emptied what the
store held; what pruning could free is measured first, and where that is not enough nothing is
deleted and the refusal names the budget (#1699). A profile with no base file still has a write
target (#1705).

### The Telegram lane, batch B8: what a card may say, and who may see a call (`#1666`–`#1672`)

`serve_press` logged an `editMessageText` failure and ran the press's deferred work anyway, so a
`/restart` or `/upgrade` was queued and replaced the process while the card still asked the
question — the failure `#1612`/`#1613`'s ordering exists to prevent. The tail of a press is now
`deliver_press`: acknowledge, rewrite, and only then the work, with the work skipped when the card
would not take the answer; and an answered maintenance card drops its slot, so the next press is not
read against a card that is gone (#1666). A command answered by the table painted `Stage::Done` with
`reactor.set(…).await`, holding `Reactor::shown` across a Bot API call, so every `/model`, `/help`
and `/stop` could be delayed by a throttled `setMessageReaction`; the command path paints its last
stage the way `run_bot_turn` has since `#1505` (#1667). `/new` pointed at a session with no messages,
or one that was archived, dropped neither the pointer nor the grants — so the next turn went back
into it with the chat's standing approvals armed — and now unpoints and forgets before answering
(#1668). A press that cannot mint a card token closes the card it pressed instead of leaving the slot
on a dead token (#1671).

`[gateway] tool_display = "full"` drew up to 400 UTF-16 units of a call's raw `arguments` in *any*
chat, which for `write_file` is the file. `TelegramChat` now reads `Chat.type`, the lane carries it
as `dm`, and `Progress` draws the arguments only in the bot's own DM — a group keeps the call row and
loses what the call was handed; absent or unrecognised `type` is not a DM, so the fallback is the
closed answer (#1670).

And the change the lane needed underneath: a chat with no pointer fell through `lane_session` to
`bot_session`, so every chat of one bot read and wrote one transcript while each kept its own
`(bot, chat)` grants — a DM and a group saw each other's history, and `/new` in one filed the row the
other was talking in. `lane_session` now mints and points in one `IMMEDIATE` transaction: the live
pointer, else a row of the bot's that no chat is on — the bot's own conversation, adopted by the first
chat to speak, so an install with one chat keeps the transcript it was reading — else a fresh row.
`lane_row` answers the pointer alone, so a chat that has never spoken is on nothing and its `/new`
no longer offers to file another chat's conversation (#1672). No schema change: the pointer was
already the `(bot, chat)` fact, so there is no `chat` column and no migration.

One finding in this batch was closed as filed-and-wrong: `#1669` claimed `pressed.redraw` was not
clipped to Telegram's 4096 UTF-16 limit, and the clip was there under `block_text`'s own budget —
the issue records the probe and the reason rather than a fix.

### Docs (`#1706`–`#1709`)

Four sentences stopped being true and were corrected rather than reworded: the `0.33.0` section
(#1706), the approvals bullet, which now describes the three answers and what a reload does
(#1707), `TODO.md`'s "what is next", which named a version it had already shipped (#1708), and the
honest-state paragraph, which capped release binaries at a tag (#1709).

## [0.33.0] — 2026-12-12

A quiet release in size and not in behaviour: three issues that all exist because the interfaces
were the one part of the product with no setting, and a config shape that moves three times, from
**23** to **26**. Every key
added here defaults to exactly what shipped before it, so an upgrade changes nothing on screen
until the file asks.

### One approval per `execute_code` execution, naming what it may call (`#1639`)

The issue's premise did not survive recon: a script was never offered fifty approval cards, it was
**refused the first time** it reached anything gated, so a composition that needed `shell` or
`patch` could not exist at all. The fix is a bounded licence granted up front, not a quieter gate.
`[tools] compose` (default `read_file`, `search_files`, `shell`, `write_file`, `patch`, nested
`execute_code`, `skill_view`, memory recall) is what the one card grants; inside it a tool runs
without asking again, outside it the call is refused and the script carries on with an answer that
names the tool, the grant and the reason — and says a retry cannot change it. Durable state
(`skill_manage`, `cronjob_manage`, `question`, `speak`, `transcribe`, `delegate`, memory writes) is
never granted and is dropped from the list with a sentence from `config check` rather than failing
the file. A licence only exists if a **person** answered the card, so `execute_code = "allow"` and
`/yolo` hand a script nothing, and `shell` gets its own line on the card. The bridge also bounds one
execution at 1000 calls, because `max_identical_tool_calls` never sees a script. The config shape
goes to **25**.

### A dial for how much of a tool call a surface draws (`#1626`)

The call row is wanted, so it stays the default — but it was the one part of the transcript with no
quiet setting at all. `[cli] tool_display`, `[web] tool_display` and `[gateway] tool_display` now
take the same three words `reasoning_display` takes: `folded` (the default, byte-for-byte what every
surface drew before), `full` (the call plus the arguments the model actually wrote — under the
terminal's row, open in the page's card, in the phone's block), and `hidden` (no call row at all).
Hiding is a display choice and never a deletion: every call is still recorded and `eclipse sessions
show` still prints it, which is the promise `reasoning_display = hidden` already made. Two details
matter in practice: a hidden verdict goes with its call, because a `✔ 12 lines` under nothing is a
sentence about something you never saw; and a lane that hides calls keeps the model's own
commentary. `full` never repeats an argument the call already draws as a block — a command, a
written file — and `folded` still sends no arguments to Telegram at all (`#166` stands). There is no
per-session key, unlike `/reasoning`: a call row is not something you ask to see mid-run, and a row
already printed cannot be unprinted. The config shape goes to **26**.

### A repeated call is stopped before it can spend the run (`#1632`)

The malformed-call guard only ever saw calls that could not be used at all, so a model that kept
asking a perfectly valid question — same tool, same arguments, same answer — burned turns with
nothing to stop it. `[agent] max_identical_tool_calls` (default **3**, `0` = off) counts one call
repeated unchanged in a row, arguments compared after the JSON is normalised, so re-spacing or
re-ordering the keys is still the same call. At the threshold the run tells the model, in the
transcript, that the answer will not change and to try something else; at twice the threshold it
stops, and a child run (`delegate`) carries the same guard. The config shape goes to **24**.

## [0.32.0] — 2026-12-11

A release about what happens *after* an edit. Three new sections — `[tools] format`,
`[tools] diagnostics`, `[lsp]` — take the config shape from 21 to **23**, so `config migrate` has
something to say to every existing install, and `doctor` reports which formatters and language
servers it actually found.

### An edit lands formatted, and says what moved (`#1619`)

`write_file` and `patch` used to return the model's own indentation byte for byte, and the first
thing with an opinion about it was `cargo fmt` inside the gate — one red gate, a model round trip
spent re-indenting, and clippy's real findings never printed that round. A `format` module now
decides what formats a file and runs it inside the edit lock, after the write and before the
sentence, bounded at 10 s. The command is argv with a literal `$FILE`, never a shell string: the
project's own `format` array from `.eclipse/environment.json` first, then a built-in table
(rustfmt, prettier, biome, clang-format, ruff, gofmt) where each entry has a *requirement* the
project must show — an unmet requirement is silence, and `(no formatter for .md)`. `format: []` is
the per-project opt-out, `[tools] format` (`auto`/`off`) the blunt switch. A formatter never fails
an edit: a non-zero exit puts the pre-format bytes back and says so in a sentence. `lines_changed`
is counted line by line, because reformatting moves the anchors the model's next `patch` depends on.

### The project's own build, asked what this run's edits broke (`#1620`)

`diagnostics` runs the workspace recipe's `build` phase and reports only the findings it locates in
files **this run** wrote: errors first, twenty per file, a 12 KB block, `…and N more`, escaped and
fenced because a compiler's output is untrusted text. The same check runs once at the end of a run
that wrote files, bounded at 20 s so a turn never waits for a compiler. The run's write ledger moved
into `RunScope::writes`, so the tool and the gate judge one list instead of a copy that could drift.
A recipe this run wrote is reported and never executed; the command a recipe names needs the consent
`[tools] shell` already gives it.

### LSP: a write's verdict, inline when it lands and deferred when it does not (`#1621`)

`crates/eclipse-core/src/lsp/` speaks LSP by hand — `Content-Length` framing that counts bytes and
skips a header block with no length rather than guessing, one child per client with a writer draining
into its stdin, responses routed by id, `publishDiagnostics` per URI, a 4 KB stderr tail and
`kill_on_drop`. One client per `(server, root)` where the root is the nearest project marker, so
sibling worktrees are two roots and a multi-root server attaches the second through
`workspace/didChangeWorkspaceFolders`; a broken pair is named once and left alone for
`broken_retry_seconds`; idle clients are reaped with a real `shutdown`/`exit`.

`write_file` and `patch` then hand the text they replaced and the text they left to the hook *after*
dropping the edit lock. The check is submitted rather than called: a verdict inside `wait_timeout`
(80 ms) rides in the edit's own result, anything slower is held as a note the runtime drains onto the
next tool result or the turn's closing note; `wait_mode = "deferred"` waits for nothing. The verdict
is a **diff** of the pre- and post-write state, so an error already in the file is not reported as
this edit's, and a second edit of one file inherits the first's baseline instead of appending a
second note. `enabled = false` is a complete no-op — the test asserts no process starts. Nothing is
ever installed: `install_strategy` is `none`.

### A queued message can be taken back on its own (`#1633`)

The steer queue (`#646`) was bounded but not editable: a message typed into a run by mistake could
only be withdrawn by stopping the run, which also threw away the work the message was meant to
steer. Every queued bubble in the dashboard now carries a ✖, and `POST
/api/runs/:id/steer/remove` takes that one message out of the run's queue — the run keeps working
and never sees the line that was withdrawn. `Steer::remove` matches on the words rather than a
position, because the run drains from the front and an index the page computed one frame earlier can
name a different message by the time the press arrives; the text is the key `Steered` already
carries. The bubble stays in the transcript marked `not read: you took it back` — the same honest
row a stopped run leaves. The three answers are facts, not errors: dropped (`200`, with the count
still waiting), the run has settled (`404`, no queue left to take anything back from), and the words
are no longer waiting (`409` — the run read them at the boundary, or a second press got there
first). Nothing about the run is cancelled.

### The live plan reads its numbers off the tree (`#1622`)

`docs/TODO.md` described 0.30.0 at shape v19 while the tree was 0.31.5 at v23. Its head block now
names only what a reader acts on — the version, `CONFIG_VERSION`, MSRV — and points at the commands
that measure everything that moves with every commit, instead of carrying a snapshot that is stale
by definition. The open-queue paragraph loses its range and its count and points at GitHub, in both
places it made the claim.

## [0.31.5] — 2026-12-11

### `/restart`: a surface that replaces the process serving it

Every other command is answered by the process it talks to; `eclipse gateway restart` replaces it, so
from a chat or the dashboard the answer used to be the one thing that could not be delivered. `/restart`
is that command on all four fronts (TUI, REPL, dashboard, Telegram), and it is built around the
ordering: the line or the card lands, the turn ends, the session lock is released, and only then does
`systemd-run --user --unit=eclipse-restart-<short> --collect` do the work. A child of the gateway dies
with the cgroup it is supposed to replace, so `setsid`/`nohup` are not a detach here — and a box with
no `systemd-run` or no user manager is told exactly that instead of being promised a line that could
never come. There is no `--system` fallback: root's decision, not a slash command's.

The card states the cost before it acts, counting the turns that are live and saying they are dropped;
on the dashboard `verb::serve` only mints a token, and `POST /api/maintenance/:token` is the only thing
that queues — spent before it acts, so a card cannot be pressed twice. Telegram's press rides
`Pressed::after`, awaited *after* `editMessageText`, never before. The binary about to restart leaves
`state/maintenance.last`, and the gateway that comes up spends it once and posts one line to the front
that asked (`back on 0.31.5 — restarted in 4 s`); a marker from another build, or older than ten
minutes, is thrown away silently rather than announcing a version this gateway is not running.

The page waits instead of looking dead: it paints `the gateway is restarting`, polls `/healthz`,
reconnects by itself and names the version it came back on. The run in flight is drawn as interrupted,
not lost, and the approval and question cards the dead process left have their buttons taken off —
a card that can only answer `no longer live` is the defect, not the refusal it eventually sends.

### `/upgrade`: the command that holds the lock cannot wait on itself

`eclipse upgrade` refused whenever any session lock was held, and a slash command executes inside a
turn that holds one — so `/upgrade` would have refused itself on every invocation. The two halves are
now separate and cost differently. `check` is the read half and takes no card at all: `upgrade --check`
deliberately does not take the lock, so a chat or a terminal can ask mid-turn and be answered in
words. The apply half queues `eclipse upgrade --wait-for-idle 300` in a unit of the same shape
`/restart` uses, and waits for the runs in flight instead of refusing — bounded, and it never overrides
a lock, because the lock is what keeps a session from being written by two processes. A refusal that
does happen names the session and its holder.

Each front says the thing only it owes: a terminal keeps the binary it was started with, the dashboard
keeps the page it was served with until it is reloaded and then reconnects itself, and a chat gets the
one line on the way back, `back on 0.31.5 — upgraded in 38 s`, because the marker carries the verb.

### A written file is drawn, and a call being written says so

`write_file` on the dashboard showed nothing: the call row named the tool and the file, and the content
the model had just written appeared only as a tool result. It is drawn now — as a diff, so a first
write in a fresh project is a `+` block rather than a silent success — through the same
`diff::of_write` the other three surfaces read, and a call that is still streaming its arguments says
so instead of waiting for the closing brace.

## [0.31.4] — 2026-12-11

### The card's third answer, on every surface, and above the judge

The dashboard's approval card offered two answers, so a task that edits one file twelve times cost
twelve clicks — and the twelve cards of `#1603` were exactly that. The terminal has had the middle
answer since it was written (`Choice::{Once, Session, Deny}`), and a Telegram chat has had it as a
button; the dashboard did not, and its POST was a bare boolean (`#1607`).

The card now offers `Allow <tool> for this run`: this call and every later call of that tool in the
same run, then the next turn asks again. The set lives in `Approvals.allowed`, keyed by run id, and
`RunScope::drop` takes it with the run's pending cards — nothing is written to config, the rule
`/yolo` follows. The waiting row's channel carries `Approval::{Once, ForRun, Deny}` instead of a
`bool`, and `POST /api/approvals/:id` takes `{"approved": bool, "allow_for_run": bool}`; a page that
posts only `approved` still means `once`.

The half that made the middle answer feel like it did nothing is on the other side of the judge.
`Agent::run_checked` wraps the front's gate in `Judge`, and every front checked its own standing yes
*inside* `decide` — which the judge reaches only after a ruling. So a person who said "stop asking me
about `patch`" still paid a consult per patch, and the model could still deny one. `Approver` now
has `allowed(tool)`, `Judge::answer` reads it first and answers `Allow` with `Decider::User`, and the
three fronts implement it: `Approvals.allowed` (dashboard), `SessionAllows` (terminal),
`chat_granted` (Telegram). The person's answer outranks a model's; a `deny` policy still never
reaches an approver, so nothing widens.

`a_standing_allowance_is_not_put_to_the_judge` holds the root,
`allow_for_run_answers_this_call_and_the_next_without_a_card` holds the run — including that the
answer dies with it, and that a different tool still asks —
`the_card_offers_all_three_answers` holds the wire, and
`the_session_answer_is_the_gates_answer_to_the_judge` holds the terminal's half.

## [0.31.3] — 2026-12-11

### A reload is not a stop

A dashboard run died the moment the page was reloaded. `#851` put the run's own `Cancel` in the
SSE body's state as a drop guard, on the premise that a reload leaves nothing to reattach with —
true, because a reload drops the `runId` — so a dropped stream could only mean nobody was reading,
and the turn stopped at its next boundary. In a real session that is a task, one tool call and a
blank answer: prompt at 15:37:32, a `skill_view` call at 15:38:35, a reload, and nothing else ever
(`#1601`).

A run's events now go into a frame log the run owns (`crates/eclipse-web/src/runhub.rs`): every
frame carries a monotonic `seq`, and the log is bounded by frame count and by serialized bytes,
oldest evicted first, with the eviction watermark kept so an attachment that missed frames is told
so instead of painting a transcript with a hole in it. `POST /api/chat` answers with an attachment
at 0 — the first paint and a reattach are one code path — and `GET /api/runs/:id/stream?since=N`
replays from a seq and then goes live. A page that reloaded can find the run without a run id,
because `GET /api/sessions/:id/run` answers which run is in flight in a session and the store row
its own message took; the pane paints `seq <= start_seq` from the transcript and the run from
there, so no row is drawn twice and the turns before it stay on screen. Rendering happens once, in
the run's writer, so two pages reading one turn cannot disagree about what it said.

A closed connection no longer cancels anything: the Stop button and `/stop` are the only stops
before the run's own iteration budget.
`a_dropped_page_does_not_stop_the_run_and_the_next_one_replays_it` drops the response body
mid-approval, reads the run back through the stream route — approval card and tool call included —
answers the approval from the new page and reads the answer to the end;
`a_closed_connection_leaves_the_run_running_until_it_is_stopped` holds the other half: the dropped
page costs the page its socket, the model call stays in flight, the chat slot stays taken, and the
Stop button's route still stops it.

### A program is not prose, and a refusal is spent by the card that answers it

One turn asked the person for fifteen approvals to build a single `index.html`: 26 KB written, a
`node --check`, a headless DOM/canvas harness that found a real tunneling bug, and then **twelve
cards in a row, one every second**, each reading the same sentence: a write to `//` was refused
earlier this turn by `execute_code`, and this call reaches it again (`#1603`). Two defects stacked.

The judge rules on a page of facts about the paths a call names, and `execute_code` got its page by
running the **prose** scanner over the program: a word carrying a `/` or a `.` is a path, so a
355-character python snippet produced eight "paths" — `re.S`, `m.group(1`, `open('…').read` — all
reported `absent`, and the harness produced seventy-two, the first of which made `//`, a JS comment,
*"a directory outside every directory this run may read"*. The judge read that page and was right to
distrust it: it escalated a file that had existed for nine seconds, then refused one. A program's
page is now built from its **string literals** (`tools::path_facts_from_literals`,
`judge::literal_paths`); `shell` keeps the prose scanner, whose targets really are words. And
because the refusal said "an arbitrary absolute path outside the working directory" without naming
one, no check could settle it — `deny` is final, so it stood. A scope claim that names no path is
now a question (`claims_scope_against_the_page`), like a `deny` that contradicts the page.

That one final `deny` then poisoned the turn. `#1271` remembers what a turn already refused so the
same write cannot come back through another carrier, and it remembered every path the refused call
named — including the file the program had only **read**. So every later `patch` to `index.html` was
"the same write", and `same_path`, which trims trailing slashes on both sides, held `//` ≡ `/` ≡
`""`. `remember_refusal` now keeps the paths a call would **write** (`write_paths`: a write tool's
`path`; a shell command's targets; nothing for a program, which the body match catches) and the entry
is dropped when the person allows the card it raised (`forget_refusal`) — the promise was "cannot run
*without* a card", and that card has been answered.

`a_program_names_its_literals_not_its_calls` and `a_comment_is_not_a_path` hold the page,
`a_program_puts_only_its_literals_on_the_fact_page` holds it end to end against a real file,
`a_program_reads_a_file_without_tainting_it` and
`the_same_effect_is_asked_once_and_the_answer_ends_it` hold the taint, and
`a_denial_about_scope_names_its_path` holds both directions of the downgrade. Also in that session
the model wrote `language: python3` as the first line of `code`, ran it under `sh`, and read
`import: not found`; a leading `language:` line is now refused with the field to pass.

## [0.31.2] — 2026-12-11

A file row painted with a hairline, and a dashboard that could not see a run it had not started. One
is two lines of CSS; the other is a read of two facts the store already had.

### A row fill is the row fill, and the hairline stays a hairline

Hovering a file row in the workspace pane painted `--rule`, the palette's `(112, 108, 102)` hairline —
the colour a fold's spine, a block's edge and the rule under a heading are drawn in. Every other row
fill in the page is `--hover`, `(34, 42, 52)`: a session row, the active one included, a `⋮` menu
item, the command menu, a settings section, the model list. Painted across a 26 px row, the hairline
is a light grey block on a dark panel, and it did not only disagree with the rail beside it — it
erased what the row exists to carry, dropping the `--faint` size, date and kind mark to 1.21:1 and the
name to 4.29:1 (on `--hover` they are 2.30:1 and 11.91:1). The row now names `--hover`, and
`:focus-visible` paints the same fill, so a reader who never hovers still has a row-level "you are
here" and not only the verbs. The verbs carry no fill of their own — the colour change is the cue, as
on the rail's `⋮` — so one surface does not hold two tokens, and the five kind colours are untouched.
`a_file_row_fills_with_the_token_the_rail_fills_with` reads both declaration blocks back out of the
sheet and compares the token rather than the colour, so putting `--rule` back fails and a list added
later cannot reach for a third answer (`#1596`).

### The dashboard sees the runs it is not running

The session list was re-read only after a turn this page had started and after its own renames, pins
and deletes, and nothing on the page could answer "is this session running". So a run started in a
terminal, by `/bg`, by a cron tick, by a bot lane or in another tab was invisible until a reload, and
an open transcript never grew while somebody else appended to it. Both answers were already on disk:
every run keeps an exclusive `flock` on `<state>/sessions/<id>.lock` for the whole turn and writes
`pid N` into it, and every reply and tool result is appended as it lands. So this adds no writer, no
socket, no SSE, no schema change and no `CONFIG_VERSION` bump (`#1595`).

`GET /api/live` is `session::held_locks(store.dir())` on the blocking pool — one `readdir` and one
non-blocking `flock` per file on a directory that may be a network filesystem, the same reason
`/api/tasks` is blocking. It answers with the holder the run wrote, and it clears when that process
ends, a `SIGKILL` included, because the lock goes with the descriptor and nothing has to notice a
death. One 3 s interval carries it, and it is the interval the panel above the composer already ran:
the list, the lock probe, the tail and `#723`'s panel read ride one clock, because two timers against
related facts drift apart. A hidden tab asks nothing, and a tick still in flight is skipped.

The list poll compares a signature — `id`, `updated_ms`, `title`, `messages` in the store's order —
and paints nothing when it is unchanged. That is not an optimisation: `refreshSessions` rebuilds
through `replaceChildren`, so a blind 3 s rebuild would close an open row menu and jump the list. A
write this page made, the archive filter and the find box still rebuild unconditionally, because they
know more than the signature does. A live session says `● running` on its row, and the bar above the
transcript — the only header left with the rail collapsed — says `running · pid 2145`.

An open transcript of a session this page is not running grows by tail: `GET /api/sessions/:id?since=N`
is answered by the new `Store::load_records_since`, a SQL bound on the store's own row numbers, so a
tick reads the two rows it needs and not the transcript. Stored messages now carry `seq` (`Message::seq`
stays `serde(skip)` — a row's address is not payload a provider is ever sent). The page appends
through the same painter the replay uses, so a row a terminal wrote looks like the row a reload would
draw; a call row it already has is updated in place rather than doubled, which is what makes it safe
to start the read at the oldest call still waiting for its result — a call's verdict is written on the
call message, and a window that began after it would leave the row holding an hourglass over its own
output. Appending goes through the transcript's own `add()`, so `#339` decides whether the pane moves:
at the bottom it follows, scrolled up it keeps the reader's place and the `↓ N newer` chip counts what
arrived. `running · <tool>` is deliberately not here — the lock says a process holds the session, not
what it is doing, and that needs a status file written on the hot path, which is its own decision.

## [0.31.1] — 2026-12-11

Two memory fixes, both found by using the thing rather than testing it. One is a wire flag the
client never sent; the other is a spelling that cost an entry.

### A retain is handed over, not waited for

`bank_retain = "settled"` posted a finished run's prompt and answer and then sat on the whole
pipeline behind it — chunk, extract with the bank's own model, embed, resolve entities, link,
store. Measured against the live bank: 0.02 s to accept, 14.1 s to finish, a 28 s median over 134
real extraction calls in one day and 107 s at the tail. All of it in front of a turn that had
already answered, which on the Telegram lane is a chat that goes quiet after the answer is
generated. The endpoint already separates the two — `POST …/memories` takes `async` — and Eclipse
never sent it, so it took the server default of waiting for completion (`#1591`). The new
`[memory] bank_retain_async` (default `true`) travels into the body, and `Bank::retain` answers
`RetainAck { items, operation }` instead of a bare count. The report stops claiming more than it
saw: with the flag on, `items` is what the bank *accepted*, and the line in
`state/memory-retain.json`, `doctor` and `problems` says the bank took the document and is
extracting it. `bank_retain_async = false` restores the verifying form at the cost of the wait. Two
consequences are documented rather than discovered: a per-turn recall can miss the exchange just
retained, and `bank_timeout_secs` no longer bounds an extraction the client does not wait for.
`CONFIG_VERSION` 19 → 20 with the v20 fixture, the catalogue row, `USER.md` and `TECHNICAL.md`.

### An edit wears the harness's own spelling

`memory patch` reads `old` / `text`; the `patch` tool in the same harness reads `old_string` /
`new_string`. A model that had just used `patch` reached for that spelling, was told it was missing
`old` — four calls running — and on the fifth dropped the replacement altogether, which was the
documented way to delete an entry. It removed the entry it had been asked to correct, read the file
back, and reported the line fixed (`#1590`, refs `#1584`). Both spellings are read now, the tool's
own first; a `patch` with no replacement is refused and names `remove` rather than deleting what it
was handed, because that failure is silent and irreversible; and the refusal a memory file gets
from `write_file`/`patch` names the `memory` tool — the prompt spells that path out, so the model
arrives there first, and the guess after a dead end is `shell`, which holds neither the lock nor
the budget.

## [0.31.0] — 2026-12-11

A release of repairs. Seventy-one findings from a full audit of `v0.28.5..v0.30.0`, fourteen of them
major, plus one defect filed while the audit was being fixed. Nothing here bends the shape of the
program the way 0.30.0 did; what changes is what it does when something is wrong. A refusal instead
of a silent success, a number instead of a guess, and a card that names what it is asking about.

### The Telegram lane

Nine fixes in one state machine (`#1503`–`#1507`, `#1520`–`#1523`). A `/new` press files the row its
card names, not whatever the chat happens to be on when the button is pressed, and a card that no
longer matches is refused (`#1503`); the grants of a conversation are cleared only once the archive
succeeded, so a store error no longer takes the permission and leaves the chat open (`#1504`).
Moving a chat forgets a standing "allow for this session" — `/resume` now clears it as `/new` did —
because it was given for the session you left (`#1520`). `/resume <n>` counts the list the chat was
*shown*, so a transcript written in between cannot renumber the choice already made (`#1506`), and a
chat with nothing in it says so instead of asking you to confirm filing an empty row (`#1507`). The
terminal reaction is a courtesy again rather than a gate on the answer (`#1505`), a long command's
approval card is clipped and says how much was cut instead of vanishing into a 400 (`#1522`), the
progress block draws its first word before the answer instead of arriving below it (`#1521`), and a
card whose message failed to send stops leaking its token (`#1523`).

### The verify gate

The gate is an execution path, so eight fixes are mostly it telling the truth. A recipe the model
restores byte-for-byte is no longer "written by this run" — `#1514` holds a run to the recipe's
contents rather than its timestamp, so the gate's own advice can be followed. A worker that said
`done` and exited slowly keeps its answer: we killed it, it did not crash (`#1517`). A consent card
names every command or names how many it cut, so nothing runs that the person did not see (`#1513`),
and a recipe can now declare the environment its commands need — `CARGO_HOME`, `VIRTUAL_ENV`, a proxy
— because a recipe's children get twelve variables and nothing else (`#1515`). Each run's generated
script has its own name, created exclusively, so two concurrent verifies cannot judge each other's
file (`#1516`); a run is "held" only once its recipe has actually run (`#1518`); a recipe corrupted
mid-run spends a retry instead of ending the loop (`#1537`); and `--json` always answers a document,
including an unreadable recipe, exiting 1 (`#1538`).

### The dashboard

The file pane's write surface was the one security finding (`#1528`): a symlink inside the workspace
was written *through*, so `notes.md -> .env` became a write to `.env` and then a `0600` chmod on it.
A symlink at the target is now refused and the reader's own refusals apply to the resolved path.
Alongside it: a stream resets the composer only while it still owns the run, so Stop keeps working
and a third concurrent turn is not allowed (`#1509`); `/reasoning` and `/status` act on the front's
agent instead of the dashboard's (`#1525`); a well-formed `session_id` the store does not hold is a
404 and starts nothing (`#1510`); a loop tick that could not be recorded is recorded as failed
instead of re-firing every sweep (`#1511`); with the workspace on another filesystem the move to the
trash is a copy and then a removal (`#1512`); a boot opens the newest row *the sidebar draws*
(`#1524`); a directory holding only entries the pane never draws needs a second word before it goes
whole (`#1526`); and removing a symlink row moves the link, not the file behind it (`#1527`).
`#1508` was closed rather than fixed: the page's count was already the count of rows it drew, so the
directory could be removed all along.

### Tools, search, redaction

A query secret that ends at an encoded delimiter or a fragment is redacted now (`#1533`), and an
unknown session is "no such session" rather than "no matches" (`#1529`). A wrong-typed argument is
refused instead of being read as absent (`#1530`), and both search modes share one byte budget
measured *before* formatting, so a small `max_bytes` still prints results and names the cap
(`#1531`, `#1532`). A subagent's approval request keeps the facts the parent recorded, so the judge
can still contradict a refusal inside a child (`#1534`), a recorded call line describes the arguments
the tool actually ran with (`#1535`), and `Fetch` refuses a non-boolean `raw` instead of ignoring it
(`#1536`).

### Runtime, stream, compaction, sessions

The SSE accumulator has a ceiling across `data:` lines, so a server that never sends a blank line can
no longer grow an event without bound (`#1541`). Compaction drops whole call/result pairs by id
rather than skipping past a second call in the same message (`#1542`), and it counts characters
consistently (`#1543`). A registry with no `shell` tool refuses a recipe instead of asking for a
consent that cannot be carried out (`#1519`). The recall line counts what went into the prompt rather
than what the bank returned (`#1540`), a bot's tab opens its newest live conversation (`#1544`), and a
flare cancelled by the parent's own Esc closes as cancelled instead of failed (`#1539`). `#1545` is a
comment: `origin` is provenance since `#1494`, and the doc says so.

### Media, wire, extensions

An attachment's derived copy is measured before it becomes the working file, so an oversized one no
longer poisons every later attach (`#1546`). Only `audio/*` counts as speech (`#1547`). A redirect is
vetted against the hop it leaves, so `http → https → http` is caught (`#1548`), and a URL's `#section`
or a `?q=a:b` is no longer read as a scheme (`#1549`). A skill directory is digested before it is moved
into place, so a digest error cannot leave an unmanaged directory behind (`#1550`, `#1551`), and an MCP
HTTP exchange is told about a cancel instead of completing a network call and an OAuth refresh after
the run it belonged to is gone (`#1552`).

### CLI and TUI

An unknown `-s` is refused before the screen is cleared and before MCP servers start, which is what its
own comment always claimed (`#1553`); a flare's session is protected from the sweep (`#1554` — the `-s`
half as reported was not a defect, and was closed with the line that disproved it). Wrapping and the
prompt window measure grapheme clusters rather than characters, so a ZWJ emoji no longer over-counts or
splits (`#1555`, `#1556`), and tables pad in cells, so a CJK name no longer shifts every later column
(`#1557`).

### Config, setup, provider

A refused `.env` value is named by its key and never quoted back — the old message printed the secret
into terminals and pasted bug reports (`#1558`). The standard preset writes `patch = "ask"`, which is
what the shipped file has always said and what the struct's own default does not (`#1561`). A `.env`
save holds a lock and keeps a line another writer added in the meantime (`#1559`), and a provider
failure redacts the credential sitting in its base URL (`#1560`).

### Loops, checkpoints, goals

A one-shot loop ends when its moment has run, instead of re-arming to the same past instant and firing
on every sweep (`#1563`). Checkpoint pruning names the store rather than a workspace that may no longer
exist (`#1562`), a goal's continuation prompt says why the last "done" was rejected by the gate
(`#1564`), and a rollback that only deletes rewrites the ledger so it stops listing files that are gone
(`#1565`).

### Documentation

Eight claims the tree did not keep, corrected: the read-only preset decides eight policies rather than
denying all eight (`#1566`), `TODO.md`'s status header (`#1567`), the three binaries `install.sh` links
(`#1568`), caveats that still described the 0.9.0 alpha (`#1569`), which commands are TUI-only
(`#1570`), the composer's five working rows (`#1571`), MCP's Streamable HTTP transport (`#1572`), and
`origin`'s six values (`#1573`). The thirteen sentences the audit deliberately deferred until the code
they describe had merged — `/resume`'s snapshot rule, the grant a moved chat forgets, the recipe's
child environment, the file pane's four new rules, the 404 on an unknown `session_id`, the boot order,
the `patch` default, `/reasoning`'s agent, and the reaction's one-attempt policy — are in this release
too.

### The identity layer

`#1584` was filed the day the audit closed. On a profile with `[memory] backend = "hindsight"`,
`MEMORY.md` was injected into every prompt under its absolute path and the model was told it owned the
file — and no tool could touch it: `memory patch` and `remove` refused with "has no edit verb",
`write_file` fenced the memory directory out, and `read_file` refused the path. A stale line stayed in
every turn while the correction went to a bank the prompt never reads. `add` still follows the backend,
because that is where a new fact belongs; `patch` and `remove` now edit the file through the same lock,
budget and atomic rename the `file` backend uses, a banked `list` prints both layers, and `read_file`
can open the path the prompt names. The write root is unchanged on purpose: the memory verbs are the
only writer, because `shell` and `write_file` would bypass both the lock and the character budget.

## [0.30.0] — 2026-12-11

The session model changed shape, and one decision was reversed on purpose. A Telegram lane holds a
pointer per chat (`(bot, chat) → session id`) instead of deriving the bot's single row, so a
conversation started on one front is reachable from the others: `sessions list`, the `/resume` picker
and the dashboard sidebar carry a lane's rows, badged `[bot · name]`. The reversal is **the front
decides who answers** — `origin` becomes provenance — so a `bot:` transcript read in the dashboard
runs on the dashboard's agent. The Bots tab follows it: `open` is `read`, and nothing there mints a
conversation. `-s` with an id the store does not hold now refuses at boot instead of opening an empty
session under a stranger's id.

### Changed

- **The front decides who answers; `origin` is provenance.** This reverses `#509` on purpose
  (`#1494`). A `bot:<name>` row opened in the dashboard now runs on the dashboard's agent — its
  instructions, memory file and skills — and a `native` row continued from Telegram runs on that
  bot's, because a conversation is continued by the front it is continued from, not by whoever
  happened to write its first message. The row still records where it came from: `sessions list`,
  the `/resume` picker and the dashboard sidebar now include a lane's conversations, badged
  `[bot · nox]` instead of hidden, and the Bots tab still groups by `origin`. The consequence to
  know about: a `bot:` conversation read in the dashboard answers with the dashboard's
  instructions, and its `/model` and `/compress` act on the dashboard's agent.

- **The Bots tab's `open` is now `read`, and nothing in that pane creates a conversation** (`#1494`).
  `POST /api/bots/<name>/open` returns the conversation the bot is on and `null` when it has none, so
  a bot that has not spoken says where its first one comes from instead of being handed an empty row.
  `clear` files the conversation away and leaves the next one to the lane, `rename` answers 409 when
  there is nothing to name, and the button was relabelled because the dashboard answers what it
  opens — the bot answers its own turns on its lane. The empty rows those open/clear cycles used to
  leave behind are what made the pane read `0 msgs · 7 conversations`.

### Added

- `(bot, chat) → session id`: the Telegram lane holds a pointer per conversation instead of deriving
  the bot's one row, so a chat can be moved onto a conversation the CLI or the dashboard wrote and
  the next message continues that transcript. `/resume` on the lane answers a numbered list (`1..N`
  of the stored conversations, with age, size and id) and `/resume <n|id>` moves this chat; the
  pointer is written down, so it survives a restart, and a DM and a group with the same bot keep
  their own. `/new` pointed at somebody else's conversation drops the pointer and archives nothing —
  filing is only ever done to the lane's own `bot:<name>` row (`#1494`).

### Fixed

- `eclipse -s <id>` refuses an id the store does not hold instead of opening an empty session with
  that id in the header. The refusal is one line, exits non-zero, and carries the full id, the
  sessions directory it searched and the two commands that find the right one; when one row is
  close it names it (`did you mean 1796939987426-1677740-6 (…)`), matched on the tail of the id,
  the millisecond stamp, or a title holding what was typed. The first message typed into the blank
  screen used to mint a `native` row under the id that found nothing, filing a conversation under
  someone else's session (`#1495`). The startup block prints the session id in full rather than
  eight characters of the tail, so it can be compared with the id that was typed.

## [0.29.2] — 2026-12-10

### Fixed

- `/new`'s confirmation puts `✅ Start a new session` and `⛔ Cancel` on one row — one decision, the
  gate's shape (`#1095`) — and the read-out that replaces it is a message, not a card: no token, no
  slot, no live `✖ Close` whose only job was deleting a message Telegram deletes on a long press
  (`#1480`).

## [0.29.1] — 2026-12-10

### Fixed

- The Telegram lane's `/new` confirmation is a card in the lane's own grammar — a `🆕` header,
  `✅ Start a new session` / `⛔ Cancel` — and the read-out that replaces it is a welcome card with
  its type glyph, a blank line after the header and the facts under it. It ends there: the welcome
  no longer offers a `Models` step, so approval is the whole interaction, model choice stays
  `/model`'s job, and the picker's bare `model: … config.toml is not touched` line is out of that
  flow (`#1476`).

## [0.29.0] — 2026-12-10

The 0.28.5 audit sweep: 82 issues filed against one tree and closed in sixteen batches, one of
them critical. Nothing was added. Every change is one of three things. A surface that said
something the tree did not do — `eclipse mcp` offered for a command that needs a subcommand, a
page that said no crate is on crates.io while all four sat there at 0.28.5, a `title` role denied
in one paragraph and documented forty lines above it. A guard that could be walked around — `..`
in an upload name, `javascript:` in a link target, a password in a URL that redaction refused to
parse, the parent's whole environment reaching `/bin/sh -c`. And a confirmation that reported
something other than what happened: a count of rows drawn rather than rows compared, an entry
named as changed that had not been touched, a signal-killed child read as a pass.

Three findings were the same shape — the thing that exists to stop this lets it through. The
dashboard upload route confined a *directory* and then joined the browser's filename onto it
(`#1432`); the blocking verify gate could leave its retry loop with the code still failing
(`#1377`); and a plugin's `[[hook]]` ran whatever `[plugins] trust` said, which is nothing, so an
untrusted manifest's `before_tool` guard executed unasked (`#1385`).

### Security

- An upload's filename is resolved, canonicalised and then checked against the upload directory
  before anything is written, and `remove_path` no longer resolves against every read root — the
  two directions of one bug, a write route reaching the attachments store and the lane
  directories (`#1432`, `#1434`).
- `md` refuses a link target whose scheme is not `http`, `https`, `mailto` or relative, so
  `javascript:` and `data:` no longer leave the renderer (`#1404`). This is hardening for a
  published `eclipse-core`, not an XSS fix: no surface in the tree turns a target into an `href`.
- Redaction answers a URL with empty userinfo (`https://:token@host`) by scrubbing the secret
  instead of refusing the address, so the password stops reaching logs and error messages
  (`#1425`); `bank_url` and the audio `base_url` in a config load error go through it, and the raw
  query and fragment that put the token back are gone (`#1418`).
- The shell exec path spawns with the sanitised child environment instead of inheriting the
  parent's, so provider keys and `GITHUB_TOKEN` no longer reach the test command a recipe asked
  for. The allowlist is the fix, not a regression: a project that needs a variable names it in its
  own recipe. `PATH` still resolves, which keeps `cargo`, `node` and `python3` findable under a
  systemd unit (`#1378`).
- `[[hook]]` gained the `policy` field the plugin tools already had. A hook has no approval card —
  it runs around somebody else's call — so `[plugins] trust` is the consent and `policy` can only
  narrow it: an untrusted `before_tool` hook refuses the call it was guarding, and an untrusted
  `after_tool` hook says on the tool's output that it did not run, because a redactor that quietly
  stops redacting leaves the secret in the text (`#1385`).
- The `read-only` setup preset decides all eight tool policies rather than four, and only
  `read_file` is left on `allow` — the other seven are `deny`. `patch` was on `allow` and
  `script`/`execute_code` on `ask`, so a user who chose the preset for its name could still have
  the tree edited and arbitrary code run with one `y` (`#1439`).

### Verify

- In `Gate::Block` mode the retry loop's exit conditions were wrong: a model whose code failed
  `test` could leave the loop with the code still failing. A run that has already been read
  against a declared recipe now carries that fact beside its attempt count, so a recipe that
  appears after the first attempt is the answer the gate asked for and not a retry
  (`#1377`).
- The gate is raced against `cancel.cancelled()`, and a `Decision::Notify` verdict no longer
  appends prose to the text the model sees — the sentence has its own event, and `text` stays what
  the reply was (`#1421`, `#1422`).
- A signal-killed worker child has no exit code, and `exit.filter(|c| *c != 0)` therefore read a
  kill as success — a crashed worker could be recorded as a pass (`#1373`).
- `verify --json` answers with the JSON object *and* the exit code from one value when
  `environment.json` will not parse, instead of a plain error (`#1376`); the module doc no longer
  claims a refusal `run()` has not made since `#1295` (`#1380`); an abnormal start-server exit
  during the test phase is surfaced rather than merely noted (`#1379`); and static-HTML detection
  matches the `<script` tag instead of entering on `<script src=…>` (`#1375`).

### Agent, loops and scheduling

- A tick whose agent could not be resolved returned before writing its record, so it re-fired on
  the next sweep; `goal_turn` shared that early return, so the fix covers both and a goal now
  spends the failed turn against its budget (`#1435`). `loop_tick_end` was handed a `now` captured
  *before* the turn ran (`#1436`).
- `State::record` mutated `fired`, `failures` and `note` on a record that was no longer `Running`,
  and the two callers that could see it saved the copy they had read — putting `Running` back on
  disk over a `/loop stop`, after which the loop came back and kept firing (`#1390`).
- `restore` aborts entirely when its "before rollback" snapshot answers "no changes since the last
  snapshot", which is the state a rollback is most often wanted in. That answer is now "nothing to
  snapshot", not a failure (`#1364`).
- A `daily`, `weekly` or `once` schedule takes the shortest prefix of the line that parses, up to
  three words, so `weekly mon 09:00` works instead of being refused (`#1389`); `gate` matches
  case-insensitively like every other verb (`#1388`); `expand_tilde` handles `$HOME/` as its doc
  claimed, in the tick as well as at validation (`#1367`); `Registry::finish` no longer overwrites
  `task.last` with the detail line (`#1368`); and `rev` uses the directory under inspection as
  git's cwd instead of the workspace (`#1365`).
- `fit()` drops Session Log lines one at a time, so a `Kind::Call` could survive its result — the
  model reading a tool call with no answer, or an answer to a call it never made. The walker
  assigns the pair and the trimmer drops or keeps it as a unit (`#1402`). `ImagePart::from_data_url`
  checks the encoded length before decoding (`#1398`), `Elide` stops mixing character counts with
  byte offsets (`#1401`), and `Contextbar::bar` handles `width == 0` (`#1399`).

### Storage and config

- `import_legacy` opens `BEGIN IMMEDIATE` instead of taking a lock upgrade after its first INSERT
  (`#1395`); the atomic rename fsyncs the parent directory, which is what the module doc already
  claimed (`#1429`); `SessionStore::delete` finds attachments that live beside another root
  (`#1396`); `Store::keep` budgets, applies `0600` and touches the derived copy (`#1397`); and a
  platform that cannot probe locks no longer reports "not locked" while still scanning stale ones
  (`#1400`).
- A relative `store_root`, `workspace_root` or `plugins_dirs` is resolved against the home rather
  than the process's cwd, and a `workspace_root` with no key still returns the cwd on purpose — a
  shell in a project expects that (`#1419`).
- `save_dotenv_var` verifies the result still loads on a copy and then renames, instead of writing
  over the live file first (`#1420`).

### Provider and wire

- `download` vets every redirect hop before requesting it, not just the first URL. The first URL
  stays unvetted: it is the address the release document published or the mirror its owner
  configured. A LAN mirror that redirects to another LAN host now fails; one that serves the asset
  directly is unaffected (`#1424`).
- `SseParser::push` has a ceiling, and the caller refuses the turn when it is reached rather than
  silently shortening a reply (`#1423`).
- `ReplayProvider` honours a non-empty patch instead of ignoring it, and overrides `can_see()` so a
  replayed vision turn does not degrade (`#1408`, `#1409`).

### Tools and extensions

- `delegate` hands the child a scoped approver rather than the parent's raw one (`#1372`);
  `run_command` kills the process group on cancel and drop, not only on timeout (`#1384`); an
  out-of-process cancel reaches `run_state`, so a flair closes as cancelled instead of failed
  (`#1366`); `search_content` honours the byte budget in `per_file` mode (`#1369`); `speak_bytes`
  cleans up its `.part` temp file when the write fails (`#1370`); and `plan` refuses a non-boolean
  `merge` instead of coercing it to false (`#1371`).
- A later plugin's tool wins a name collision instead of leaving the earlier one reachable
  (`#1383`); `RequestPatch::merge` keeps `later.tool_images` (`#1382`); `install()` rolls back
  placed directories when a later step fails (`#1386`); and the MCP (re)connect handshake answers
  cancel instead of waiting out its backoff (`#1426`).
- `mime_for` stops calling an ADTS AAC frame `audio/mpeg` and knows the audio types it was missing
  (`#1405`); `speak_bytes` sniffing no longer depends on a loose `response_format` comparison
  (`#1406`).

### Display, CLI and install

- `readout`, `fitting`, `prompt_rows`/`split_at_cells` and the approval summary all measure
  display width, summed per grapheme cluster, instead of `chars().count()` — one unit in every
  place that pads, truncates or wraps, which is what non-ASCII and emoji needed (`#1411`, `#1412`,
  `#1413`, `#1416`). `Progress::piece_clipped` no longer underflows `room` when the header is
  exactly the room (`#1410`).
- `Overlay::Question` and `Overlay::Picker` route `ctrl-c` instead of swallowing it, and a
  question declined on the way out is answered as declined rather than closed unanswered
  (`#1414`). `Panel::counts` counts the flares its own section shows (`#1393`).
- `[cli] markdown` no longer emits escapes on a non-TTY stdout — a setting can turn rendering off,
  it cannot turn escapes on, which `docs/USER.md` already said (`#1415`).
- A second `SIGINT` leaves through the normal path instead of `process::exit(130)`, so `Drop` runs
  and the approval state is restored (`#1417`); `update::snapshot` uses the memoised `behind`
  rather than forking git on every dashboard poll (`#1431`); and `install.sh --uninstall` applies
  the same `state/install.json`/`config.toml` ownership test the purge path uses before removing
  binaries it did not create (`#1444`).
- The entry-count confirmation compares against what the page could have drawn — the filtered,
  capped set — instead of the raw row count (`#1433`); a `/model` command in a `bot:<name>`
  conversation moves that conversation's agent (`#1437`).

### Memory and verdicts

- `mutate` names the entry it actually changed rather than the file's last one (`#1427`); a
  transport timeout quotes the deadline the call ran on, not the configured one, so a `reflect` no
  longer reports the wrong number (`#1428`); and a 200 with no `items_count` is reported as what
  came back instead of inventing "N items written" (`#1430`).
- The judge keeps the ruling it made when it escalates instead of building a fresh pending
  (`#1381`); `path_token` keeps extensionless filenames, so `contradicts_facts` checks a `Makefile`
  or `LICENSE` the model claimed to read (`#1374`); a verdict locates the bracket that closes after
  the byte count rather than splitting on the first `(`, so `screenshot (1).png` parses (`#1392`);
  `search_verdict` says there were no matches instead of returning an empty string (`#1391`); and
  `Report::summary` includes `Kind::Memory` in the per-kind breakdown it was already counting
  (`#1407`).

### Docs

- Five claims the tree disagreed with, corrected: the crates *are* on crates.io (`#1440`); the
  suite runs on stable and 1.95 builds the workspace with the test and example targets (`#1441`);
  there are cgroup v2 limits and they are what stops a double-forked daemon (`#1442`); the `title`
  role exists and sessions are auto-titled (`#1443`); and the MCP list is `eclipse mcp list`
  (`#1445`). The read-only preset's eight policies, the inert `markdown = true` example and the
  `[[hook]]`/trust paragraph came with them.

Three findings did not reproduce and were closed without a code change: `#1438` (a pty master
write does not block on a full buffer — the kernel drops the bytes), `#1394` (`rusqlite` already
sets a 5 s busy timeout inside `Connection::open`, so the pragma order never had a zero window),
and `#1387` (nothing reaches the rename in `place()` and then fails the digest — `copy_tree` and
`verify` refuse the same tree two statements earlier).

## [0.28.5] — 2026-12-10

The release that ends the attachments chapter: a file a turn was handed is a file the agent can
open, a drop is routed by kind instead of refused, the store lives under the workspace where the
pane and the terminal can reach it, and the pane previews, filters and can write behind a key it
names. Two things it says about itself were wrong and are fixed with it: a retain that times out no
longer reads as an outage, and `[attachments] dir` no longer means a folder outside the workspace.

### Docs

- `docs/TODO.md` is the live plan again, and the record moved to `docs/HISTORY.md`. The file had been
  patched at the head (0.28.0, sizes, test count) while its middle stayed at the 0.13.4 cut: `Now`
  announced a release fifteen versions old, *The audit backlog* listed 12 majors as open that are
  all closed (the tree has no open issue at all), and `Later` still called audio "nothing" after the
  `[audio]` lanes shipped. 2 472 of its 2 888 lines were the M1–M27 milestone record and the audit
  sweep — a finished history sitting in front of the queue, which is why the queue stopped being
  read. The milestone record, its `state` sections and the audit sweep now live in
  `docs/HISTORY.md`, moved verbatim, and `TODO.md` is ~260 lines: where the tree is, what exists, the
  five most recent releases, the later list, the loop, the release recipe, and the decisions.

### Attachments

- A relative `[attachments] dir` is under the workspace, not under `~/.eclipse` (`#1360`). The store
  moved into the workspace in `#1349`, but a relative value was still anchored at the Eclipse home by
  `#1338`'s rule, so `dir = "attachments"` — the spelling the catalogue's own default suggests — put
  files in `~/.eclipse/attachments/`, a folder the file pane and the terminal do not look at. The
  base is decided in one place (`Config::store_root`: `[tools] workspace_root`, else
  `<home>/workspace`), an absolute `dir` is read as written, and `dir = "attachments"` is now the
  same folder as leaving the key out.
- The catalogue says what the code does (`#1360`): the settings pane's line for `attachments.dir`
  claimed the default was `<state_dir>/attachments` for two releases after it changed. A fresh install also ships the
  line with its value — `dir = "attachments"`, live — where it used to write `# dir =` with no value,
  a setting that promised nothing and resolved to the Eclipse home if a person uncommented it.
  `ensure_layout` plants `workspace/attachments` instead of `state/attachments`.

### Memory

- A retain that times out is no longer reported as a bank that "did not answer" (`#1358`). The bank
  was healthy, a retain on it took 20.019 s against the 20 s `[memory] bank_timeout_secs`, and the
  document was stored — but the client hung up 19 ms early and wrote a ledger line that read as an
  outage, because `reqwest` prints a timeout and a refused connection the same way. The timeout now
  says how long it waited, names the key, and says what a timeout means: the request was abandoned
  from this side, so a bank that was busy with it may still have stored it. A refused connection
  says nothing is listening at that address, which is a different place to go looking. `ready()`
  says the same three things, because `doctor` reads it.

### Agent

- A file a turn was handed is one the agent can open (`#1348`). A picture's original is kept in the
  attachments store and the turn's message prints its absolute path, and every reader refused it —
  `read_file`, `view_image`, `transcribe` and the dashboard's file routes — with "outside the
  workspace"; on a real turn `view_image` was called on exactly that path and answered with that
  sentence. Readers now take a list of roots, the workspace first and then the store and a lane's
  inbox, and `write_file`, `patch` and `speak` keep the single write root, so an attach's original is
  readable and not replaceable. One rule, `tools::confine`, resolves each root; a refusal names every
  directory it searched and the root it left.
- A dropped document, archive or video is an attachment now (`#1349`). The composer had one door for
  pictures and nothing else: an `.mp3` came back as "is not a picture; the drop carries image/png,
  …", and a PDF had no kind to travel as at all. A drop, a paste and every picker now route by kind —
  picture, audio (transcribed through `[audio] transcribe`), text read here under the 64 KiB rule, and
  everything else as a new `file` kind that the server writes into the attachments store while the
  turn carries one line with the name, the type, the size and the path. Never the bytes: a 20 MB
  video inlined as base64 would be 27 MB of text re-sent with every later turn of the session.
- Attachments live under the workspace now (`#1349`): `[attachments] dir`, else
  `<workspace>/attachments`, and `<home>/workspace/attachments` when `[tools] workspace_root` is
  unset, so the dashboard and the terminal agree on one folder. The old `<state_dir>/attachments` was
  a directory nothing but the agent could reach — the file pane, the terminal and every file tool
  refused it — so a person could attach a PDF and then not open it, download it, replace it or see
  what the model was given, which is the opposite of what the workspace pane exists for. A
  `.gitignore` holding `*` is written beside the session folders, so a project's `git status` stays
  clean; deleting a session removes its files through the configured path, not a guessed sibling.

### Dashboard

- The workspace pane draws a close control like every other card's, opens at a width the person can
  drag to half the window, and gives each row a mark, a date and a humanised size (`#1350`). The
  pane's button carried no rule at all, so it drew as the browser's own grey box beside the gateway
  card's faint glyph; the column was 300 px for ever; and a row was a name and `743948 B` with one
  verb behind it, which was the click. `GET /api/fs/list` carries `mtime` and the resolved root now,
  so a row can say `08:12`, `yesterday` or `Dec 5` — and the header names the directory and counts
  what is in it.
- A file's name is drawn in its kind's colour — directory, picture, audio, video, code — from the
  same palette table the terminal reads, and everything else keeps the body colour (`#1350`). A mark
  beside the name says the same thing, so the kind survives a greyscale screenshot and a colour-blind
  reader, and the size and the date stay faint: the right-hand columns still have to read as columns.
- The pane previews a file and can write, behind a key of its own (`#1350`). A click draws a picture,
  reads text up to 256 KiB, and says how big anything else is instead of drawing mojibake; download
  and copy-path sit beside it, a filter box and a refresh under the header. `[web] files_write` is
  off by default: with it off no upload or remove control is drawn and both routes answer with the
  key's name; with it on an **↑** puts a file into the directory the pane is showing and a row's
  **✕** moves it to `<state>/trash/<timestamp>/` — never an unlink, so a misclick costs a search
  rather than the file. An upload does not replace an existing file unless told twice, and a remove
  refuses the workspace itself, `.git`, a secret file, a hidden root and an unconfirmed directory.
  `CONFIG_VERSION` 17 → 18.

## [0.28.4] — 2026-12-10

### Agent

- An attached picture is kept on disk whatever its size (`#1338`). A picture already under the
  1.5 MB wire target was passed through and never written, so `~/.eclipse/state/attachments` stayed
  empty for every screenshot: a folder the docs name and `[attachments] max_total_bytes` prices
  existed only once a photo big enough to need a separate copy arrived, and the only copy of that
  screenshot was the base64 in the session store — which is not a file a tool can be handed. Every
  attach now lands under the store, and the turn's own line names its path ("This is the original"),
  as a photo's already did.
- The attachments folder is part of the layout from install, and a relative `[attachments] dir` (or
  `[sessions] dir`) is taken under `~/.eclipse` instead of under whichever directory the front was
  started from (`#1338`). `dir = "attachments"` meant `$HOME/attachments` to the gateway and
  `$PWD/attachments` to a shell — one config, two folders, and nothing said so.

### Memory

- The answer no longer waits for the bank (`#1344`). A settled retain was awaited inside the turn,
  so the dashboard held the stream open for the bank's 7–16 s after the reply was painted — and a
  page closed once the answer looked finished ended that stream, which cancelled the run, which
  killed a bank request the bank had already received. One live session recorded *"nothing was
  sent"* 0.4 s before the bank finished storing it. On the dashboard and the gateway the write is
  now a task of its own that nothing the page does can cancel; the CLI and cron still wait, because
  their process ends with the turn. The recorded sentence says `the write may not have landed`
  rather than claiming nothing was sent.

## [0.28.3] — 2026-12-10

### Dashboard

- The gateway's card opens upward, over the transcript, from the row it hangs from, and scrolls
  inside the window when a gateway has enough lanes to make it tall (`#1336`). It hung from that
  row's bottom edge, and that row is the last one above the composer: a six-row card landed on the
  composer and the bottom of the window, so `Address` and `Up` were readable and the restarts, the
  lanes and the foot were cut off.
- A message folds at ten lines, never on a single line however long it runs, and a folded turn keeps
  its first line on the summary (`#1339`). The fold fired at six lines *or 160 characters* — the
  composer chip's limit, which answers a different question about a different box — so an ordinary
  two-sentence turn, and even a one-line 196-character question, disappeared behind `1 lines · 196
  chars — click to read`.
- A plan whose every step is done or cancelled draws no section, so no `plan 5/5` line is left above
  the composer once the work is finished — in the served page and in `/activity` alike (`#1337`).
- The panel above the composer re-reads itself every three seconds while a session is open and the
  tab is visible, instead of only while this tab owns a run (`#1337`). A step marked done by the
  gateway, a bot, a shell or another window carries no event to this page, so the panel used to keep
  the old count until someone reloaded.

## [0.28.2] — 2026-12-09

### Dashboard

- The gateway's health is a dot beside the session toggle, and the detail is a card behind it: green
  when every lane is attached, amber when one is retrying or has gone quiet, red when one has failed,
  with the address, uptime, restart count, one row per lane and its last answer, and the error in full
  underneath (`#1332`). The one-line sentence it replaces sat in the composer's row, competed with the
  readout, was ellipsised exactly where the interesting half lived, and said "polling 4s ago" and
  "retrying, getUpdates timed out" in the same grey.

## [0.28.1] — 2026-12-09

### Agent

- A bot's agent no longer builds a second plugin registry: `Agent::for_bot_on` takes the registry
  the process already has, so a gateway with one declared bot stops running two full sets of every
  `[[mcp]]` server — two initializes, two copies of each schema, two `docker exec` sessions into
  whatever container a server fronts — and a settings write restarts one fleet instead of N+1
  (`#1325`).

### Dashboard

- A session's row in the rail is one line, whatever its title costs: the name is ellipsised and the
  whole title travels in `title=`, in the markup the server prints and in the row the page rebuilds
  (`#1323`). A long name used to wrap to three rows, which made the list unscannable and left the
  `⋮` sitting beside a paragraph instead of a name.
- The page says what the gateway is, in one quiet line above the composer: `gateway up 37m ·
  3 restarts · telegram polling 4s ago · dashboard live`. `GET /api/status` answers from what the
  process already knows — its own clock, what systemd said about restarts at startup, the lanes it
  started — and a lane writes its own row from the thread that polls, so a wedged Telegram poller is
  a word on screen instead of a line in the journal. Anonymous callers get `/healthz`'s one word;
  a missing unit reads `restarts unknown`, never `0` (`#1324`).

### Terminal

- `[cli] mcp_startup` decides what the interface prints while it starts your `[[mcp]]` servers:
  `lines` (the default, and exactly what every earlier release drew), `summary` (one line,
  `mcp: 4 servers, 92 tools in 2.1 s`) or `off`. A server that failed is named in all three, so a
  quiet boot can never make a broken server look like a fast one (`#1322`; `CONFIG_VERSION` 17).
  The sink now carries a structured note instead of a finished sentence, which is what lets a front
  end say less without parsing its own text.

## [0.28.0] — 2026-12-09

### Context

- The verbatim tail is bounded by a token budget as well as by a count of turns. The new
  `[context] protect_last_tokens` defaults to a quarter of the window in force; `0` means "no
  budget" and behaves exactly as 0.27.0 did, so an old config cannot get worse by being old. Six
  tool-heavy turns can cost more than the whole rail, which is how a request used to reach the
  provider already over budget and come back refused instead of compacted. Inside the tail a tool
  result over 2 000 estimated tokens is sent as its head and its tail with a marker naming the
  omission, and `eclipse context show`, `/compress` and the `# budget:` line say what the tail
  spent against what it was allowed (`#1315`; `CONFIG_VERSION` 16).
- **A choice, stated:** the shipped default is a **quarter of the window** (the issue's suggested
  number, and Max has not asked for another). It is a share, not a fixed value, so it follows
  `window_tokens` and the endpoint's advertised window instead of assuming a size.

### Approvals

- A judge that answers `escalate` for everything is now visible instead of silently costing a card
  per call. `eclipse doctor` gains a `judge` row that reads the judge's rulings in the newest
  sessions' approval log — at least three, none of them an `allow` — and names the count and the
  sessions; it stays quiet the moment one call was allowed. A turn in which every gated call was
  escalated, three or more of them, ends with one sentence on the answer's channel naming the count
  and the judge's first reason. The failure counter is unchanged: quieting a judge that answers
  correctly but too cautiously would replace a card with a silent refusal (`#1310`).


## [0.27.0] — 2026-12-09

The first release that carries the audit batch merged into `develop` after 0.26.0 was tagged
(PR #1305, 37 commits across 28 files), the six issues closed since (#1268, #1269, #1270, #1302,
#1303, #1304), and the damage-stopping half of #1271.

### Agent

- The opening pane no longer builds a second MCP registry: it reads the one the run dispatches
  through, so every `[[mcp]]` entry starts once instead of twice, and a session no longer keeps a
  second set of servers alive beside the first (`#1268`).
- A registry built from the server cache says nothing about a server it did not start, so a cache
  hit no longer prints a second block of `starting mcp` lines and tool counts (`#1269`).
- `execute_code` runs `node` under its own shebang, named in the closed language list and in the
  parameter description, so a JavaScript check is one call instead of five and three cards
  (`#1270`).
- The context bar's denominator is the model's window, always. A pinned
  `provider.context_budget_tokens` is a mark on it — named at the bar's end when it cannot be drawn
  — and with no window known the read-out says `286K of 328K rail (estimated)` and prints no
  percentage. The window is probed even when a rail is pinned, `/status` and `eclipse context show`
  name what is in force, and `doctor` warns when a stated window leaves a rail less than a tenth
  free (`#1304`).
- The judge is given facts for `shell` and `execute_code` — the paths the call names and whether
  each is inside the workspace — a `deny` whose reason contradicts those facts is escalated rather
  than final, and a write refused this turn cannot be re-attempted through another carrier without
  a card (`#1271`).

### Terminal

- The composer soft-wraps: a long prompt draws on as many rows as it needs, up to ten or a third
  of the pane, and then scrolls inside itself with the cursor's row in view. `⌃←`/`⌃→` move by
  word, `⌃Backspace`/`⌃Delete` delete to that boundary, `⌃↑`/`⌃↓` walk the drawn rows, and `Home`/
  `End` act on the row the cursor is on while `⌃A`/`⌃E` stay the whole message (`#1302`).

### Dashboard

- The prompt grows with the message: three lines' worth at rest, ten lines at most (or 40% of a
  short window), then it scrolls inside itself with the caret kept in view. It grows upward into
  the transcript's space, so the Send button stays on screen (`#1303`).


## [0.26.0] — 2026-12-09
### Workers

- `[[worker]]` declares a program that is not Eclipse — `command`, `protocol = "jsonl" | "acp"`,
  `env`, `timeout_secs`, `policy` — and `delegate` / `flares` name it with `worker = "…"` beside
  `route`. One adapter boundary owns each protocol; the process is owned in one place and its group
  killed on drop; its calls are stored as the tool-call rows every surface already draws. A worker
  that exits non-zero, or emits an error event, fails the call by name (`#1188`).
- The `acp` adapter follows the published v1 schema and is proven against a fake agent only: no
  ACP-speaking binary is installed here, and the release notes say so rather than implying more
  (`#1188`).
### Agent

- A plugin's MCP answer can carry a picture: `image` content items become `ImagePart`s and ride in
  the transcript under `[provider] tool_images`, and `tool_call` no longer flattens them back into
  text. `examples/plugins/desktop` (screenshot/move/click/type/key, behind approval) is the first
  user of it (`#1261`).
- `eclipse skills install <path|git:url@ref>` copies a skill (or a whole `skills.json` set),
  verifies every `SKILL.md` before moving it into place, and records source, ref and resolved
  commit in `state/installed.json`; `skills update` re-fetches a recorded ref and refuses a
  locally edited target, naming the file. `plugins install`/`update` are the same two commands, and
  installing a plugin does not trust it (`#1199`).

- Cron jobs chain: `context_from = ["digest"]` hands a job another job's most recent run, and
  `continuity = true` hands it its own previous one. A name that is not a job above it — including
  its own — is refused at load (`#1189`).

- A cron job can be gated by a `monitor`: a URL or an argv read every tick, hashed (FNV-1a, stable
  across processes); an unchanged reading skips the run entirely and says `skipped, unchanged` in
  the state, a changed one carries the before/after into the prompt, and a monitor that fails is a
  run rather than silence (`#1189`).

- A cron job can be a command: `script = ["prog", "arg"]` (or `cron add --script …`) runs argv with
  no shell, no model and no session, and delivers its stdout. A block with both a prompt and a
  script is refused (`#1189`).

- A tool result can carry pictures: `ToolOutput` wraps the text, the dispatcher carries the parts
  onto `ToolOutcome`, and the request body sends them in order. Every existing tool compiles
  unchanged through `From<String>` (`#1190`).
- `view_image` reads a PNG, JPEG, WebP or GIF inside the workspace and hands it back with the
  result, so the agent can look at a screenshot or a render it just made (`#1190`).
- `[provider] tool_images` says where a tool's picture goes on the wire: `followup` (the default)
  keeps the `tool` message text-only and puts the picture in a `user` message after it, which every
  OpenAI-compatible endpoint accepts; `native` puts it inside the `tool` message (`#1190`).

- MCP servers start concurrently, so a registry with four of them waits for the slowest instead of
  the sum. Tool registration keeps declaration order, and the per-process cache waits on a shared
  start instead of holding the map lock through it (`#1251`).
- The terminal pane is printed before the registry is built, and each MCP server is named as it
  starts and settles, so the startup wait reads as work instead of a blank screen (`#1251`).

## [0.25.4] — 2026-12-09
### Agent

- `start` runs before `test`. It shipped the other way round in 0.25.3, which made the phase nearly
  useless: the server it boots exists for the tests, and booting it after they had finished proved
  only that a process can be launched. Found by running a recipe whose test fetches the served page
  (`#1231`).
- The `verify` tests no longer share a scratch store directory, which made
  `a_saved_recipe_round_trips_through_the_store` fail under the parallel runner while passing alone.

## [0.25.3] — 2026-12-09
### Agent

- `eclipse verify` runs a declared `start` for real: the command spawns in its own process group, the
  phase waits until something answers on its `port` (and its `readiness_path`, when it names one) for
  `--ready-timeout` seconds, and the whole group is stopped when the run finishes. Nothing answering
  is a `fail` carrying the server's own output rather than a hang (`#1231`).
- A bare Python tree is recognised: a `.py` in the root and a `test_*.py` beside it are enough to
  propose `python3 -m compileall -q .` and `python3 -m pytest -q`, where the answer used to be "no
  recognizable project" (`#1244`).
- `block` asks an undeclared project to declare itself: the sentence naming the directory becomes a
  request with one turn to run `eclipse verify --save`, bounded by the same two attempts a failing
  phase gets, and a model that ignores it still ends the run with the sentence. `warn` states it and
  finishes (`#1244`).
- `eclipse upgrade` adds skills the release ships that the prefix does not already have, and never
  overwrites one that is there. It prints what it added; before this, a skill reached fresh installs
  only (`#1237`).

## [0.25.2] — 2026-12-09
### Agent

- The gate's sentence reaches the reader. It is not part of what the model wrote, so it cannot ride
  on the answer alone: a streaming surface prints the deltas and drops the settled `Message`. It now
  goes out as a delta when the answer streamed, and into the store either way, so the run that said
  it and the record that keeps it agree (`#1229`).
  - Known limit, stated rather than guessed: a run that edits a file through `shell` is not gated,
    because the write cannot be seen from the tool call. Two of three probes took that route.

## [0.25.1] — 2026-12-09
### Agent

- The verify gate judges the **project** a run wrote into — the deepest common directory of the files
  written, then each parent up to the workspace, stopping at the nearest declared recipe. A run whose
  project sat one directory below `[tools] workspace_root` used to be judged against the workspace,
  find nothing, and say nothing (`#1229`).
- A run that writes into a project with no declared recipe is told so, by name, with the command that
  fixes it. Silence there was the draw: 33 KB of game, no recipe, no sentence (`#1229`).

### Prompt

- A universal `verification` block: finish a build by making the claim checkable — `eclipse verify
  --detect-only`, `--save`, `verify` — report the verdict and the command, and remember that a syntax
  check and a test you have never seen fail are not verdicts. Universal rather than family-gated
  because the models that skip a skill are the ones that need the line (`#1229`).

### Tools

- `execute_code` states its default: without a shebang and without `language` the code runs under
  `sh`, so a Python snippet passes `"language": "python3"`. A run lost a round trip to `import: not
  found` because the description only said a shebang was optional (`#1229`).

## [0.25.0] — 2026-12-09
### CLI

- `eclipse verify`: run the recipe a project declares (`bootstrap`, `build`, `test`) and report
  `pass`, `fail` or `unverified`, each with its own exit code. A tree with no recipe is refused
  rather than guessed at, and detection only proposes (`--detect-only` / `--save`) (`#1229`).
- `eclipse verify` proposes a recipe when a tree declares none (`Cargo.toml`, `package.json`,
  `pyproject.toml`, `CMakeLists.txt`, `index.html`) and reports whether the recipe was `declared` or
  `detected`; a detected recipe never blocks a run, and a `Makefile` or a script-less page is
  recognised without being run. A recipe written *during* a run cannot certify that run (`#1229`).
- Recipes live in `$ECLIPSE_HOME/recipes/<hash-of-path>.json` unless the project commits its own
  `.eclipse/environment.json`; the project's file wins, the command prints which one it read, and a
  store file that names a different workspace is ignored (`#1229`).
### Agent

- A run is now gated on the recipe its workspace declares. `[agent] verify_gate` is `off`, `warn` or
  `block`, defaulting to `warn`: the verdict is stated to the model and to the reader, and `block`
  hands a failing result back for another turn instead of ending the run. A recipe that the run
  itself wrote cannot certify that run — the verdict is `unverified` and the next run in that
  directory is held to it (`#1229`).

### Skills

- `verify-recipe` ships with the install: one project per directory (a recipe is keyed by the path),
  `--detect-only` to see the inference, `--save` to write it, and what a `test` command has to be —
  a test that has never been seen to fail proves nothing, and `node --check` tests the filesystem
  rather than the program (`#1229`).

## [0.24.22] — 2026-12-08

The fix batch from audit 0248: seventeen defects filed against the code written the day before,
fifteen of them fixed here and the two docs ones in this same tree. The pair that mattered is in
the approval gate, where a wrong answer is a destructive command run with no card.

### Risk
- **A wrapper's command flag is found wherever it sits, and however it is spelled** (#1203). The
  payload scan looked only at the word right after a wrapper and compared it as an exact string, so
  `flock -n -c 'rm -rf build'`, `flock --command='rm -rf build'`, `env --split-string='rm -rf build'`
  and `env -S'rm -rf build'` all classified harmless — the classifier walked the wrapper's own
  operands, read `-rf` as trivia and named the word after it the program. It now walks the wrapper's
  flags, steps over the ones that take a value, and accepts a glued payload, so the command flag is
  found where the shell would find it. Proven by compiling the tree's own `risk.rs` standalone and
  printing the table beside the harmless spellings.
- **A quoted or backslashed wrapper is the wrapper the shell runs** (#1204). `basename` split on `/`
  only while its own doc comment promised `\env` was `env`, so `\env rm -rf build`,
  `'env' rm -rf build` and `"/usr/bin/env" rm -rf build` never matched the wrapper table and the
  program behind them was never classified. The quotes and the escape come off first, and the
  program behind a wrapper written either way is now the program.

### Telegram
- **A press answers its callback exactly once, and the answer carries the toast** (#1205). The lane
  answered the callback, then answered it again with the toast on every path that drew nothing;
  Telegram refuses the second answer, so "closed — the message itself stays" never appeared — and
  because nothing was redrawn either, a `✖ Close` whose delete failed left a live card with dead
  buttons under it. A failed delete and a bot that cannot run now redraw the card without buttons.
- **The edit path honours `downgrade: false`** (#1209). `send_message` checked the flag and
  `edit_message_text` did not, so a 400 on a progress edit cleared the parse mode and resent the
  same HTML — the chat then kept showing raw `<b>`, `<pre>` and `<blockquote>`.
- **A block over the budget is clipped, not sent** (#1210). Trimming dropped the oldest entries and
  never measured what was left: one entry — a shell command, unclipped — can be over the ceiling by
  itself, and a message past it is a 400, after which the block went silent for the rest of the
  turn. The final rendering is cut to the budget, on an entity boundary, with a `…` that says so.
- **`sendAudio` is decided by the bytes** (#1211). `delivery_of` sniffed the container and the
  `sendAudio` arm then re-decided from the file extension, so WAV bytes named `.mp3` went to a
  method that refuses them and MP3 bytes named `.wav` were downgraded to a download the chat could
  have played. The sniff answers, and the extension is the fallback only when there is no header.

### Presentation
- **An empty search says so instead of counting a line** (#1212). A content search with no hits
  answers prose and a paginated name search ends with a `[…]` notice; both were counted as files, so
  a search that found nothing read "1 file".
- **Output that only starts with a bracket is clipped, not summarised** (#1213). The shape test sent
  anything beginning with `{` or `[` to the JSON reader, which failed and answered "returned a
  result" — `[INFO] 42 rows processed` lost its content. A body that does not parse falls through to
  its own first line.
- **`read_file`'s notice is its own last line** (#1214). It was found with `rfind` anywhere in the
  body, so a small file whose *content* mentioned `[lines …]` replaced its honest count with what
  the content said. The last non-empty line is read, and both numbers must be digits.
- **The no-JSON guard reads the registry** (#1215). It iterated twelve hardcoded names, so a tool
  added to the registry was uncovered by construction and the test stayed green — `#1129`'s trap one
  layer over. Every registered tool now has to have a case, and the test fails when one does not.

### Terminal
- **A repeat is the same call and the same outcome** (#1207). The collapse compared name and
  arguments and only required the follower to be finished, so an identical call that failed right
  after one that succeeded was absorbed into the leader and drawn `✓ … ×2`: the failure left the
  transcript, which is the opposite of what a terminal is for.
- **An on-screen repeat after a printed one still collapses** (#1208). The scan consumed a whole run
  before deciding, and the guard then rejected the run because its leader was in the scrollback —
  taking the on-screen members with it. The scan steps one block at a time through the printed part,
  so the first on-screen member leads.
- **`/cancel` on a settled flare run says "already finished"** (#1216). `cancel_flare_run` wrote the
  flag with no `state` predicate, so it answered "cancel requested — a running one stops at its next
  boundary" about a run that had already ended. It updates only a running row and returns what it
  did (requested, settled, unknown), which `eclipse flares cancel`, `/cancel <id>` and the dashboard
  route all report honestly; a settled run on the page is a 409, not a 404.
- **`/new` forgets the previous session's panel** (#1217). `flares` and the panel's folds were not
  cleared with the plan and the children, and the panel is repainted on the one-second clock — so a
  fresh session drew the old one's runs above the prompt until the next tick.

### Approvals
- **A lapsed question is a decline, and both cards count down** (#1223). A dashboard session
  asked the model's question, the fuse lapsed, and the run stopped in `AwaitingApproval` — with no
  route on the page that could answer a run that had already paused, so the only way out was
  `eclipse approve <session> --all` from a terminal the person did not have. An approval that
  lapses has always been a refusal, and a question now answers the same way: `no answer within
  120s`, whose sentence already tells the model to proceed on a stated assumption and name it. A
  deferral stays for the case it was written for — the browser went away, so nobody saw the card.
  Both cards also carry a live countdown (`expires in 43s`), disable themselves at zero and say
  what happened, and a frame with `timeout_secs = 0` claims no deadline instead of promising a
  decline after zero seconds. And `Recorded::ask` forwards to the inner gate, so a replayed
  question is asked of the person again rather than answered with "nothing in this run can put a
  question to a person" — the same class of omission as #962.

### Dashboard
- **A `×N` row owns every call it swallowed** (#1206). The collapse returned the leader without
  recording the second `call_id`, so its result fell back to "the oldest row with this name and no
  output" — duplicating the bubble, overwriting an edit's diff, or swapping two rows when the calls
  finished out of order. The row keeps the set of ids it stands for and `callRow` matches any of
  them.

### Docs
- **`TODO.md`'s status block measures the tree it ships with** (#1218): 0.24.22, 197 735 lines,
  2 791 test functions, counted on the release branch.
- **The changelog no longer promises `×2` for three calls** (#1219). The count is `×N`.

## [0.24.21] — 2026-12-08

### Skills
- **The preamble asks for a skill instead of mentioning one** (#1197). It was a single polite
  sentence — "When a task matches one, call `skill_view`" — and measured on a live install, three
  prompts that plainly matched a shipped skill loaded none of them. The paragraph now says the scan
  is required before replying, counts a partial match, and names the excuse it has to overrule: a
  skill is this install's standards for that work, so load it even when `shell` and `read_file`
  alone look sufficient. The same three prompts then loaded the right skill first, every time, on
  the local route; the cross-route numbers (pc1 two of three, aux none of three) are in the issue.
  A per-turn candidate hint was considered and left out: it costs prompt on every turn and adds a
  new way to be wrong, and the wording alone was enough.
- **Six skills ship with the two that did**: `git-pr-workflow`, `debug-loop`, `code-review`,
  `web-research`, `skill-authoring`, `secrets-hygiene` (#1198). Each declares the tools it expects
  in frontmatter and the index prints them, so a reader knows what a skill needs before loading
  it. `eclipse-orientation` and `prove-it` gained the same line: the new test refused them for
  carrying none, which was the test finding a real gap rather than being shaped around it.
- **The repository's own skills are parsed by its own parser** (#1198).
  `every_shipped_skill_parses_and_says_when_to_use_it` walks `skills/` and fails on a description
  that does not name its trigger or a missing `requires:` — a shipped skill that does not parse is
  invisible on the machine that installed it, and nothing there prints the warning.

### Tests
- **The index-budget fixture derives its number** (#1197). It spent a fixed 225 chars against a
  preamble that is now 560, so both fixture skills fell out of the index and the test failed for a
  reason that had nothing to do with what it checks. It now reads the uncapped size off
  `context show`'s own line and spends all but the smallest entry, so it survives the next wording
  change.

## [0.24.20] — 2026-12-08

### Dashboard
- **The panel above the composer belongs to the session on screen** (#1191). 0.24.19 fixed the
  terminal half of #1183 and handed the page's panel `Scope::All`, on the assumption that the
  dashboard's panel is the machine's. It is not: the panel is served for the session the URL names
  and repainted from `GET /api/sessions/:id/activity` for that same session, so the page drew every
  flare run on the box — and a `failed` row is news, so another session's old failure opened the
  section by itself on a conversation that had fired nothing. Both paths now read
  `flare_runs_for(Some(id), …)` and pass `Scope::Session(Some(&id))`, so the served document and the
  live repaint agree; the Flares tab keeps its box-wide read, because listing the ledger is its job.

### Tests
- **The lane tests assert which bot answered what, not the order** (#1193). 0.24.19 fixed their
  count window and they still failed — two runs in six, every reply present, a different order. The
  lane spawns a turn per addressed message (`#868`, `#1138`), so the sequence is the scheduler's and
  `sent[0].text` was a claim about tokio rather than about the lane. Both tests now compare the
  multiset of replies, and the stored user order as a set too, with the reason written beside them.
  Nothing else was weakened: the counts, the unaddressed update drawing no reply and the
  one-session-per-bot assertions are unchanged.

## [0.24.19] — 2026-12-08

### Terminal
- **A new session starts clean** (#1183). `/new` found the welcome pane still in the transcript and
  handed it back to be reused — right about the model, wrong about the screen. A block that has been
  printed lives in the terminal's scrollback for good (`terminal.clear()` reaches only the live
  window), so the pane was printed a second time underneath the first, and a third on the next
  `/new`. The command now pushes no pane at all: the note it already wrote (`· new session`) is what
  a new screen says, and the launch copy stays where it was printed. `start_new_session` takes no
  argument, so the reuse cannot come back.
- **The panel's flare rows are this session's** (#1183). The section read the box-wide ledger, so a
  brand-new session inherited every run the machine had ever done and three old failures popped the
  section open on a clean screen. The rows come from `flare_runs_for` — `state = 'running' OR parent
  = ?`, where `parent` is the session that fired the run — and a run still going is drawn wherever it
  was started, because `#1166`'s case is a run that has not finished. `panel::Scope` decides whose
  failure is news, so the dashboard's panel keeps its box-wide view while a new screen stays closed.
- **A call reads the way the other two surfaces say it** (#1179, part C). The terminal's last private
  vocabulary is gone: `Block::Tool` draws `present`'s phrase (`Running`), the one argument worth a
  block — a command — as a `│`-gutter line under it, and the verdict as a count (`exit 0 · 14 lines`)
  beside the glyph, arriving with the result and never while the call is running. Two identical
  finished calls in a row collapse to `×2` while the first is still on screen; once it is in the
  scrollback both are drawn, because a terminal cannot rewrite a row it has already printed.

### Tests
- **The lane-ordering tests wait on events, not on a window** (#1176).
  `a_stubbed_telegram_update_reaches_the_right_bot_and_reuses_its_session_id` and
  `two_bots_sharing_a_lane_answer_only_when_addressed` asserted how many replies arrived inside five
  seconds, which under the full suite is a race with the runner's scheduler: it failed on untouched
  `develop`, and took out `msrv` on a release pull request. The count is still the assertion;
  `FakeTelegram` publishes it over a `watch` channel and the tests await the nth event, with the
  ceiling a hang guard rather than the substance of the claim.

## [0.24.18] — 2026-12-08

### Dashboard
- **A call is a card, and it says what it did** (#1179). The transcript's tool rows were the one
  place the dashboard still spoke its own dialect: `shell({"command":"…"})`, the arguments as JSON
  with a size cut to 72 characters, and the result's first line. The words now come from
  `eclipse_core::present` — the vocabulary `#1174` gave the chat lane — so the same call reads the
  same way in a chat, on this page and in the terminal: a phrase (`Running`, `Reading plan.md`,
  `Searching for "voice" in *.rs`), a command in its own monospace block when there is one, and a
  verdict that counts (`✔ exit 0 · 14 lines`, `12 matches in 3 files`) beside the mark instead of
  repeating it. The card is a rule down its left tinted by outcome rather than a box, a second
  identical call while the first is still running collapses to `×2`, and the raw arguments stay
  one click away because a call that failed is usually understood by reading them. Replay draws
  the identical card from the store: the live event and `GET /api/sessions/:id` both call
  `present`, which is the point — one table, three surfaces.

## [0.24.17] — 2026-12-08

### Telegram
- **A call reads as a sentence, a verdict as a count, and speech as a bubble** (#1174). The
  progress block showed `name · {"path":"…"}` for every call and the first line of every result —
  the arguments as JSON, and for `fetch` the words `status: 200`. The line is now a phrase from
  `eclipse_core::present` (`💻 Running` with the command in a block beneath it, `📄 Reading
  plan.md from line 40`), the verdict counts what the tool did (`✔ 12 matches in 3 files`,
  `✔ exit 0 · 14 lines`), a tool this build has never heard of is described by itself or named
  but never dumped, repeated identical calls collapse into one row with `×N`, back-to-back commands
  drop the repeated header, and the block is drawn in Bot API HTML — every value escaped, so a
  command containing `</b>` cannot break it — with a plain rendering of the same entries that it
  falls back to if a chat refuses the entities. A transcript used to exist only inside the
  prompt; it is now echoed into the chat first (`🎙️ "…" (0:11)`), so a clip that was mis-heard is
  visible before the answer acts on it, and a spoken reply leaves as a `sendVoice` bubble —
  converted to Ogg/Opus with `ffmpeg` and carrying its duration — instead of a `sendDocument` a
  phone has to download.

## [0.24.16] — 2026-12-08

### Telegram
- **A turn shows what it is doing: one progress message, rewritten as the turn goes** (#1170).
  `run_bot_turn` passed `run_cancellable_with` a sink that dropped every event and sent
  `run.reply` alone, so the model's commentary, every tool call and every result went to the
  store and nowhere a person could see: a chat watched a typing tick for minutes and then got
  one answer, while the transcript held all four rows. The events now drive a single message —
  the call with its arguments, its verdict under it, the sentence the model wrote before the
  call — sent on the first event and edited in place at most every two seconds, trimmed by
  whole lines to stay inside the Bot API's limit, with a failed call marked rather than
  dropped. Text is shown as commentary only once a call follows it, because the final answer
  streams down the same channel and has its own message; the answer waits for the block to
  finish, so the chat never reads the turn backwards.

## [0.24.15] — 2026-12-08

### Dashboard
- **Flares have a home in the panel above the composer, and a row of fired work can be stopped**
  (#1166). A flare run was the one kind of fired work with no place there: the terminal drew only
  the transcript line of the `flares` call, and the page kept runs in a tab you had to open. The
  panel is now five sections — `plan`, `background`, `flares`, `queued`, `delegates`, in that fixed
  order — built from the ledger both fronts already read, so a run started in a shell, from another
  session or from the page itself appears in the same place. A flare row names the run, its state,
  how many children it fired, the routes it named and its tokens; a `failed` or `cancelled` run
  opens the section by itself. Every row of fired work carries a stop control in the page (`✖`,
  posting to the route that kind's own tab uses) and the terminal gets `/cancel <run|session>`,
  which tries the flare ledger first and the task registry second. Neither prints `cancelled` as a
  fact: a flare cancel is a request the run hears at its next boundary, so the row changes when the
  ledger says it did. The stack still holds one height budget with five sections in it.

## [0.24.14] — 2026-12-08

### Telegram
- **An attachment is fetched inside the turn, not in the poll loop** (#1138). `ingest` was awaited
  in the `getUpdates` loop while its download allowed 300 s, so one large photo on a slow link froze
  the poll for every chat and every bot on the token — the same rule `#868` already wrote down for
  replies, applied to the other half of the work. The allow check still runs first.
- **An inbound file is bounded before it is buffered, and the inbox is pruned** (#1139). The whole
  body was read into memory and only then compared to the picture cap, and documents, video and
  audio were written out at any size into a `tmpfs`. A declared `file_size` past the ceiling is now
  answered with no request at all, the body is streamed against a hard ceiling, and a per-chat inbox
  drops its oldest files past 128 MB / 32 files.
- **A cancelled gate takes its card down instead of leaving it pressable** (#1140). `/stop`, Ctrl-C
  or a gateway going away dropped the `PendingCard` future while it was suspended on the receiver,
  so the entry stayed, the token stayed live and a press then rewrote the card to
  `✅ allowed — running it` for a call that would never run. The guard removes the entry on drop and
  rewrites the card as expired.
- **A command is read from the words sent, before the quote and the notes** (#1141). The prompt was
  decorated with the quoted message and with a note per attachment and the command table was then
  consulted on the decorated line, so `/stop` sent as a reply arrived as `[reply to Max: …]\n/stop`
  and went to the model — the exact behaviour `#1095` shipped the table to end.
- **A reply is split by UTF-16 code units, which is what 4096 counts** (#1142). `chars()` counted
  Unicode scalar values, so every astral-plane character cost one unit instead of two and a reply of
  2049 to 4096 emoji went out as one chunk of up to 8192 units; `sendMessage` answered 400, which
  no retry policy makes go away, and the answer was lost after the turn had spent itself.
- **A press is acknowledged before the work it starts, and the card calls retry a 429** (#1143).
  `answerCallbackQuery` was sent after `press` had made its own model-list or model-switch calls, so
  the spinner could hang past the Bot API's window, and only `sendMessage` carried a retry policy:
  `answerCallbackQuery`, `editMessageText` and `deleteMessage` treated a 429 as a plain failure and
  lost the acknowledgement, the card and the delete with it.
- **A voice note is transcribed on the config the lane was started with** (#1144). `transcribe`
  resolved `Config::load(None)`, so a gateway started with `--config` or a profile overlay that sets
  `[audio] transcribe` transcribed on a different route than the agent it feeds — or not at all, the
  error swallowed by `.ok()?`. The lane now reads the `config_path` and `profile` its state holds.
- **"Allow for this session" is scoped to the chat it was pressed in** (#1145). The grant was keyed
  on the bot's session id, which is one row per bot, so in a group chat one person pressing
  `🟢 Allow for this session` auto-approved that tool for the same bot in every allowed chat,
  including a DM with somebody else, and the grant never died. The key is `(bot, chat, tool)`, and
  `/new` drops the grants of the conversation it files.

### Sandbox
- **The risk classifier sees a wrapper behind a path, a `chroot`/`busybox` call, and a command flag**
  (#1146). `program_position` tested the raw token against the wrapper table before any prefix was
  stripped, and `-c`/`-S` were treated as flags whose following word is a value, so `/usr/bin/env rm
  -rf build`, `chroot /x rm -rf build`, `busybox rm -rf build`, `flock -c 'rm -rf build'` and
  `env -S 'rm -rf build'` all classified as harmless and ran with no approval card under the default
  `shell = "dangerous"` policy. The table is read from the word's basename, `chroot` and `busybox`
  carry their operand rules, and a command flag's argument is walked as a command line; all eight
  spellings are in the module's own tests.
- **A denial is not escalated by a different path that happens to exist** (#1151). `contradicts_facts`
  matched the path a claim was about as a substring anywhere in the recorded facts, so a `deny` that
  named `src/missing.rs` was overturned because `src/main.rs` existed. The comparison is now on the
  path the claim is about, by equality or a `/`-boundary suffix.

### CLI
- **`/reasoning --global` under a profile writes where `config set` writes** (#1152). `Change::Global`
  still called `set_one` with the base path, so under `--profile work` it wrote the base
  `config.toml`, left the overlay untouched, and printed "written to <base>, and in force here" for
  a value the overlay could be pinning. It goes through the same `Where`-based writer as `config
  set`, so the file named in the answer is the file that won.

### Tools
- **`read_file` reads an empty file with a `limit`, and names why a page fitted nothing** (#1147). An
  empty file answered `Ok("")` alone but `line 1 is past the end (0 lines)` once a `limit` was
  given, and a single line of `max_bytes - 95 … max_bytes - 1` bytes was refused as "longer than
  `tools.max_output_bytes`" because the 96-byte trailer is reserved inside the same cap. An empty
  file is empty for any `first == 1`, and a line that misses the page is refused by its own size
  against the page's room.
- **`execute_code` keeps a shebang's flags, and honours one below a blank line** (#1150). The
  interpreter was resolved from `language` and the flags a shebang named were dropped, so
  `#!/usr/bin/env python3 -u` ran unbuffered-nowhere and a shebang on line 2 silently ran as `sh`
  even though the schema says the declaration is optional, not positional. The flags are written
  back to the same approved interpreter through `env -S`, and the declaration is read from the first
  non-blank line.
- **An audiobook is audio, and a giant WAVE is still wave** (#1153). `M4B ` was labelled
  `video/mp4`, so a chaptered audiobook was served with a video type, and `RF64`/WAVE64 had no arm
  at all. `M4B` is `audio/mp4` (`M4V` stays video) and both large-WAVE forms sniff as WAV.
- **A headerless `pcm` reply is reported as pcm, not as a contradiction** (#1154). `speak` said "the
  route answered audio bytes rather than pcm" for a pcm body with no container header — which is
  exactly what a pcm route sends. The note names the format instead.
- **`tool_describe` has a face, and the placeholder is decided once** (#1155). The icon table had an
  exact arm for `tool_call` and reached `tool_search` through `family()`, but `tool_describe` wore
  `▫️`; the guard shipped with `#1124` could not see it because `tool_describe` is not in its
  `OFFERED` list. It wears `📋`, the test covers the deferral trio and a plugin-shaped name, and an
  unknown tool is drawn with no face at all — the TUI's choice — through one core helper the
  dashboard rows share.

### Environment
- **A child whose floor answers nothing still gets the inherited `PATH`** (#1148). When
  `path_floor()` returned nothing, `scrub` handed the child no `PATH` at all, so a command that
  would have found its tool by the inherited path did not. Both the floor and `scrub` fall back to
  the inherited value; `KEPT` is untouched, so the provider-key scrub is unchanged.
- **The login shell is asked without holding the cache lock, and a failure is not remembered**
  (#1149). A 3 s bounded spawn ran under a held `std::sync::Mutex`, so one slow ask stalled every
  other child builder; a timeout was cached as "no login PATH" for the life of the process; and the
  parse took the first `PATH=` line, which is rc output rather than `env`'s. The lock is released
  across the spawn, only an answer is cached, and the last `PATH=` line wins.

### Dashboard
- **`+ New session`, delete and submit disown the read in flight** (#1156). A `loadSession` that was
  still streaming repainted the pane after the list had moved on, so a new session could be filled
  with the old conversation's tail. `disownRead()` bumps the read sequence at all three points, and
  the reader also refuses while a run is busy.
- **`!command` is refused on the steer path too** (#1157). `chat()` answered a leading `!` with the
  sentence that says `!command` only runs in a terminal, but `steer_run` pushed the text straight
  into the run's queue, and the page routes every non-`/` line there while a run is active — so
  `!ls` typed mid-run reached the model as a follow-up prompt. The same refusal now runs before the
  run lookup, answered in the shape the page's steer path reads.

### Docs
- **Three Telegram sentences the code contradicts** (#1158). `USER.md` still said `📡` marks an
  endpoint row (`#1123` removed the glyph) and that the provider step appears when the configuration
  declares more than one *route* (the gate is on endpoints, and lanes sharing one endpoint are one
  row), and the grant sentence described the key the bot no longer uses. Neighbouring sentences
  found false by the same grep are corrected with them.

## [0.24.13] — 2026-12-08

### Tests
- **`msrv` compiles the workspace instead of running the suite a second time** (#1134). The job ran
  `cargo test --workspace --locked` — the same command `verify.sh` runs, on the same runner image —
  so its only product was a second chance at a flaky test, and it blocked `main` twice in a row: the
  session lock probe on 0.24.10 and `sleep 5 &` on 0.24.12, each green under `verify` on the very
  same commit. It now builds `--all-targets`, which still enforces the declared floor over the code
  and over the test targets, and the suite has one home.
- **The `!command` drain spends one window across both pipes** (#785, #1134). `DRAIN_GRACE` is the
  longest a person should wait for a pipe to close, but it was applied in a loop over the readers,
  so a command that wrote both streams froze the composer for two windows — while the test that
  guards it measured against a one-window worst case. One deadline now covers the set, and
  `a_backgrounded_command_does_not_hold_the_composer` asserts three seconds instead of two: still
  far short of the five-second sleeper it must not wait for, and no longer a measurement of the
  runner's scheduler.

## [0.24.12] — 2026-12-08

### Telegram
- **`✖ Close` closes the card it was pressed on, and `/model` keeps working afterwards** (#1127).
  A press redraws the card under a fresh token, and the conversation's slot kept naming the old
  one: after a `Back` the close button searched the slot map for a token no message carried, found
  nothing, said "closed" and left the card on screen with dead buttons — and every later `/model`
  redrew that dead message instead of drawing a picker. The slot now follows the token a redraw
  mints, `✖ Close` resolves its message through the conversation rather than by a token search, a
  second `Close` answers "closed" instead of "no longer live", and an answered card gives up its
  slot so the next `/model` is a fresh card.
- **`⬅ Back` and `✖ Close` share one row on the model step** (#1128). `Back` lost its arrow when
  `‹ routes` was replaced by a bare word, and the two leave-the-step buttons were stacked, so they
  read as two more models in the list. One row, `⬅ Back` on the left and `✖ Close` on the right;
  the provider step keeps `✖ Close` alone, because there is nothing above it to go back to.

### Terminal
- **The `shell` row has a gap after its face** (#1129). `🖥` (U+1F5A5) is East_Asian_Width
  *Neutral* with a text presentation, so a terminal may advance it one cell while the name starts
  right after it — `🖥shell({…})` sat flush beside `🔍 search_files`. The row wears `💻`, which is
  two cells everywhere.

### Tests
- **The stubbed Telegram lane no longer loses an update when a poll's response is lost** (#1130).
  The stub popped a batch the moment it was served, so a `getUpdates` that outlived the client's
  timeout ate the update, and the test waited five seconds for a reply that could never arrive —
  which is what blocked `msrv` on the release pull request. An update is now redelivered until an
  `offset` past it arrives, which is what Telegram itself does and what makes the lane's wedged-poll
  retry a redelivery rather than a loss.

## [0.24.11] — 2026-12-07

### Telegram
- **The `/model` cards lost their icons, gained a model count, and come back whole** (#1123). The
  provider step was built twice — the first `/model` drew `📡`-prefixed rows with `✖ Close`, and the
  `Back` press rebuilt the same step bare, with no close button and a shorter header, so the card
  changed shape depending on how a person arrived at it. One renderer now serves both, every row
  says how many models its endpoint serves (`default · pc1, aux · 4 models`, and nothing when the
  endpoint would not answer in time), and `‹ routes` is a `Back` button rather than a glyph that
  read as decoration.
- **`✖ Close` sits beside `Back` on the model step** (#1124). `Back` climbs to the provider list;
  it was never a way out of the picker, and the model list was the one card without one.

### Terminal
- **A tool call wears its face in the TUI** (#1124). The row was `✓ shell({...})` — no hint which
  tool it was unless you read the name. It now draws the same glyph the dashboard and the Telegram
  lane draw (`🖥` shell, `🐍` execute_code, `📄` read_file, …), from `tools::icon`, so a reader who
  learned the vocabulary on one surface reads it on the next. A tool the map has never heard of
  keeps its name and wears nothing: `▫️` in front of every unfamiliar tool is noise, and the tick
  already says how the call went. The face is measured in cells, so the truncation still stops at
  the edge of a wide row.
- **`cronjob_manage` has an ⏰, and MCP and plugin tools have families** (#1124). The face map was
  hand-written against a registry that is not: `cronjob_manage` was offered by the runtime and wore
  the `▫️` placeholder on all three surfaces, and nothing said so because the fallback is a glyph
  rather than an error. Every tool a default profile offers now has a face, `mcp*` tools get 🔌 and
  `plugin*`/`tool_call` get 🧩 by family so a server or plugin added later is drawn without anyone
  coming back, and a test walks the offered list plus the real registry — it fails naming the tool
  when a face goes missing.

## [0.24.10] — 2026-12-07

### Telegram
- **The lane hears when it is added to a chat, and says the id** (#1095). `allowed_updates` never
  named `my_chat_member`, so a bot invited to a group sat there ignoring every message — the chat
  id was not in `allowed_chats`, and nothing said so — and a bot kicked from one still looked
  healthy. Both now become one log line naming the chat and whether it may be answered, which is
  the same first-run problem `/id` answers from inside the chat.

### Shell
- **A large `env` is read while the login shell runs** (#1109 follow-up). The first cut asked for the
  login `PATH` and read its answer only after the shell exited, so on a host whose environment is
  larger than a pipe buffer the child blocked on write, never exited, and the ask ended at its
  deadline: a CI run measured 3.01 s for a command that returns in milliseconds, and every tool call
  paid it. The answer is now drained as it arrives.
- **The child `PATH` to an agent's shell** (#1109). `PATH` was
  inherited from whatever started Eclipse, so under a systemd unit it was the systemd default and
  `~/.local/bin` (node, npm, pipx), `~/.cargo/bin` and `~/.npm-global/bin` were missing — a live
  run asked `which node`, got nothing and told the person the box had no JavaScript runtime while
  `node` was right there. The child `PATH` is now the person's login `PATH` (asked of `$SHELL -lc
  env` once per process, bounded, cached, falling back to the inherited value) widened by this
  process's own, decided in one place (`childenv::scrub`) so `shell`, `script` and `execute_code`
  cannot disagree; the allowlist is untouched, so a child still prints nothing of Eclipse's own. A
  command that is missing now reports `exit 127` **and the `PATH` that call searched**, because
  "not found" is not "not installed", and `doctor` warns when the `PATH` omits a home directory
  that exists and holds programs.

### Judge
- **A `deny` that contradicts what the filesystem says is now a question** (#1112). The `smart`
  judge was given the person's ask and the call and nothing else, so a ruling about whether a file
  exists was a guess — and one run was refused with "the file does not exist yet" about a file that
  had been written twenty messages earlier, by a `deny` that is final. The tool that owns the root
  now reports the state of the paths a call names (a `stat`, no model call, no tokens), the judge
  sees it, and a denial whose reason asserts absence while the facts say present is turned into an
  escalation: it can only ever downgrade a refusal into a question, never into permission. A
  clipped argument is marked as a fragment in the prompt too.

### Gateway
- **The approval card's verdict no longer races itself** (#1095). Whether a gate was answered
  by a person or by the clock lived in a flag on the approver, so two cards in one turn could
  overwrite each other and the log recorded a person's decision as a timeout. The answer now
  travels with the decision that produced it.
- **Audit fixes for the card work** (#1095). A press token is 16 bytes, not 6; a card whose
  close could not reach Telegram says so instead of claiming it is gone; a tool the icon map
  has never heard of is drawn by its family (`skill_*`, `hindsight_*`, `comfyui_*`,
  `browser_*`, `ha_*`) rather than as a blank bullet; and the dashboard's glyph is its own
  element, so a repainted row cannot lose it.
- **`/model` no longer litters the chat with dead pickers** (#1095). A second `/model` redraws the
  first card in place — same message, fresh buttons, old token retired — instead of stacking another
  live card, and every picker has `✖ Close` on its last row, which deletes the message and retires
  its buttons. Model rows lost their emoji: a list of names reads better as names, and the card's
  first line already says which model is in force.
- **A card in the chat now offers a third answer, and looks like a card** (#1095). `Allow for
  this session` is a standing yes for that tool in that conversation — no card again until the
  session ends, and another session still asks. The three choices sit on one row with faces
  (`✅ Allow`, `🟢 Allow for this session`, `⛔ Deny`), the card opens with `🔐` and the tool's
  name, results read `✅ allowed` / `⛔ denied` / `⌛ expired`, questions arrive as numbered
  options plus `🚫 Decline`, and `/model` marks the endpoint rows `📡`, the current model `🤖`
  and the one in force `✅`.
- **The Telegram lane dropped everything that was not typed** (#1095). A photo now reaches
  the model as bytes it can look at (largest size, 10 MB ceiling, `RunOptions::images`); a
  document, video or audio file is saved under the temp inbox and its path goes into the
  prompt; a voice note is transcribed when `[audio] transcribe` is configured and its path is
  named when it is not. A caption-less photo is a turn instead of silence. And the other
  direction: a reply that writes `MEDIA:/path` hands the file over (`sendPhoto` for pictures,
  `sendDocument` for everything else) with the marker stripped from the prose, exactly as the
  dashboard does.
- **The Telegram lane could not ask a person anything, and its model picker offered routes**
  (#1095). Two halves. First: `/model` listed every declared route as a provider, so `aux` and
  `pc1` — two lanes on the endpoint `default` already serves — were rows with the same model
  list under each; the step counts **endpoints** now, as the dashboard and the terminal do
  (`#718`, `#959`), with the lanes named in the row. Second: a tool whose policy is `ask` and
  the `question` tool both put their card in the chat and *wait* for the press, instead of the
  lane refusing every `ask` call as unattended and answering questions with "nobody can
  answer"; `can_ask()` is true, the log records the person as the decider only when a press
  arrived, and a card nobody answers in five minutes refuses and says the clock did. The lane
  also publishes its commands to the client's "/" menu, shows a typing action while it works,
  and answers an edited message rather than re-running it.
- **The Telegram lane answered no commands and could not receive a button press** (#1095).
  A message starting with `/` went to the model as prose, so `/help` asked the model what the
  word meant, `/stop` could not stop the turn it was sent to stop, and `/hep` became a
  conversation. The lane now resolves a slash line against `Front::Telegram` — the same table
  and the same `verb::serve` the dashboard uses — before the agent sees it, and refuses what
  the table does not know instead of forwarding it. `getUpdates` subscribed only to `message`,
  which is why nothing on the lane could be pressed; `callback_query` is now subscribed to and
  acknowledged with `answerCallbackQuery`. `/model` with no argument now draws the picker —
  one button per model the route's endpoint serves, a provider step first when more than one
  route is declared — and a press switches the model on the bot's own agent instead of
  answering with the dashboard's read-out sentence; it also used to move the *dashboard's*
  agent, which a chat has no business touching. A bot whose name is a command word no longer
  swallows it (`/status` on a bot called `status`), a forum topic gets its answer in the
  topic, and a reply whose markdown Telegram refuses to parse is sent plain instead of lost.

### Flares
- **A flare that runs out of room keeps what it wrote** (#1111). `land_worktrees` committed only
  flares whose state was `Done`, and `cleanup` then deleted every worktree and branch — so a
  write-mode flare that wrote 51 KB and then burned its iterations lost all of it, and the result
  said `worktree merge: no file changes to merge into main`, which reads as "it wrote nothing". A
  flare that stopped short now has its work committed to its own branch and the branch kept, the
  same way a refused merge keeps its branches; the note distinguishes "nothing was written" from
  "written and kept on `eclipse/flare/…`", and the line carries where its work went.

### Dashboard
- **A slow session read can no longer paint over a newer click** (#1102). Two clicks are two
  fetches, and the slower answer used to win the pane — the older request could land last and
  repaint the transcript with a session the person had already left. The load takes a sequence
  number before its first `await` and every paint point asks whether it still owns the pane.
- **Image cards draw an image** (#1103). `createElement('image')` builds an `HTMLUnknownElement`
  that holds no picture, so a card for a `.png` drew an empty box and its preview had no source.
  The drawn element is now named by tag (`img`, `video`), not by media kind.
- **The stream reader frames events by the wire format** (#1104). The page split the buffer on a
  blank line and welded `data:` lines together with `.trim()`, so a payload that arrived as more
  than one `data:` line was torn; `\r\n` framing was not recognised at all. `nextSseFrame` joins
  a frame's data lines with a newline, skips comments such as the keep-alive, and hands back the
  unconsumed tail so a chunk that ends mid-frame is finished by the next one.
- **Deleting the session a live turn is writing into is refused** (#1106). The row menu deleted it
  without the guard `loadSession` has, so the store took the write and the run went on writing an
  id that no longer resolved. The refusal comes before the confirmation, and another session stays
  deletable while a run is in flight.
- **The transcript is a window, and emptying it stops its players** (#1105). `#log` was never
  pruned, so a long run accumulated every message, call and diff for as long as it ran; it now
  keeps the newest 600 rows (`LOG_MAX_ROWS`) and drops the oldest down to 500 when the reader is
  following along. `clearLog` pauses each `<audio>`/`<video>`, drops its `src` and reloads it,
  because a detached player keeps its stream and keeps playing.
### Tools
- **A `#!` the model wrote is honoured when the tool runs that language** (#1110). `execute_code`
  resolved the interpreter from `language` alone and then stripped the shebang it was given, so a
  program opening with `#!/usr/bin/env python3` ran under `/bin/sh` and answered
  `import: not found`. A shebang naming one of the tool's languages now decides the interpreter
  when `language` is absent; one naming anything else is refused with the list rather than silently
  run as shell, which keeps the property `LANGUAGES` exists for. The result also names the
  interpreter that ran, and `sh` is still the default when nothing is declared.
- **`read_file` can page, so a file over the cap can be read in full** (#1113). The tool had one
  argument and a byte cap, so a 40 KB file was cut at roughly line 810 with no way to ask for the
  rest and an agent had nowhere to go but `shell`. `offset` (a line) and `limit` (a count) read a
  page, the answer states the lines it covered and how many the file has, and the byte cap still
  binds — including the notice. A call with neither argument is the read it always was.

## [0.24.7] — 2026-12-07

### Security
- **The `mcp` and `mcp_oauth` clients followed redirects while carrying credentials** (#1084).
  `#1069` refused redirects on every client it found and missed these two: the MCP transport's
  client carries a bearer token and is the one `refresh_token` posts the refresh token and the
  client secret through, and the authorization client posts the code, the PKCE verifier and the
  client secret. A `307`/`308` re-sent all of them to whatever host `Location` named, and
  `netguard` vetted only the first. Both builders now refuse a redirect, so a `3xx` reads as a
  failure the existing taxonomy names.
- **A plugin could take `memory`, `plan`, `skill_view`, `skill_manage` and four more of the
  agent's own tool names** (#1083). `#1065` reserved the three deferral names, but the reserved
  set was a snapshot taken before seven more built-ins were registered, and a child registry never
  held `delegate`/`flares` at all — so a manifest declaring `plan` took the slot without
  `override = true` or a trust entry. The agent's own names are now a constant, seeded identically
  in a child registry.

### Core
- **A destructive command behind a wrapper's long flags, or behind `timeout`/`stdbuf`/`flock`/
  `setsid`/`ionice`, was called harmless** (#1085). `#1056` gave each wrapper its own value-flag
  list and the lists carried only the short spellings, while the loop skips an unknown `-flag` as
  a boolean — so `env --unset HOME rm -rf build` read `HOME` as the program. The five missing
  wrappers were not wrappers at all, and `timeout 5`/`flock /tmp/l` hand the program one bare
  argument first. Long spellings are in every table, the wrappers are named, and each declares
  how many operands of its own to step over.
- **A goal whose gate the front refused retried the same command until the budget ran out**
  (#1086). `#1058` routed a gate through the run's own approver, and `run_gate` collapsed a
  refusal and a non-zero exit into `Ok(false)`: the goal stayed `Active`, every turn was handed
  the identical continuation prompt, and it ended with "the budget ran out", which reads like a
  model that gave up. A refused (or unanswered) gate now ends the goal `Blocked`, with a note
  naming the gate and the refusal; a gate that ran and failed still keeps the goal open.
- **`speak` rejected a `format = "pcm"` reply and named ADTS AAC `MP3`** (#1087). `#1071` sniffs
  the body before writing, and raw PCM has no header to sniff — so a route that honours
  `response_format = "pcm"` was refused with "not audio". ADTS AAC shares MPEG's sync and has a
  zero layer field, so `FF F1`/`FF F9` matched the MPEG arm. The sniff table now lives in one
  place (`eclipse_core::audio::sniff_media`), reads WebM like the dashboard already did, splits
  AAC from MPEG, and the declared format is trusted for PCM.

### CLI
- **`EchoOff` muted the terminal before its handlers existed and disarmed before restoring it**
  (#1088). A signal in either window left the shell inheriting a terminal that echoes nothing —
  the one failure the guard exists to prevent, in microseconds-wide windows. The handlers and the
  saved attributes are now installed before the mute, and the restore happens before the disarm;
  a second guard over an already-quiet terminal restores nothing instead of saving the quiet.
- **A dead run's queued approvals surfaced in the next run** (#1089). `on_done` cleared the card
  on the frame and the queued text, but not `pending_approvals`/`pending_questions`, so the next
  run's first answered card drew a dead call's card — its oneshot receiver already gone. Both
  queues are drained with the frame.
- **`/set` under `--config /x.toml --profile work` wrote the explicit file and printed the
  overlay's value with no hint why** (#1090). The loader layers the profile's overlay over an
  explicit config too, so an overlay that pinned the key kept its value and the edit read as a
  no-op. The reply now names the overlay file that wins over the file just written.

## [0.24.6] — 2026-12-07

### Core
- **`env -i <cmd>` dropped the program from the danger check, so a destructive command ran with no
  approval card** (#1056). `program_position` skipped a wrapper's flags from one list shared by
  every wrapper, so `-i` — `xargs`'s replacement string, but for `env` the *ignore-environment*
  switch — consumed `rm` on `env -i rm -rf build`, the program was read as `build`, and the `rm`
  was never classified: it ran unasked and uncheckpointed. The value flags are now per wrapper,
  and `env -i`, `env -u NAME`, `env FOO=bar` and `xargs -i` all resolve to the program behind them.
- **`/goal --gate` ran its command with `AllowAll`** (#1058). The gate goes through the `shell`
  tool, but it was dispatched with a blanket allow on the theory that the person typed the command
  themselves — while `/goal` is served on the dashboard too, and that front refuses a `!command`
  line so a browser token cannot run a shell. A gate now takes the run's own approver: the
  terminal asks, the dashboard draws its approval card, and a front that cannot ask (a `/loop` tick
  in the gateway) refuses and says so. A harmless gate still runs unattended.

- **A long line of emphasis markers hung the renderer for minutes** (#1057). Every `*` scanned to
  the end of the line for a closer and the opener was validated only after the scan, so a line of
  `*a *a …` rescanned the whole tail per marker — quadratic, and the renderer runs on the UI
  thread. The opener is now validated before the scan and the closers are indexed in one pass:
  20 000 markers parse in 0.01 s where the old scan took 7.56 s.
- **A release asset name could escape the work dir** (#1061). `parse_release` filtered the tarball
  asset by suffix only, and `Path::join` then accepted a `../` or absolute name, so a hostile
  release JSON or `[update] releases` mirror could have the download truncate any user-writable
  file with the fetched body before the digest check ran. Asset names must now be one plain path
  component, refused at parse time and again before the fetch.
- **A resumed loop kept its dead owner** (#1064). `resume` moved the status back to Running but
  left `owner` and `owner_pid` alone, so a loop paused in the CLI and resumed from the dashboard
  stayed owned by the CLI and the gateway sweeper skipped it forever — and a resume in a new CLI
  process named the exited pid. The `Resume` arm now records the caller's owner and pid the way
  `start` does.
- **Deleting a session unlinked the lock inode it held** (#1066). A waiter that opened `<id>.lock`
  just before the unlink still succeeded on `flock` once the deleter dropped it, while the next
  caller created a new inode at the same path — two processes "held" one session. The lock holder
  now re-checks the path's inode after `flock` and re-locks the live file when it changed, and
  `doctor --fix` clears a stale lock only while holding it.
- **A self-referential default crashed config load with a stack overflow** (#1068). `${A:-${A}}`
  substituted its default recursively with no bound, aborting every `eclipse` verb while loading
  the config. Interpolation now threads a depth counter and refuses past twelve levels with a
  `Config` error naming the file, the key and the variable.
- **The model client followed redirects with the prompt and the key** (#1069). reqwest's default
  policy re-POSTs a 307/308 to whatever host the `Location` names, bearer token included, and
  netguard vets only the first host. The provider and discovery clients now set
  `Policy::none()`: a redirect is a classified failure whose hint names the address.
- **`speak` wrote any 200 OK body to disk as audio** (#1071). A proxy or misconfigured TTS
  endpoint answering `200` with an HTML error page produced a `speech-<hex>.mp3` full of markup
  that the tool reported as written. The response is now sniffed (RIFF/WAVE, ID3, OggS, fLaC,
  ftyp) and a non-audio body is refused before any file is written, with the reply naming the
  container actually received.
- **Build metadata sorted a release below itself** (#1073). `0.24.5+build-1` split at the hyphen
  inside the metadata and read as a pre-release older than `0.24.5`, and pre-release segments
  compared as strings, so `rc.10` sorted below `rc.2`. The `+…` metadata is stripped before the
  split, and dot-separated pre-release segments compare numerically when both sides are digits.

### Plugins
- **A manifest declaring `tool_call` took the deferral router's slot** (#1065). The three deferral
  tools are registered after the plugin tools are matched, so their names were not in the set a
  manifest is checked against: `tool_call` registered as plugin code without `override = true`,
  and every deferred call the model made reached the plugin instead of the built-in router. The
  three names are reserved before plugins load, so they carry the same rule as `shell`.

### CLI
- **A piped answer to an approval was thrown away, and the prompt then blocked on `/dev/tty`**
  (#1059). `answer_line` opened the terminal before it looked at stdin whenever stdin was not a
  tty, so `echo y | eclipse run "…"` and every `printf 's\n' | …` script waited for a keystroke the
  script would never make, and with no terminal at all the read returned nothing and the answer was
  a refusal nobody gave. stdin is read first; `/dev/tty` is the fallback only when that read came
  back empty, which is the `eclipse run -` case the fallback exists for (`#594`).
- **`eclipse setup` echoed the API key and the Ollama Cloud token as they were typed** (#1062).
  The wizard read them through the plain prompt with terminal echo on, so the secret sat in the
  scrollback, in any recording and on any shared screen. The two secret prompts now read with
  `ECHO` off through one guard (`crate::term::EchoOff`, shared with `eclipse web passwd`), which
  restores the attributes on `Drop` and from a handler that re-raises the signal, so Ctrl-C cannot
  leave a shell typing invisibly. A piped answer is unchanged: with no terminal the guard is inert.

- **`doctor --fix` dropped every online finding after a repair** (#1060). The re-check rebuilt the
  finding list from the config and the local checks, so the `provider`, `search` and `audio` rows
  went with the old vector — including a `Problem` saying the model endpoint could not be reached —
  and the tally counted a healthy install and exited 0. The probe rows now survive the re-check, so
  a stale lock can be cleared without the dead endpoint being reported as fine.
- **`/set` inside a profile session edited the base config every profile shares** (#1063). It wrote
  `Where::config` and then proved the edit with the overlay layered on top, so the shared file
  changed while the value printed back was the overlay's — an edit that looked like it did nothing.
  `/set` now resolves the same write target `config set` does (the profile's own `config.toml`,
  created when the profile has none), in both the REPL and the interface.

### TUI
- **A question card overwrote an approval card, and a dropped card was reported as a timeout**
  (#1067). A `question` arriving while an approval was up assigned `app.asking` over the frame, and
  the approval's reply sender went with it — the gate then resolved through `UiApprover`, as if a
  person had answered. Questions now queue in `pending_questions` beside `pending_approvals`, go up
  through the same `show_next_card`, and an approval queued first is shown first. Separately, a card
  whose channel was dropped was answered `Answered::timed_out()` — the policy's "nobody answered
  before the clock ran out" — even when the clock never ran; only an actual expiry says that now,
  and a dropped card is `Decision::Defer`.

### Gateway
- **A Telegram photo with a caption was dropped, and a reply lost its quote** (#1070). Telegram
  carries a photo's or document's text in `caption`, not `text`, so every "here is the error"
  screenshot was skipped silently, and `reply_to_message` was never deserialized, so a "fix that"
  turn arrived with nothing to point at. The lane now falls back to `caption`, and prefixes a
  reply's quoted message as context — one level deep, clipped at 200 characters.
- **A goal that spent its budget on failures stayed Active forever** (#1072).
  `record_goal_failure` counted the turn but never applied the budget rule, so `wants_turn()`
  went false at the budget while the row read `active · N/N` for the life of the store and the
  sweeper kept reading it every five seconds. The failure path now ends the goal at the budget
  with the budget note plus the last failure reason.

## [0.24.5] — 2026-12-07

### Core

- **A reply that carried both prose and a tool call reached no front-end when the provider did not
  stream** (#1042). `Message` is emitted on the answer path, which a turn with calls never takes,
  and `stream = false` calls nothing on the delta path — so the sentence that introduced the call
  was stored, appeared in a reload, and was missing live in the TUI and the dashboard alike. The
  turn now says it as a `Message` before the calls, only when no delta carried it already.
- **The ninth `MEDIA:` line disappeared from the card row and from the prose at once** (#1050).
  Eight files is a rule about cards; `strip` removed every delivery line it could find, so a reply
  naming nine showed eight and left no readable path for the ninth. One pass decides what is
  delivered, and only the lines it delivers leave the text.

### Dashboard

- **`/api/providers` handed the page an address `/api/routes` masks** (#1039). `ProviderInfo`'s
  `endpoint` is "the address itself, as the configuration spells it", and it was copied into the
  answer whole while the same value went through `redact_url_userinfo` on the route rows and in the
  route test's errors. Both readers now share the redaction, so a route written with userinfo leaves
  masked on both.
- **A delivered JPEG was served as `audio/mpeg`** (#1040). The MP3 arm tested only the first byte,
  so every `FF D8 FF` image matched it and returned before the image arms below — `image/jpeg` was
  unreachable, and `nosniff` left the browser refusing the picture. The MP3 arm now needs a real
  frame sync (`FF`, then the top three bits of the next byte), and a test pins every signature the
  sniff claims to know rather than one.
- **The unfinished line before a tool call was printed a second time in the next bubble**
  (#1041). The page keeps the painted fragment inside the sealed bubble, and the server's
  markdown state kept the same fragment pending across the call, so the next segment's first
  completed line began with it. The segment now ends where the call begins, as the page ends it.
- **Closing the terminal drawer threw and left its resize observer watching** (#1043). The
  observer was anonymous and its callback dereferenced `termfit` unguarded, so the 180 ms slide
  after `terminalClose()` nulled it threw `termfit.fit is not a function` on every close, and each
  reopen added another observer. The observer is kept, disconnected on close and guarded, and the
  socket's `onmessage` is dropped before the terminal it writes into.
- **A settings save that could not reach the running agent still said `written`** (#1048). The
  handler answers 200 with `reload_error` when the file was written but the agent could not be
  rebuilt; the settings row read only the status code, while the route form and `verb.rs` both read
  the field. All three now report it where the person is looking.
- **A `Range` request for an empty file answered `206` with `bytes 0-0/0`** (#1049). A byte range
  of a file with no bytes cannot be satisfied, and `206` claims a byte that is not there — a player
  probing an empty file learned a length of one and then read nothing. `416` with `bytes */0` is
  the answer, and the same request without a header is still a `200`.

### CLI

- **`config set` / `config unset` with `--config` and `--profile` proved the unedited file as an
  overlay** (#1044). An explicit `--config` is that file and nothing else, so `path == base`: the
  proof loaded the old text underneath the edited text, which keeps every key the edit removed, and
  the refusal an `unset` exists to produce never fired. The proof now loads the text about to be
  written, whatever `--profile` says.
- **`config set` / `config unset` under a profile skipped `pin_route`** (#1045). A `--route` (or
  `ECLIPSE_ROUTE`) the new file cannot satisfy was refused on the base-file arm and saved on the
  overlay arm — the same command, two answers. Both arms prove the pin now.
- **`checkpoints prune` exited 0 when every prune it attempted failed** (#1046). The failures were
  printed and the command returned success, so a store whose snapshots could not be removed looked
  to a script exactly like a store inside its caps. A failed removal is a non-zero exit; "nothing
  to prune" stays a success.
- **`checkpoints rollback --dry-run` reported files as `restored`** (#1047). The `would` helper was
  applied to deletions only, and the deletion line glued `would delete` onto a past-tense clause.
  Both sentences now take the tense of the run that printed them.

## [0.24.4] — 2026-12-07

### Dashboard

- **A player could not load, and now looks like this page.** `default-src 'none'` in the one policy
  every response carries had no `media-src`, so the browser refused the `<audio>` source before
  fetching it: the element sat at 0:00 with no error a page could see, and only a CSP violation said
  why. `media-src 'self'` is the permission — this origin's streaming route, no remote host, no
  `blob:`. And the audio card no longer borrows the browser's chrome (a rounded slab with a volume
  slider and a three-dot menu, in Chrome's own palette): an accent play button, a hairline scrub and
  the clock, drawn in the page's colours. Video keeps the native controls, where fullscreen and
  volume are worth more than the match.
- **A file a turn hands over is a card you can play, look at or download.** The transcript knew one
  kind of file — the `write_file` argument of a call that worked — and drew it as a name, a text
  preview and a download; an audio clip was a filename in a sentence, and a tool that said which
  file it wrote (`speak`) produced no card at all. A reply now hands a file over by naming it,
  `MEDIA:/absolute/path` on a line of its own, the marker Hermes' surfaces already use: the server
  parses it exactly as it parses markdown, the line leaves the prose, and the card plays audio and
  video through a new `GET /api/fs/stream` (Range-honouring, so a clip can be scrubbed), shows
  pictures inline, and keeps the preview and the download for everything else. A tool's result that
  names the file it wrote is delivered the same way, and reopening the session draws the same cards.
- **The commentary beside a tool call keeps its line.** A model that says what it is about to do before
  asking for a tool had those sentences erased from the transcript the moment the answer arrived: the
  page kept one streaming bubble across the call, so a later segment appended to it and the final
  message repainted that same box, and a short segment that never closed a line lost its whole text
  with the streaming state. A tool call now seals the segment it follows — the words stay where they
  were written, the answer is its own row, and a live run reads like a reload of the same session.

## [0.24.2] — 2026-12-06

### Dashboard

- **A provider is something you can see and change, not a name you type blind.** The settings
  window opens on a `providers & routes` view: one card per route (name, label, wire profile, key
  status, base URL, model, where it sits in the fallback chain, which roles it fills), an inline add
  and edit form with presets, a **test connection** button that asks the endpoint for its models and
  lists them before anything is saved, a delete that names the keys still pointing at the route and
  offers to detach them, and a roles card where the fallback order and every role is a picker
  instead of a typed route name. Nothing on the page knows a route or a role of its own — the cards,
  the presets, the labels and the sentences all arrive from the server.
- **A settings write reaches the running dashboard.** `provider.model` and the 131 other keys that
  apply to the next run now take effect on the next message instead of the next restart: a
  successful write rebuilds the agent, and `[web]`/`[gateway]` are the only keys that still say
  they need the process restarted.
- **Rows that said what they meant only by accident.** An unset key is a placeholder rather than the
  sentence `(not set)` written back into `config.toml` if you pressed set; an optional boolean is
  inherit / on / off, so "inherit" and "off" stop looking the same; a key that accepts a word
  (`agent.max_iterations = "unlimited"`) gets a text control; the restart pill reads the server's
  own words instead of a stale phrase that never matched; and the window says which file it writes.
- **Every key's one-line explanation says the unit, the sentinel and the trap.** 86 of the 142
  `about` lines were rewritten for that (`0 = off`, `unset = inherit`, `1 = serial`, `0 is read as
  1`), the 55 that were already honest were left alone, and each section carries a sentence saying
  what it is for and, where it matters, what order to configure it in.
- **Provider and route management API (`/api/routes`).** Added `GET /api/routes`,
  `POST /api/routes`, `PUT /api/routes/:name`, `DELETE /api/routes/:name` (with `409`
  `referenced_by` protection and `?detach=true`), `PUT /api/routes/roles` (atomic role updates
  with effective resolution), and `POST /api/routes/test` (5 s `/models` probe answering HTTP 200
  with structured errors and never echoing secrets). All writes prove the edited text before
  writing `0600`, preserve comments and unedited keys, and redact `base_url` userinfo in responses.
- **Honest settings rows and `/set` replies.** `GET /api/settings` now returns `value: null`
  instead of `"(not set)"` for unset optional keys, adds `optional`, `words` (for
  `agent.max_iterations`), `about_group` (from `section_about`), `path` (`~`-shortened), and
  `section_order`. The composer's `/set` command now reports the server's `applies` text and never
  echoes a secret's value.
- **Live runtime reload after config writes.** The dashboard's live agent, bots, model name, and
  config error now sit behind one `RwLock<Runtime>`. Writing any `NextRun` setting or any
  `/api/routes*` change rebuilds the runtime atomically so the next message uses the new config
  without restarting the server (keeping the previous runtime if a rebuild fails, while `[web]`
  and `[gateway]` keys still require a restart).

## [0.24.1] — 2026-12-06

### Dashboard

- **A streamed reply paints at the token rate, not at the line rate** (#1020). `#901` made the page
  draw a reply from parsed spans, which is right for markdown — half of `**bold**` is not a bold
  span — and tied the paint rate to the newline: a long paragraph against a local model was ~0.4 s of
  silence and then the whole paragraph at once, while the same code against a fast cloud model was
  invisible. The raw delta was already in every `md` event and the page discarded it. The fragment
  after the last newline is drawn now as a plain `.md-tail` span, replaced on each event and gone the
  moment its newline lands and the server's painted row takes over. Inside an open fence the tail
  wears the code font, and the marker count is taken over the whole segment, so a ``` split across
  two deltas still counts once. It is cleared at the three places a segment ends — `endBlocks`, a
  fresh bubble, and the final `message`, whose text replaces the bubble whole — so a tool-call turn
  cannot leave a fragment standing above the call. It is deliberately not parsed: re-parsing a
  growing line on every token is the repaint-on-close `#901` removed. The tail pins the pane rather
  than calling `follow()`, which counts the deltas a reader scrolled away from. `docs/USER.md`'s
  event table still said `delta` where the server has sent `md` since `#901`; the row is right now,
  and the streaming prose describes the tail.

## [0.24.0] — 2026-12-06

### Dashboard

- **There is a terminal** (#813). `Ctrl+Shift+\` or the `>_` button beside the folder's opens your
  own shell in the workspace — `$SHELL`, as your user, not the agent's sandbox — as a drawer at the
  bottom of the chat column: the transcript gives up the height and the composer moves up, so nothing
  is covered. Bytes go over one websocket to a real pty; four gates run before anything is spawned
  (`4401` no session, `4403` foreign or absent `Origin`, `4404` off, `4409` a shell already held) and
  each answers with a close code and a sentence the pane can draw. Closing the drawer kills the
  shell's whole process group before the slot is released, so a reopen gets a fresh shell. Off unless
  `[web] terminal = true`; `CONFIG_VERSION` moves to 12. xterm.js 6.0.0 is vendored into the binary,
  not fetched at run time — `crates/eclipse-web/static/terminal/VENDORED.md` records the version and
  the three hashes. The page's CSP needed `'self'` in `script-src`/`style-src` for that; no remote
  host was added.
- **The workspace toggle was the one control on that row the browser drew itself** (#1010). It sat
  between `effort` and the model, so a pane switch read as a third setting in a row of settings, and
  it was a raw user-agent button a word wide and a hair taller than the pills beside it. It is the
  row's last control now, sharing the rail toggle's shape and its one CSS rule; the model menu hangs
  from a wrapper around the pill so it no longer opens over the control after it.
- **A saved setting could leave the dashboard unable to reload its own config** (#998). The write
  landed first and the read-back failed afterwards — a bank with no address, retain on the file
  backend — leaving a file every later reload failed on: settings, problems and MCP answered 500 with
  no way back. `config set`, `/set` and the dashboard now share one proved write that returns the text
  to save *and* the config it loads as, and writes nothing until both are proved.
- **Three disconnects at the sign-in form locked everyone out until a restart** (#1000). The throttle
  claimed a slot and released it only on a wrong answer or a reset, so a client that went away while
  the comparison ran leaked one. The slot is a guard now.
- **Picking an off-chain model left the readout naming a different provider** (#999): `POST
  /api/model` reported the chain's first route while its sibling used the pin.
- **A file card saved the server's error body under the file's name** (#1006). The card downloads
  through the same fetch-first path as the tree, so a refusal is a sentence; a symlinked directory is
  reported as the directory it is instead of a file that will not open; and a clipboard carrying text
  *and* an image keeps the text.

### Plugins

- **A manifest could grant itself `policy = "allow"` and `override = true`** (#1012). Both are the
  plugin's own word, and both were honoured: a tool that runs without a card, or one that replaces a
  built-in. `[plugins] trust` is the config's answer — `"plugin:tool"` for one tool, `"plugin"` for
  everything it ships. Without an entry an `allow` tool still loads and asks rather than breaking a
  working install, and an override is refused with a problem naming the entry to add. An MCP server
  declared by a manifest is held to the same rule. `CONFIG_VERSION` 11, `starter-v11.keys`, and a
  migration that adds the key empty, because the config states what it trusts.
- **`doctor` names the tools a manifest grants itself** (#1003), so an install that had been running
  on a plugin's word can see it before deciding what to trust.

### Checkpoints

- **A rollback deleted files the snapshot never held, and could not itself be undone** (#988).
  `restore` now snapshots the tree before it replaces it, lists deletions separately instead of
  filing them under "restored", and takes `--dry-run`.
- **A store git that could not read the tree was read as "no ref"** (#989), so the next `take` wrote
  a root commit over the chain. Exit 1 is absence; anything else is an error naming the command.
- **The size cap walked every project down to one snapshot and still reported over cap** (#990):
  each pass drops one snapshot, reclaims and re-measures.
- **`restore` applied the oversize exclusion to files the snapshot holds** (#991), so a tracked file
  grown past the cap was neither restored nor named.
- **`prune` deleted a project record when its directory was missing** (#992), from a read. It ages
  the orphan out now, ref and record together; a failed prune is reported rather than read as
  "inside its caps" (#1004); a zero-byte `info/exclude` is not a built store; and a verb run from a
  subdirectory resolves the project the way the snapshot was keyed.

### TUI

- **A pasted line beginning with `/` or `!` ran before anyone could see it** (#994). The clipboard
  arrived as `[Pasted #1: 2 line(s)]`, and Enter expanded the chips before deciding what the line
  was — so `/yolo on` rewrote the config and `!cmd` reached the shell from a line the person never
  read. The decision uses the typed line now: a line that begins with a chip is a prompt.
- **Ctrl-Y, Alt-Y and Alt-2 answered an approval card** (#995), because the answer arms matched the
  character alone; **a cursor key moved the choice under a type-ahead Enter** (#996), so movement now
  waits for the card to settle while Enter and Esc stay live; and **a second gate overwrote the first
  card**, which was then answered for the person (#997) — cards queue, and a dropped sender reads as
  timed out.
- **The modal stack is one value** (#994–#996). `App::overlay()` names the surface that owns the
  keyboard in precedence order and `act` dispatches on it, with one table driving every key class
  through every overlay and exhaustive matches, so a new overlay fails the build instead of escaping
  the table.
- **A one- or two-cell pane had a budget of zero** (#1005): `margin(width)` is the one place that
  decides whether the reply keeps its two cells of margin, and all three writers ask it.
- **Startup warnings go to the screen instead of stderr** (#1005), which the interface clears;
  quitting with a run in flight cancels it; and the SIGTERM/SIGHUP/SIGINT handlers are put back when
  the interface returns.

### Diagnostics

- **`doctor` was `ok` on a bank that `memory list` refused** (#1007): it stopped at the status line,
  so a `200` with no `total_nodes` was green in one place and an error in the other — and `doctor` is
  the one a person checks. `stats_of` is the single reader for both, and the row prints the count it
  holds rather than claiming a number it never looked at.
- **An MCP `token_env` was read from the process environment** (#1007) while `.env` came from the
  config, so a caller passing its own environment resolved a token the config was not written
  against. `#516`'s order stands: the process environment still wins over `.env`.
- **A `/route` pin did not reach the children it bounded** (#1001): after `/route b`, a subagent that
  asked for no route still went to route 0, and a child naming `b` was refused by a pin nobody held.
  The tool reads the same cell `set_route_override` writes.
- **A judge wrapped around a gate that can never show a card claimed it could** (#962): the `Judge`
  wrapper was still missing `can_ask`. The chain the loop hands a tool —
  `SerialApprover(Judge(Logging(front)))` — is now driven through all four methods with the ruling
  counts asserted.

### Build

- **`mcp auth` was printed for a whole release while the command did not exist** (#992).
  `scripts/check-command-words.sh` reads the subcommands out of the CLI's enums and fails on an
  `eclipse <group> <verb>` printed in a file under `crates/` that is not one, for each group listed
  at the bottom of the script (`mcp`, `config`); it runs first in `verify.sh`. A group nobody added
  to that list, and prose in `docs/`, are outside it — which is what its own success line says
  (#1051).

## [0.23.1] — 2026-12-06

### Checkpoints

- **A failed git call was read as an answer** (#970). `diff-index --quiet`, `read-tree`,
  `ls-files` and `rm --cached` were judged by whether they spawned, not by whether they
  succeeded, so a store git was failing on looked like "no changes" and a failed `ls-files` made
  the oversize check silently pass. Every call now carries its exit status, its command and its
  stderr into the error.
- **The sweep's `gc --prune=now` ran after every project lock was dropped** (#971), so it could
  prune objects a concurrent snapshot had written but no ref named yet. A store-level lock now
  spans it: snapshots hold it shared, the gc takes it non-blocking exclusive and steps aside with
  a warning rather than queueing, and a failed gc is no longer swallowed.
- **A concurrent first `init` returned before `info/exclude` existed** (#972), so the loser's
  snapshot ran `git add -A` with no exclusions and hashed `.env` and friends into the store.
  A store now counts as built when `HEAD` **and** `info/exclude` exist, the exclude file is
  written last through a temp name and a rename, and `init` is serialised on the store lock.
- **The project record was written in place** (#973), so a crash mid-write left a truncated
  record that every reader skipped — the project vanished from `status`, the retention sweep and
  the size cap. It goes through the same temp-and-rename as the ledger now.
- **`checkpoints restore` staged oversize untracked files** (#974) with an empty exclusion list,
  hashing artefacts over `max_file_size_mb` into the store that `take` carefully keeps out. A
  rollback now applies the same exclusion, so such a file is left alone rather than stored.

### Memory

- **A malformed bank answer read as an empty bank** (#978): `recall` defaulted a missing, null or
  non-array `results` to nothing and `stats` defaulted a missing `total_nodes` to 0, so the model
  was told the archive held nothing. Both are errors now, in the voice `reflect` already used.
- **A settled run's bank retain could not be cancelled** (#979), so cancelling after the answer
  landed waited for the bank's whole timeout. It races the cancel token; a cancelled retain is a
  recorded not-landed report, never an error.
- **`memory.bank_url` was checked for its scheme only** (#980). A URL carrying a query, a fragment
  or a base path is refused at load with a sentence naming the part — the client appends its own
  path, so that shape sent calls somewhere the config never described.
- **`bank_retain = "settled"` was accepted with `backend = "file"`** (#981) and could never do
  anything. The combination is refused at load, naming both keys.

### MCP

- **OAuth discovery skipped the issuer check when the document omitted `issuer`** (#976). The
  check the comment says exists to refuse mix-ups only caught a document that lied, not one that
  stayed silent. Absent and empty are both refused now.
- **`mcp list` and `doctor` called a credential ready that `start` refuses** (#977): a credential
  whose `resource` is empty or belongs to another URL was rejected by `start_http` while both
  reporting surfaces showed a green row. Both now name the stale credential, pointing at
  `eclipse mcp auth <name>`, from one helper shared with the enforcement.

### Diagnostics

- **`problems::collect` resolved the MCP token directory from the process environment** (#975)
  while honouring the caller's env for the other three roots, so a report built with a fake `HOME`
  read the real one. All four roots come from the env it was given.

### Dashboard

- **A symlinked hidden root leaked its target's entries into the workspace tree** (#982): the
  reader canonicalised hidden roots and the listing did not, so the tree offered files the page
  then refused to open. Both compare the canonical form now.
- **Escape collapsed the session rail on a wide screen** (#983), where the rail is a persistent
  column and Escape is also how the find bar, the menus and the attach sheet close — and the
  collapse persisted across reloads. The document-level handler only acts on the phone overlay.
- **A dropped non-image was read whole before the type check refused it** (#984): a several-
  megabyte file became a data URL and stalled the composer to reach a refusal the paste path
  never pays. `attachPictures` filters to `image/*` before the size check and the reader.

## [0.23.0] — 2026-12-06

### Memory

- `[memory] backend = "hindsight"` puts an external memory bank behind the `memory` tool: `recall`
  and `reflect` search it, `add` retains to it, and `MEMORY.md` stays the identity layer on disk and
  in every prompt (#802). Off by default; `bank_allow_cloud = false` refuses a bank that is not on
  this machine or this LAN, and every retain is redacted before it leaves the box.
- `bank_retain = "settled"` hands each finished run's own prompt and answer to the bank once. A
  failed retain is a `doctor` row and a problems line, never a failed run. `CONFIG_VERSION` 10.

### Questions

- A question raised by a run reached no front at all: the wrappers the loop puts around the run's
  approver — `SerialApprover`, `Logging`, and the `smart` judge — all left `Approver::ask` at its
  default, so every surface, however capable, answered the model with the unattended sentence
  (#962). All three forward now, and a subagent's question is refused in a sentence that names the
  subagent rather than the run.

### Routes

- `/api/providers` listed the fallback chain alone, so a route declared beside `fallback` was
  missing from the dashboard's provider step while `/model` offered it (#959).
- The picker's list of off-chain routes still carried `doctor`'s role filter, so a route a role
  named — `approver`, `judge`, `title`, `aux`, `delegate`, a vision route, an audio lane — was
  never offered in `/model` or the dashboard, although `/route <name>` worked (#958).

### Dashboard

- A picture could only arrive through the `+` menu: a file dropped on the composer did nothing and
  a pasted screenshot was read as empty text and lost (#963). One `attachPictures` now has three
  doors — the picker, a drop on the composer, and the clipboard — so the 2 MiB cap, the four types
  and the chip are one set of rules. Text paste is unchanged.
- The session sidebar was a fixed 260 px column with no way to close it, which left a phone about
  130 px of chat and put the composer under the address bar (#964). It now closes from a `☰` in the
  stats row (`Ctrl+B`), remembers the choice, opens closed on a first visit under 720 px, and below
  that breakpoint floats over the transcript instead of pushing it. `100dvh` keeps the composer
  above a phone's chrome.

## [0.22.1] — 2026-12-06

Twenty-four defects found by the project-wide audit, and nothing else: no feature moves here. Each
one is a place where a surface said something that was not true — a checkpoint store that reported
success and kept nothing, a credential the whole build disagreed about, a status bar describing an
endpoint the request never reached.

### Checkpoints

- `prune` kept the **oldest** snapshots and orphaned the newest, so a pruned project's latest
  restore point was the first thing thrown away (#927, critical).
- `store/projects/` was read by retention, the size cap, `gc` and `status` and never written, so
  the per-project limit, the store cap and the garbage collector all acted on nothing (#928).
- A restore aborted whenever the agent had created a file the snapshot did not know about, instead
  of deleting it (#929).
- The size cap staged a blob before checking it, so a refused snapshot still cost the space (#930).
- No lock and pid-only temp names: two snapshots at once collided, and a store with two projects
  could interleave their index updates (#931, #953).
- `sha256_file` hashed through symlinks, and a failed ledger write was swallowed (#932).
- Every error path leaked a temp index (#933).
- A failed `git diff` read as "no differences", so a snapshot recorded an empty commit (#934).

### MCP and OAuth

- `eclipse mcp auth` did not exist while five messages and two documents told the reader to run it;
  the verb ships, and `--no-browser` covers a headless box (#935).
- A plugin manifest could declare `auth = "oauth"`, and the credential file is keyed by name alone —
  so a plugin called `ha` was sent `config.toml`'s token and a refresh wrote over it (#936).
- Discovery trusted the server's own metadata: a plaintext endpoint, an issuer mismatch and a token
  not scoped to its server are now refused (#937).
- A credential did not record which server it was minted for, so repointing `url` sent it elsewhere
  (#938).
- Two refreshes at once spent the refresh token and wrote the same temp file; a refresh is now
  serialised per credential path and detects rotation (#939).
- A stray connection aborted the sign-in wait, and a silent client could hold it past its deadline
  (#940).
- A bare `401 WWW-Authenticate: Bearer` — legal, since `error` is optional — never refreshed (#941).
- `doctor` printed "valid until unix second 0" for a credential with no recorded expiry (#946).
- The token directory was read from the process environment, so a fake `HOME` reached the real
  store (#949).
- `mcp list` reported an unparseable credential as `unset` while `start` refused it (#950).

### Routes

- A route pinned by `/route` outside `[provider] fallback` was honoured by the sender and by nothing
  else: the status bar, the compaction budget, the vision decision, the reasoning report and the
  dashboard all described route 0. One resolver now answers for all of them, and the off-chain dial
  is the object `provider_for_run` reads, so `/reasoning` reaches the request (#942).

### Dashboard and CLI

- `/api/fs` refused `.env` by the name a request used and then followed a workspace symlink to it;
  every decision is now made on the canonical path, a FIFO is refused rather than opened, and a read
  is bounded by the cap rather than by a length reported a moment earlier (#943).
- The workspace pane marked a level loaded before the fetch that may fail, so a failure was cached
  forever; it retries, relists when a run ends, draws a link as a link, and refuses to save an error
  body as a download (#944).
- An inline code span lost the spaces the model put inside it (#947).
- A code fence's bar could overflow the pane at a narrow width (#948).
- The `#911` SIGINT diagnostic parsed a 64-bit mask as `u32`, so it could not fire for its stated
  cause, and blamed `nohup` for a mask the spawn had already cleared (#945).

## [0.22.0] — 2026-12-06

An OAuth-protected MCP server can now be reached, and the dashboard and model picker each gain the
surface that was missing. Also: a route declared outside `fallback` is selectable, and a reply's
code fence keeps its bar on every wrapped row.

### Added

- **An HTTP MCP server behind OAuth can be reached** (`#803`). The only credential the client knew
  was a static bearer token from `token_env`. `eclipse mcp auth` drives the authorization-code + PKCE
  flow — browser redirect, loopback callback, token exchange — and writes an owner-only token file;
  a 401 whose challenge names `invalid_token` refreshes exactly once and replays the refused request
  exactly once, keeping the rotated token for the next call. `eclipse mcp doctor` reports a missing
  credential before connecting. `config_version` 9 (`mcp.<server>.auth`: `oauth` vs `token_env`).

- **A declared route outside `fallback` is now selectable** (`#920`). `/model` and `/route` enumerate
  `cfg.chain()`, so a route declared beside `fallback` never appeared and could not be chosen. Both
  now list it and pin the run to it, built on demand and run alone the way `--route <name>` does. The
  `/v3` base path the issue blamed was a red herring: `eclipse models --route ovms` worked because it
  reads `declared_routes()`.

- **A workspace pane on the dashboard** (`#811`). The page was two columns with the workspace on
  neither. A fixed-width right-hand column now shows the workspace as a tree, one level at a time from
  `/api/fs/list`, toggled from the stats row or Ctrl+Shift+F, its open state remembered per browser.

### Fixed

- **A reply's code fence keeps its bar on every wrapped row** (`#918`). The `│ ` edge was part of the
  wrapped content, so a wrapped code line's overflow — a lone `)` from `print(probe(ep))` on a narrow
  terminal — landed with no bar and read as a stray fragment; separately, the wrap dropped the
  paragraph's indentation from a line's width, so an indented line overflowed its cells. The bar now
  draws on every row, and the indent counts.

## [0.21.0] — 2026-12-06

The browser becomes a place where the work can actually be read: the page can open what the agent
wrote, and the row that wrote it hands it over. Also in this release: a fan-out may only use the
routes it was given rather than every route declared, one markdown parse behind all three surfaces,
and two fixes from the same day — a hidden file is now emptied rather than made unopenable, and the
standing prompt block that sends an agent looking now names the agent itself.

### Added

- **The page can read what the agent wrote** (`#810`). A turn that saved a report handed the reader
  a path and no way to open it. Three read-only routes now serve the workspace: list one directory,
  preview a bounded text file, download the bytes as an attachment. Every path goes through the
  confinement the file tools already use, and the `.env` and `shell_isolate_hide` refusals are the
  sandbox's own rules. Nothing writes, and the attachments store stays out of reach.
- **A written file is a card on its call row** (`#812`). The row named the file and handed it to
  nobody. One rule decides what a row may offer — `write_file` and `patch`, never `read_file`,
  `shell` or `script` — the path travels beside the result only when the outcome is ok, and the row
  draws a card with the name, the size and kind, a preview read in place and a download through the
  new routes.
- **`[flares] routes` is the pool a fan-out may use** (`#800`). Every declared route was a flare
  lane, so a cloud route kept for failover was handed to a fan-out the moment it existed, with no
  list to narrow. The list is an ordered set of lanes, refused at load when it is empty, names a
  route that does not exist, or names one twice. A job may only name a route in the pool, and
  `--route` still wins. Unset keeps every declared route, so no existing file changes behaviour.

### Changed

- **One markdown parse, three painters** (`#901`). The browser printed the backticks, the interface
  printed them too, and only the terminal had a renderer — a fence there was one flat colour. The
  parse lives in the core now, line-oriented and returning lines and spans; the ANSI printer, the
  ratatui interface and the dashboard all choose colour from it, a fence is framed with its
  language, and the web side travels with each reply so a transcript cannot differ between a live
  turn and a replayed one.

### Fixed

- **A hidden file is emptied, not made unopenable** (`#903`). `shell_isolate_hide` bound `/dev/null`
  over a hidden file, and bubblewrap remounts that bind `ro,nosuid,nodev` — a character device on a
  `nodev` mount answers `EACCES` on `open` instead of reading as empty. So a hidden file did not
  look empty, it looked like a permission problem, and the program that needed it died: `git` on a
  hidden `~/.git-credentials`, and `eclipse` itself on `~/.eclipse/.env`, which config load reads
  before any subcommand runs — from inside the agent's own shell every `eclipse <verb>` failed with
  `Permission denied` while `--help` still worked. A zero-byte regular file is now bound instead,
  which reads as `EOF` for every reader. `doctor` names a hide that covers a file the binary loads at
  startup, because that one costs the agent the only tool that could describe itself.
- **The standing enforcement block names the agent itself** (`#904`). It scoped facts to "this
  machine, this repository or this conversation", and every example in it was about the world outside
  the agent. Asked whether its own CLI had a command, a model with the block in force read the
  question as self-knowledge, offered to look later, and wrote the specification for a feature that
  had shipped two releases earlier. The block now names the agent's own surface beside the machine
  and the repository, makes a capability claim a fact to check before it is stated, and says that a
  lookup one call away is not a question for the user. It also lost its family gate:
  `task-completion`, `parallel-tool-calls` and `tool-use-enforcement` reach every model, because they
  are rules about being an agent rather than about being a particular model — a name no family
  matched used to get the two cheapest blocks and nothing else.

### Testing

- **`the_manual_is_written_by_the_binary_that_was_just_installed` takes the serial lock, retries the
  exec, and names what failed** (`#906`). It failed about once in a full-suite run and reported a
  bare `NotFound`: it creates two directories during the window another test's umask can make them
  unusable, and it writes a `/bin/sh` stub and executes it immediately, which a sibling test's fork
  can turn into `ETXTBSY` once. Both are closed in the harness — `refresh_manual` still says "could
  not run" when it cannot run — and the failure now prints the product's own output.

## [0.20.0] — 2026-12-05

The net under every edit. `write_file` and `patch` replaced a file's bytes and kept nothing, and
`~/.eclipse/config.toml` is not in git: one misread `read_file` window could destroy a live
configuration with no way back. The runtime now snapshots the project a mutating call touches, and
`eclipse checkpoints` is the way back. A new `[checkpoints]` section makes this a shape change, so
`CONFIG_VERSION` moved 6 → 7 and an existing file comes forward with `eclipse config migrate`.

### Added

- **A checkpoint before every edit, and `eclipse checkpoints` to undo it** (`#897`). The snapshot is
  taken by the runtime, not by the model: there is no tool for it, the model is never told it
  exists, and it cannot decline one. It fires in the tool dispatcher, after the approval gate and
  before the tool runs, for `write_file`, `patch`, and a `shell` command the risk classifier calls
  destructive — so a refused call takes no snapshot and a read takes none. The store is a shadow git
  repository under `state/checkpoints/store` that never touches the project's own `.git`; one
  snapshot per project per model round, none when nothing changed, with build output, dependency
  trees, VCS metadata, media, logs and `.env*` excluded, 10 MB per file, 50,000 files a directory,
  20 snapshots a project, 500 MB a store and seven days of retention. `eclipse checkpoints list |
  diff | rollback | prune` restores one; a rollback keeps files edited by hand after the agent
  wrote them unless `--all` says it meant the tree as it was. `[checkpoints]` is on by default.
  The `/rollback` slash command for the full-screen interface and the dashboard is not in this
  release.

## [0.19.6] — 2026-12-05

The 0.19.5 audit's bug backlog, closed in severity order: four critical, six major, four minor
(PR `#890`). No config key, command or wire format changes — every entry is a place where the code
disagreed with something it already promised, so this is a patch release.

### Fixed

- **An unattended gate cannot be talked out of its refusal** (`#848`, `#850`). A Telegram turn
  refused `ask`-policy calls as the lane's rule and then reported the refusal as the user's decision,
  so `[cli] approval = "smart"` could rule `Allow` over `shell` from an unattended message; and a
  store error reading a session's origin failed *open* onto the human's agent. Bot and unattended
  gates now answer `Decider::Policy` and `can_ask() = false`, and an unreadable origin is an error.
- **A closed tab stops spending** (`#851`). The SSE body held only the receiver, so a reload, a
  closed tab or a lost connection left the turn running to its iteration budget while holding a chat
  slot. The stream carries a drop guard that fires the run's own `Cancel`; this supersedes #643's
  "closing the page does not stop the run", which assumed a re-attach route the dashboard never had.
- **Cron edits are serialised** (`#852`). The dashboard's four cron mutations read and rewrote
  `jobs.toml` with no lock, so two saves from two tabs lost one edit while both answered `200`.
- **A Telegram lane no longer wedges on one slow turn** (`#868`). Each turn is its own task on the
  lane runtime and the poll loop keeps reading; replies retry a 429 (honouring `retry_after`) instead
  of dropping the rest of a chunked answer; and a Telegram turn is registered where `/stop` and
  `POST /api/runs/:id/cancel` look. An attachment's `name` is one bounded line, and `/stop` typed
  mid-run cancels instead of being steered to the model.
- **Config, doctor and the context prompt tell the truth** (`#867`). An unreadable `config.toml`,
  profile overlay or `.env` is reported instead of loading defaults; `--config` moves `memory/` and
  `scripts/` with it; an overlay's `[[mcp]]`/`[[provider.route]]` merge by name instead of replacing;
  `ECLIPSE_REASONING_EFFORT` is actually applied; `config set provider.judge` is route-checked; a
  context file dropped for the budget is announced at startup; `context show` and `compact` build the
  same system prompt a run sends; and doctor checks the file that was loaded.
- **One bot conversation, one image-seen transaction, no non-audio upload** (`#871`). Two messages
  arriving together each opened a live bot session; `set_image_seen`'s deferred transaction lost the
  marker under a concurrent writer; and `transcribe` would upload any workspace file to the
  transcription endpoint under the `read_file` policy.
- **Nothing is guessed onto the wire** (`#872`). An MCP server's banner line on stdout no longer
  fails the handshake, the handshake's stray debug print is gone, an undeclared backend is sent only
  a reasoning rung it knows, and no `max_tokens` field is invented for a profile that says it takes
  none.
- **The TUI draws one frame per frame** (`#870`). A streamed reply painted once per token; deltas now
  share a 33 ms frame while a keystroke still paints at once.
- **Smaller ones**: the setup wizard's config is proved by loading it and put back if it does not
  (`#869`); a route a role names is not "unreachable" (`#875`); a burst of sign-in guesses cannot buy
  free tries (`#876`); `verbatim_users` counts what it sends and `speak` does not overwrite a file
  (`#878`); a repaired MCP hook call still meets the later hooks (`#879`).

## [0.19.5] — 2026-12-05

Six of the 0.19.x audit's findings, plus the one a person hits first: a long answer was cropped to the
window while it streamed and then arrived in a single jump. No config key, command or wire format
changes here — a cancel that was never registered, disk work on the wrong thread, a window that
cropped instead of scrolling, and a handful of sentences that named the wrong cause.

### Fixed

- **A streaming answer is followed instead of cropped** (`#837`, PR `#838`). The live region holds
  the turn being written, and a reply that grew past it was drawn as its last nine rows for the whole
  run: the screen did not move, the head of the answer could not be reached, and the finished block
  then arrived in one jump of its full height. The front of a still-growing answer is now handed to
  the terminal's scrollback as it arrives — `view::tail_chunk` cuts at the line that will start the
  window, using the same wrapping walk `wrap` uses, and the first chunk carries the rule and the name
  the block would otherwise never get. The hand-over is measured in characters, so a resize mid-run
  cannot print a line twice or skip one; a chunk already printed keeps the wrapping it was printed
  at, which is the bargain a shell's output makes. A short answer never triggers it, and the block
  still counts as finished only when its remainder is printed, so nothing is printed whole after
  being printed in part. `docs/TECHNICAL.md` says how the two watermarks coexist; `docs/USER.md` says
  what a person sees.
- **A `/loop` or `/goal` tick is cancellable, and the dashboard's IO is off the worker** (`#775`, PR
  `#838`). A tick ran a real turn with nobody watching and registered its `Cancel` nowhere, so
  `/stop` and `POST /api/runs/:id/cancel` answered "nothing is running" while a model turn was in
  flight on that session, and only process exit could end it. A tick now inserts the same `LiveRun`
  row a chat run does (`TickedRun`, removed on drop), so both cancel paths reach it. The session
  rename/pin/archive/delete handlers, the three cron writes, and every `reload_config` (settings,
  context, problems, MCP, attachments) moved off the async worker onto the blocking pool — the store
  is rusqlite behind a mutex and `reload_config` re-parses the TOML, the overlay and `.env`, and
  both were stalling a worker the whole server shares. The loop sweeper's `live_goals` and
  `loops::all` reads go the same way, and a tick's reply now comes from `RunResult` instead of
  re-reading the session's whole transcript per tick. The audit's other findings in this area were
  already fixed on `develop` (`/api/providers` probes in parallel, the attachment cap with audio, a
  failed config load named as one, the store error on the page, the MCP refusal text), and
  `/api/sessions/:id/plan` and `/children` are kept as the documented API they are.
- **The API-session prune runs off the worker** (`#776`, PR `#838`). `prune_api_sessions` is a
  list-and-delete loop under the store mutex, and the hourly tick called it inside `tokio::spawn`
  with no `spawn_blocking` — so the first tick after downtime stalled every request that needs the
  store. It is a `spawn_blocking` call now, with the join error reported as itself.
- **Two edits of one file cannot lose one another, and a refused connection is not a timeout**
  (`#779`, PR `#838`). `replace_file` wrote one temp name per process, so with
  `[tools] concurrency > 1` two `patch` calls on one file shared it and one edit vanished while both
  reported success; the name now carries a counter, and a per-path async mutex (`tools::lock_for_edit`)
  holds a patch's read-modify-write so the second edit starts from the first one's result. `patch`
  counts hit line numbers incrementally instead of rescanning from the start of the file for every
  hit, which was quadratic on a 4 MiB file with `replace_all`. `execute_code` binds the bridge before
  it writes its script and creates it `0700` at `open`, and `Bridge::bind` makes its directory `0700`
  at creation and removes it when binding fails. `skill_manage`'s "a script: `shell` can run it"
  warning normalises `./scripts/x` and `scripts\x` the way `writable` does. `web_search` reports a
  refused connection or an unknown host as "could not be reached" and keeps "did not answer within
  N s" for a timeout (`http::get` now carries `HttpError` with `timed_out()`), and a bad
  `[search] time_range` is refused when the tool is built rather than on the model's every call.
  The three skill tools walk the library on the blocking pool (`discover_only` re-reads every
  `SKILL.md`, and `skill_manage` also writes), and `LANGUAGES` loses a third field nothing read.
- **`/goal` cannot be started by accident, and the budget ends a goal whatever the judge said**
  (`#787`, PR `#838`). `/goal gate` with no argument fell through to `Start` and began a
  twelve-turn goal called "gate"; it is now refused with the two things it could have meant
  (`/goal gate <cmd>`, `/goal gate clear`). `--gate` is taken as the raw tail of the line, so
  `grep -c 'a  b' f` runs what was typed instead of a re-joined copy, and `unquote` only strips a
  pair that has no inner quote — `"make a" && "make b"` is two commands, not one quoted one. A goal
  whose last allowed turn came back `Unreadable` stayed `Active` at `turns == budget` forever, so the
  read-out said "active 2/2" and no turn was ever owed again; the budget check is now one rule after
  the verdict rather than a branch in the `Continue` arm. The automatic migration pass stays silent
  when every step is skipped, so "moved an older install into …" is no longer printed on every
  command; `eclipse migrate` still prints the kept lines.
- **A broken store is named, and a unit's `Environment=` value is escaped** (`#789`, PR `#838`).
  `/profile` printed "no sessions yet" beside a store it could not open, which reads as work lost;
  it says "sessions unreadable: …" now, and a sessions directory it cannot list is named the same
  way. `eclipse gateway install` escaped `ExecStart` but not the `Environment=` values, so a config
  path holding a `"` produced one broken quoted string for systemd to refuse or truncate; both go
  through `systemd_escaped`.

## [0.19.4] — 2026-12-05

Three that belong together, found on a live box: the aux lane was reasoning when it was configured
not to, an approval that went to a person left no trace, and one route had to serve five jobs.

### Fixed

- **A route's own `reasoning_effort` reaches the wire** (`#830`, PR `#832`). One `Dial` built from
  `[provider] reasoning_effort` was handed to every route's provider, and
  `OpenAiProvider::build`'s `dial.unwrap_or_else(|| Dial::new(cfg.reasoning_effort))` discarded the
  route's own value — so `[[provider.route]] ovms` saying `off` sent `high`, and the aux lane
  (titles, the compaction judgement, the smart-approval judge) reasoned on every call. Measured on
  the box that found it: 10 s, 15 s and a 20 s timeout on three `web_search` verdicts, four sessions
  in a day whose naming call blew its 20 s budget, and a read-only search that reached a person as
  an approval card. `reasoning::Session` now carries the two levels that are not per route (the
  file's default and `/reasoning`'s override); each route gets its own dial from it, and
  `Agent::reasoning()` answers with the selected route's. `asks_off` also learns `off` and `false`:
  before this only `none` was the off switch, so a route that said `off` fell through the ladder and
  had its field *omitted*, which on a server whose thinking defaults to on is the opposite of what
  it asked.
- **An escalated call and a card answer are both on the record** (`#831`, PR `#833`).
  `Decision::store()` maps `Defer` to nothing, which is right for the waiting table and wrong for
  the log: a judge's hand-off vanished. And a card answered in a live run never reaches
  `approvals::decide_pending`, so the person's own decision was written nowhere — "the judge sent
  this to me and I allowed it" was unprovable afterwards. The log now stores `escalate: <why>`
  (`Decision::parse` reads it back as `Defer`, which is what the gate's answer was when the row was
  written), and a `Logging` approver inside the judge writes every answer whose decider is not the
  judge. `AllowAll` and `DenyAll` answer as `policy`, so `--yes` is not recorded as a person's
  decision. A deferral is still logged exactly once, when `eclipse approve` answers it.

### Added

- **A route per housekeeping job** (`#799`, PR `#834`). `[provider] aux` was one route for five
  jobs, so pointing it at a bigger model for better verdicts also moved session titles and the
  compaction judgement there. Three flat keys beside it — `approver` (the smart-approval verdict),
  `title` (the session-title rewrite), `judge` (the compaction verdict, a `/goal` turn's, and a
  `/loop --until` check) — resolved `own → aux → the run's route`, so a file that sets only `aux`
  behaves exactly as before. Each role gets its own provider built from its own route config, so its
  `reasoning_effort`, `timeout_secs`, `max_retries` and usage counter are its route's. The role
  table grows to one row per job, and `config check` names the one case where `aux` is dead weight.
  Shape v6: `CONFIG_VERSION`, `starter-v6.keys`.

## [0.19.3] — 2026-12-05

The audit list, second pass. Four branches off one verified state, one CI round each: the scheduler
stops leaving a removed job's anchor behind and re-anchors one that is retimed; a replayed call that
defers again ends the run instead of walking on with a dangling `tool_call`; `doctor` names the
fields that actually differ, and every declared route that nothing can reach; the update badge stops
starting a `git` process per render; a deleted session takes its pictures with it; HTML extraction is
linear again; and the pane stops dropping live blocks on `^L`. Every fix carries the test that
failed without it. One issue (#775) is partially landed and stays open for the four handlers that
still do their store work on an async worker.

Then the one that mattered more than the audit: smart approvals could refuse a destructive call
without a person ever seeing it, and could spend a verdict on a call nobody was asked about. Both
are fixed, with the refusal now naming who gave it.

### Fixed

- **Smart approvals** (`#825` `#826`, PR `#827`). The judge's prompt gave both `deny` and `escalate`
  a destructive call, so the live route refused `rm -rf` three times out of three while escalating
  `rmdir` — and `deny` is terminal, so a destructive call could be decided by a model and never
  reach the person. `deny` is now reserved for what needs no person, every consequential call
  escalates, an escalate carries the judge's sentence onto the card, and a refusal names who gave
  it (`the judge declined to run …`) instead of telling the model the user declined. Every card
  expires with `[cli] approval_timeout_secs` (120 s by default, `0` for never) and a lapse is a
  refusal by rule, not by the person. The judge is no longer installed on gates that cannot ask
  anybody, so a cron tick spends no verdict on a call that was already approved, a judge cannot
  overturn `DenyAll`, and `cronjob_manage list` stops asking. Shape 5: `CONFIG_VERSION`,
  `starter-v5.keys`, and the `USER.md` and `TECHNICAL.md` sections say what a destructive call gets
  and what a lapse does.
- **The scheduler and the runtime edges** (`#771` `#773` `#790`, PR `#820`). A removed cron job
  forgets its anchor, so a job created later under the same name does not inherit a `next_due`
  computed for the old one, and a job retimed from an interval to a calendar schedule is anchored at
  the edit rather than at the interval's last run. The goal judge and `--gate` take the run's
  `Cancel`: a stop during a slow judgement ends the run instead of waiting out the model's timeout.
  `tasks::write` names its own scratch file and installs with a link, so two entries written at once
  cannot share a temp name. `loops::clear` and its helpers are gone — nothing called them. A replayed
  call that defers a second time ends the replay in `AwaitingApproval` instead of returning `Ok`
  with a `tool_calls` no tool will answer.
- **The report and setup surfaces** (`#728` `#730` `#772`, PR `#821`). `doctor`'s profile-drift note
  names the fields that differ — including `name` and the model ids — instead of an empty list, from
  one walk that also derives the whole-struct comparison. `[provider] fallback` *is* the chain, so a
  route declared beside it is reported: a note in `doctor` with no repair, and a finding in
  `eclipse config check` text and `--json`, never an automatic append to the chain. Eleven smaller
  defects in `doctor`, `update` and the problems report: a missing `sessions/` no longer prints an Ok
  line beside its own warning, the tool-load problems `_skipped` was discarding are reported, a
  missing enabled plugin is reported once with its repair, one malformed `SKILL.md` is counted once,
  `Version` parses and orders pre-releases, the ancestry answer behind the update badge is memoised
  instead of running `git` per render, the exit wait uses the check's 2 s budget rather than the
  download's 20 s, and two dead public functions are gone.
- **The data path** (`#774` `#788`, PR `#822`). The attachments budget refusal no longer underflows
  (a debug panic, ~17 trillion MB in release) and names a command that exists; the note names the
  edge the copy really has instead of the step's limit; a resize helper is killed at a deadline
  instead of blocking the turn for ever; the helper is probed on first use rather than in every
  `Store::new`; originals and copies are written whole or not at all; and every deletion path — the
  dashboard, a prune pass, the API pruner — removes a session's pictures, not just the CLI's own
  command. `StaleLock` is no longer `cfg(unix)`, so a non-unix target builds; one bot row is read
  instead of the whole session list per message; and a judgement or goal row that will not decode is
  an error instead of a silently dropped row. `html::skip_element` is one case-insensitive byte
  search instead of lowercasing the remainder per skipped element; the `tool_search` description
  names `tool_describe` and `tool_call` rather than the phrase it was reading as; and `provider
  report` says `think: false` for an Ollama-native host instead of the cloud's `reasoning_effort`.
- **The pane, and five dashboard defects** (`#777`, part of `#775`, PR `#823`). `/new` clears the
  delegated children of the session it left; `^L` refuses to clear a transcript a run is still
  writing to; `wrap()` cuts a long unbroken token in one pass (7.24 s to 0.01 s on a 200 KB token)
  instead of re-measuring the tail inside every frame; and the `~` abbreviation requires a directory
  boundary, so `HOME=/home/bob` no longer turns `/home/bobby/proj` into `~by/proj`. In the dashboard:
  the MCP rename refusal lost its 22-space gap, a config that will not parse is reported as itself
  instead of "`[audio] transcribe` is not set", the per-turn attachment cap holds across a turn that
  also carries audio, provider probes run at once instead of one after another, and a store that
  cannot be read puts its own sentence on the page instead of rendering an empty sidebar.

## [0.19.2] — 2026-12-05

The audit list, landed. Twenty-one commits, no new setting, and nothing that was right before was
changed: a day of the fan-out found defects in every crate — a panic behind `execute_code`'s retry, a
session delete that could take a session a live run was holding, a streamed retry that paid twice, a
Telegram bot anyone who could message it could run — and one that a person could see, where a
provider row in the dashboard shut the model menu it was drawn in. Each fix carries the test that
failed without it.

### Fixed

- **The dashboard's provider step no longer closes the menu it is drawn in** (`#731`, PR `#817`).
  `loadModels` emptied `#modellist` before its only `await`, so the `<button>` whose click was still
  bubbling left the document; the document-level dismissal read that as a click outside, shut the
  menu and bumped `modelSeq`, and the fetch's answer was thrown away by its own guard. The dismissal
  now ignores a target the page has already replaced and a row's own redraw runs one task later, so
  `‹ providers` works on the way back for the same reason a provider row works on the way in.
- **A named first route** (`#735`, PR `#736`). `[provider] name` was a key nothing read, so the first
  provider was always called `default`; it is named now, and `default` stays its id.
- **Provider retries and deadlines keep their promises** (`#746` `#747` `#756`, PR `#801`). A streamed
  retry honours `retry_after_send = false` instead of repeating a billed request, a non-streamed reply
  is no longer killed at `timeout_secs` of generation time, and `/v1/chat/completions` acts on
  `max_tokens` / `max_completion_tokens` instead of ignoring them.
- **The tool surface** (`#740` `#741` `#743` `#744` `#778` `#791`, PR `#792`). The `ETXTBSY` retry
  retried by panicking, the bridge served one request at a time so a slow call became a "closed
  connection" while the tool still ran, the risk classifier missed the program after a wrapper's flag
  (`xargs -n 1 rm`), `patch` read a whole file before any size or type check, `bash -o pipefail -c …`
  was never classified, and `execute_code` dropped non-string `args` entries.
- **A delete cannot take a session a run is holding** (`#748` `#751`, PR `#796`). Deleting a running
  session unlinked its lock, let a second run start, and the old run re-created the row; `DELETE` is
  refused while a run holds it.
- **Search answers what was asked** (`#781` `#782` `#783`, PR `#807`). A named session is no longer
  answered from a global top-10, the 50,000-entry cap is reported instead of silently truncating, and
  `files_only` / `count` paging no longer mixes match units with file units.
- **Config and doctor honesty** (`#749` `#750` `#764` `#765` `#766` `#786`, PR `#806`). A set
  `ECLIPSE_CONFIG` pointing at a missing file is no longer ignored, an unreadable context file is
  reported rather than dropped, `doctor` respects `--no-mcp` and `mcp_timeout_secs` instead of running
  every server twice, checks the `.env` belonging to the config it was given, the dashboard's Problems
  report carries MCP start failures and tool rejections, and an I/O write failure is no longer
  reported as "failed to read".
- **`doctor` resolves `~` against the injected env** (`#737`, PR `#738`), so a test no longer asserts
  a property of the machine it runs on.
- **`doctor`'s tools warning measures what plugins and MCP add** (`#727`, PR `#739`), not the stock
  install's own built-in tools.
- **A frame lays out the turn in flight, not the whole session** (`#758`, PR `#805`), so every streamed
  token no longer re-lays out the transcript twice.
- **The full-screen interface's own defects** (`#759` `#760` `#761` `#762` `#785`, PR `#804`). The run
  clock measures the run rather than the launch, `/new`, `/resume` and `/clear` have the busy guard
  they were missing, `/cron` and `/gateway` no longer run synchronously on the event-loop thread with
  no timeout, cron rows are printed once instead of twice, and `!cmd &` no longer holds the composer
  until the background process exits.
- **A loop tick that never ran no longer says its condition was met** (`#742` `#752`, PR `#798`), and
  the gateway's sweeper stops retrying a failing turn every five seconds for ever.
- **A Telegram bot answers only the chats its owner listed** (`#753` `#754`, PR `#797`), and a failed
  turn tells the sender instead of only the log.
- **Flares** (`#755` `#780` `#784`, PR `#794`). Unspent iterations are refunded instead of dropping
  jobs 5..N under the default config, `speak` / `transcribe` no longer bypass the `write_file` /
  `read_file` policy, and a refused merge keeps the work it would have deleted.
- **A `git` that hangs is bounded** (`#757`, PR `#809`): 120 s and a named `TimedOut`, and the worktree
  phases leave the runtime worker so a stuck run cannot stall `/healthz`.
- **`find_mvhd_duration` caps `moov` nesting** (`#763`, PR `#795`), so a crafted MP4 cannot walk the
  stack off its end.
- **`replace_markers` no longer slices a multi-byte character** (`#745`, PR `#793`), or the text after
  a marker.
- **MCP, plugins, hooks and skills, eleven defects** (`#352` `#768`, PR `#815`): a recall on the
  blocking pool, a failing `after_tool` hook named instead of ignored, a hook with no `command`
  dropped at load, an inline `[[prompt]]` text cut to a bound and the bound said, a multibyte body
  split across reads arriving whole, a `tools/list` cursor that repeats an error rather than a silent
  cutoff, a blocked stdio write bounded by the call deadline, and a symlinked skills directory walked
  with the cap reported.
- **Config and routing, three defects** (`#770`, PR `#816`): a reused stream index no longer merges two
  parallel tool calls' arguments, the `shown` counter counts every delta rather than only `Text`, and
  `latency_ms` includes time-to-first-byte.
- **Five small defects in audio, flares and worktrees** (PR `#814`). The flare ledger stops calling a
  dropped run `cancelled` and checks `failed` first, a one-to-three byte upload no longer panics the
  upload check, a streamed WAV header no longer makes a ten-second clip 6.7 hours long, an unreachable
  host is no longer reported as a timeout, and `CallCgroup::drop` stops blocking an async thread for
  200 ms and claiming it cleaned a directory it did not.

## [0.19.1] — 2026-12-04

Two things about the top of the screen, both of which were true before only in the narrowest
case: a list of thirteen rows showed ten of them, and the region above the composer showed the
plan and nothing else about the run that was doing the work.

### Added

- **One panel above the composer, holding the whole of the work** (`#723`). The plan had the region
  to itself; a background run, a message waiting for the run to read it, and a child the run
  delegated all existed and none of them were visible without a command. The region is now four
  sections in a fixed order — plan, background, queued, delegates — drawn by both fronts from
  `eclipse_core::panel`, inside one height budget rather than one per section. An empty section
  draws nothing; a section with news opens itself and names the row that opened it (a task that
  `died`, a child that `failed`); what does not fit is one `+N more in /activity`, and `/activity`
  prints every section and every row. The queued section lists the words of each waiting message
  rather than a count, and a message leaves the list when the run reads it. A delegated child is
  recorded in the store — route, session, tokens, whether it failed — so its row outlives the
  process that ran it, and `enter` on it opens a session `eclipse sessions` already lists. The
  region takes no key: with an approval or a question up it is a read-out.
- **`GET /api/sessions/:id/activity` and `/children`**, and the page's `#panel`, so the dashboard
  draws the same four counts as the terminal from the same functions.

### Changed

- **Thirteen rows in the live region, seven of them for a list** (`#726`). The region was ten rows
  and the chrome of a list — header, filter, footer — left six rows for names, so a picker or the
  command menu showed six of what it had. The region is thirteen now, both lists are
  `3 + rows` with seven rows for names, and a list that does have more says how many: `… 19 more`
  in the menu, or the picker's footer count, rather than a silent truncation.

## [0.19.0] — 2026-12-04

Seven merge requests, and the shape they share: four things this build did one at a time now happen
as sets. Background runs get one list every surface draws, a bot gets a lane of its own, a shell call
gets a cgroup of its own, a flare gets a worktree of its own, and a run that used to guess gets to
ask.

### Added

- **One list of background runs, on every surface** (`#713`). `/bg` and the tool that answered it
  wrote a run nobody could see afterwards: `bg list` was the only view, the registry lived in one
  process's memory, and the dashboard had no idea a run existed. A run is now a row in a small table
  — id, task, state, exit code, when it started and finished — and three surfaces draw it: the
  REPL's `/tasks`, the interface's panel, and a `GET /api/tasks` the dashboard's pane reads, with a
  kill that reaches a run whichever surface asked. A gateway restart no longer loses the list.
- **A Telegram lane** (`#509`). A bot is a declared identity — `[bots.<name>]` with a token and
  instructions — and its conversation is a session with `origin = "bot:<name>"`, so the store,
  compaction and the cost ledger are reused rather than re-implemented. The adapter polls the Bot
  API from inside the gateway and answers each update as a turn; single-lead routing keeps the one
  bot named for a chat from being answered twice, and a lane that cannot reach Telegram says so and
  leaves the dashboard up.
- **`[audio]`: a lane for transcription and speech** (`#648`). `transcribe` and `speak` name a route
  each, `max_seconds` bounds a clip, and `allow_cloud = false` refuses a cloud route at load rather
  than the first time someone speaks. `eclipse audio transcribe|speak` reach the same code, the
  voice room's models are the routes it names, and the dashboard's microphone uses it.
- **`question`: a gate whose answer is words** (`#714`). Until now the only thing a run could ask was
  an approval in three fixed words about one tool call, so a model facing an ambiguous instruction
  guessed and wrote the guess to disk. `question` takes two to nine options and hands the model the
  labels verbatim — never an index — plus any line a person types, or a decline that says what to do
  instead. All three fronts answer it: a modal in the interface, a numbered prompt in the REPL, a
  card with a button per option in the dashboard. An unattended run is told it is alone and carries
  on; `--yes` approves tool calls and does not pick an answer.
- **`/route`, and providers that are addresses** (`#718`). `/model` asked *which provider first*
  whenever a config had two routes, including this project's own starter file, where a `fallback`
  hop and a `delegate` lane sit beside one `base_url` — two routes, one box, and answering the
  question pinned a lane as a side effect. Providers are now grouped by address (`router::providers()`)
  in `/model`, in `GET /api/providers` and in the dashboard's step: one row per address with its
  lanes under it, `current` naming the lane the next turn starts on. Choosing a model never pins a
  lane; `/route` does, and `--route`/`ECLIPSE_ROUTE` do it for a run with no interface.
- **Write-capable flares, behind per-flare worktrees** (`#171`). A flare run that asks for writes gets
  one git worktree and one branch per child off the run's base commit, and a single merge back.
  `shell`, `script`, `execute_code` and `memory` stay out of a flare's registry whether or not it
  writes; the read-only registry is still the default; a merge that would collide refuses and names
  the file instead of letting the last writer win; and a run whose worktrees cannot be created
  refuses before it starts.

### Changed

- **A `shell` call is bounded by the kernel, not measured after the fact** (`#242`). Each call runs
  in its own cgroup v2 with every process it starts inside it, so the memory and pid ceilings are
  enforced rather than observed, and a call that overruns dies with its children. Startup reports
  whether cgroup v2 is present — a box without it says so instead of pretending the bound holds —
  and `[tools] shell_memory_max_mb`/`shell_pids_max` are checked at load.

### Fixed

- **A second endpoint is a provider; a lane is not** (`#712`, `#718`). The cloud preset, the custom
  profile and the pickable second address all landed, and the follow-up above keeps a config with
  one address from asking a question about two.

## [0.18.0] — 2026-12-04

### Added

- **The dashboard remembers which session you were reading** (`#643`). The address in the bar is
  now the session on screen, so a reload — or a bookmark — opens that transcript instead of a blank
  pane, and `/new` clears it again. A link whose session was deleted opens the newest one and says
  so once rather than drawing an empty conversation under an id that no longer exists; the page
  asks one small endpoint (`GET /api/boot`) for that order instead of deciding it itself, and the
  order is the store's own, the same one the sidebar draws.
- **A plan lives in a list, and every surface draws it** (`#657`). The model could keep a goal but
  not a plan: on a job with eight steps the steps existed only as sentences, compaction guessed at
  them through `THREAD_WORDS`, and the order was rebuilt from the last few messages each turn. The
  `plan` tool landed in the previous release with nothing reading it; this is the half that puts it
  on screen and into the handoff. The plain REPL prints `plan 3/8 · next #550` on the line above the
  prompt and `/plan` prints the steps (`--all` for what is finished); the full-screen interface
  draws the same summary and the steps still to do as a panel above the prompt, hoisted out of the
  transcript so the `plan` call stays the one line every tool call gets and its list never scrolls
  away; the dashboard draws the same panel above the composer, fed by the live run and — on a
  reload — by `GET /api/sessions/:id/plan`, both built by one function from the same rows, so the
  two can only agree about which step is in progress. Compaction quotes the active steps into a
  `## Plan` section beside `## Original Request`, still one line per step, ids and all, finished
  steps left out; *Open Threads* stays because it catches what was never a plan. The handoff's
  cache key now includes the plan revision, so a document compiled before a write cannot hand the
  model a stale `in_progress`. Nothing new is gated: `plan` still has no `[tools]` key.
- **A message typed during a run is read by that run** (`#646`). Both surfaces used to make a
  person choose between stopping the turn and losing its work, or waiting and saying it too late:
  the full-screen interface swallowed Enter while a turn ran, and the dashboard refused the press —
  its Send button had relabelled itself Stop, so the only send control on screen was the cancel
  control. Now `Agent` carries one channel (`Steer`, a bounded queue in `RunOptions::steer`) that
  the loop drains at its iteration boundary — after a tool result, before the next model request —
  and appends as ordinary `user` rows: stored, drawn where they arrived, present in the model's
  next request. Nothing is spliced into a reply that is streaming, and a capped run's last request
  still carries what arrived before it went out. The interface's Enter steers and echoes the
  bubble; the dashboard's Send appends to the queue and Stop is its own control. Eight messages of
  four thousand characters, a refusal that names the cap, a readout that shows what is waiting,
  and a message that lands after the run settled becomes the next turn instead of disappearing.
  `/stop` and `esc` drop the queue, and say so. `eclipse run`, cron and the gateway's API turns
  carry the same channel and never fill it — a front with no keyboard has nothing to steer.

- **`/stop` is a command** (`#645`). Stopping a run had three spellings and all of them were
  gestures: `esc` in the full-screen interface, `⌃C` in the terminal, and a Send button in the
  dashboard that relabels itself Stop while a turn is in flight — which is also why the dashboard
  had no way to say it at all, since its composer refuses input while busy and `/stop` was an
  unknown word that went to the model as prose. The table now carries it for the full-screen
  interface and the dashboard, both reaching the same `Cancel` their existing gesture does;
  nothing running is answered *"nothing is running"* rather than silence, and the turn's own end
  reports how it went.

## [0.17.0] — 2026-12-04

Two commits: a display choice the file can own, and the config stamp 0.16.0 left behind.
`[cli] reasoning_display` — and the dashboard's, read through the same catalogue `/settings`
writes — lets the config file decide how much reasoning a surface draws, with `/reasoning` still
a process-local override that never writes the file. And 0.16.0 added `[search]` without moving
`CONFIG_VERSION`, so an upgraded file claimed a shape it no longer had and `doctor`'s "written
for shape vN" warning — the one finding that tells an install its file predates a setting —
could not fire. The stamp is 2 now, and `tests/config_shape.rs` freezes the shipped key list per
version, so the next key added without a bump fails the suite instead of shipping silently.

### Added

- **`[cli]` and `[web]` `reasoning_display`: the file's own default for what a surface draws** (`#647`).
  `folded` (the default), `full` and `hidden`, read once at startup, with `/reasoning` still a
  process-local override that never writes the file. The terminal's report names the file as its
  source until a keypress moves it, and the dashboard reads the same key through the same catalogue
  `/settings` writes — the page and the file cannot disagree about the words. Hiding a display stays
  a display choice, not a behaviour change: the text stays in the session either way.

### Fixed

- **`config_version` did not move when 0.16.0 changed the shape** (`#702`). `[search]` and
  `[tools] search` were added to the shipped file and `CONFIG_VERSION` stayed at `1`, so an
  upgraded config was stamped with a shape it no longer had: `config migrate` reported
  `1 -> 1`, `config check` said `ok`, and `doctor`'s "written for shape vN" warning could not
  fire — the one finding that tells an install its file predates a setting. The stamp is `2`
  now, and `tests/config_shape.rs` freezes the shipped key list per version, so the next key
  added without a bump fails the suite instead of shipping silently.

## [0.16.0] — 2026-12-04

Two things the loop was missing: an edit is shown as the diff it always was, and the agent
can look for a page instead of needing its URL first.

### Added

- **an edit is drawn as a diff** (`#656`). `patch` has always returned a unified diff and every
  surface threw the shape away: the TUI drew one line per call, the REPL flattened the hunk with
  `clip`, the dashboard put it in a `<pre>`. `eclipse_core::diff` is the one parse; the TUI draws
  a capped run of tinted rows under the call, the REPL prints the hunk whole (with the `+`/`-`
  column when colour is off), and the dashboard's row reads `patch <path> · +A −B` and opens to
  the same rows live and after a reload.
- **`web_search`: a client for a SearXNG you already run** (`#644`). `fetch` needed a URL you
  already had; there was no way to find one. `[search] url` names the instance, and the tool is
  registered only when it is set. One `GET <url>/search?format=json` (no key, no cloud fallback,
  no new dependency), rows of title, URL and snippet, read with `fetch`. An instance that is down
  is an error naming `[search] url` and the URL; a 403 says to enable `format=json`; zero results
  quotes the query. `setup` offers the question with a real probe, `doctor` re-probes it, and
  `web_extract` is deliberately not added — `fetch` already reads the page.

## [0.15.2] — 2026-12-04

Four findings from the audit's last pass, three of them places where two things that should have
been separate were one: a run's window, an agent's identity, a request's cost.

### Fixed

- **a bot's goal turn, tick and `/compress` ran on the human's agent** (`#573`). The sweeper took the
  app's *first* agent, so a scheduled bot executed its instructions with another agent's model,
  tools and skills, and `/compress` in a `bot:` conversation compacted the wrong conversation. All
  three paths resolve the agent through `AppState::agent_for` now, and `Agent::compaction_armed()`
  lets the test prove *which* agent was armed.
- **every run on an agent shared one taint window, and each `drive` cleared it** (`#549`). Two
  dashboard chats with `[tools] concurrency` above 1 — or two children of one delegate call —
  emptied each other's record of untrusted tool output, and the memory gate *is* a lookup in that
  record, so a write of fetched text was approved with no prompt. The window lives on the run scope
  now, created fresh per run, so one run cannot reach another's; the agent-wide plumbing that
  carried it is gone.
- **a turn could report another request's tokens** (`#558`). `take_usage()` is a single slot on the
  provider, and the title upgrade shares that provider when no `[provider] aux` is declared, so the
  numbers written into the session's cost and drawn on the context bar were sometimes its call's.
  `chat_stream_patched` returns the reply and its usage together now.
- **the provider list dropped `current` onto its own line** (`#689`). Only the model list drew the
  note beside the name, so every other list spent a line on it while the height budget charged one,
  and a short frame lost a route. The note rides beside the name in every list.

## [0.15.1] — 2026-12-04

0.15.0's changelog named three fixes that were not in it: `#683` was opened, reviewed and green, but
its branch had fallen behind `develop` and the squash merge was refused — and the issues were
closed by hand before anyone noticed the code had not landed. This is the same tree with those three
in it, and it is also the first 0.15 release on crates.io.

### Fixed

- **`approval = "smart"` was invisible, the dial forgot what `--global` wrote, and `/retry` trusted
  the last record** (`#593`, `#604`, `#605`). The one mode that settles calls without asking was the
  one the panel called `ask`; a `/reasoning --global` write left the dial reporting the old level;
  and a turn with two tool calls and one answer passed the parked-run guard and sent a history every
  provider rejects.

## [0.15.0] — 2026-12-04

The last twelve findings of the audit, and every one of them a place where the tool or its
dashboard said something it could not know.

### Fixed

- **the dashboard read three things wrongly** (`#576`, `#577`, `#582`). The Bots column measured
  against the Cron tab's clock, so before Scheduled Jobs had been opened every bot said "just now";
  emptying the session list left the rows from the previous draw on screen, and clicking one was a
  404; and the five non-chat panes hid `#stats` — one badge inside `#statsrow` — so the model picker
  and every other badge stayed at the foot of the Cron, MCP, Problems, Bots and Flares panes.
- **two ticks could both hold the cron lock** (`#566`). The takeover of an abandoned lock was a
  check-then-act: read the age, decide, write. Two ticks in the same millisecond both proceeded and
  ran every due job. The file is held with an OS `flock` now, so a holder is displaced only by
  ending.
- **the run button lied about both ends of a run** (`#578`). A job's first-ever run re-enabled its
  button while it ran, and a run that started and finished inside one poll left the row saying
  *running…* until reload.
- **a rename threw away the value it had just moved, and three documented spellings were refused**
  (`#536`, `#545`). The rename wrote the value under the new name in the text but not in the parsed
  file, so the settings loop took the new key for a missing one and wrote the shipped default over
  it. And `context.compact_at 0`, `agent.max_iterations 0`/`-1` and a comma list for
  `agent.prompt_blocks` were each refused with a message about kinds.
- **`approval = "smart"` was invisible, the dial forgot what `--global` wrote, and `/retry` trusted
  the last record** (`#593`, `#604`, `#605`). The one mode that settles calls without asking was the
  one the panel called `ask`; a `/reasoning --global` write left the dial reporting the old level;
  and a turn with two tool calls and one answer passed the parked-run guard and sent a history every
  provider rejects.
- **the manual was rewritten by the old binary, and never on the release channel** (`#602`). The
  page describing the new build was written by the one being replaced. It is written by
  `<prefix>/bin/eclipse config docs` now, from both channels.
- **`compact verify --json` could not say whether anything would be dropped** (`#606`). `messages`
  is the size of the middle, which for a short session is the whole transcript; the measurement
  carries `total_messages` and `drops`, and `compare` prints the "nothing is over the rail" sentence
  `verify` already had.

## [0.14.0] — 2026-12-04

The rest of the same audit, again in batches: twenty-five findings, and every one of them a place
where Eclipse reported something other than what happened. Two of the batches were about a run
that is stopped rather than a run that finishes, which is where most of the damage was.

### Fixed

- **the gateway trusted the body before the token, and probed the wrong model** (`#574`, `#575`).
  The bearer was read by the extractor, so a request with a large body and no token was parsed
  before it was refused; it is a middleware now, in front of the body limit. `/v1/chat/completions`
  also took the default 2 MB while the web app took its own limit, and the model probe used the
  first route's endpoint and key instead of the selected one's, so a probe could pass for a route
  that would fail.
- **the dashboard wrote its own state wrongly in four places** (`#572`, `#579`, `#580`, `#581`).
  `fill` substituted templates into substituted text, so a session title containing `{{` could
  reach the page as markup; a search hit from the archive lost its session name; the sign-in hint
  checked for the literal word `Origin` instead of its value; and the `/api/chat` verb branch
  passed an unvalidated id where the session routes validate.
- **a flare's concurrency was decorative and a cancel could not reach a child** (`#554`, `#555`).
  `max_concurrent` was read and never spent, so ten flares ran ten at once; each child now holds
  one permit of `slots.total`. A cancelled flare left a row in `flares.json` that nothing could
  cancel, because the running process held its own token until exit — the token is armed by a
  store poll now and the child stops on it.
- **a second rename was dropped and the migration could half-apply** (`#563`, `#570`). The user's
  rename wrote the model's title over itself, and `rename` blamed the id; the schema migration ran
  as separate statements, so an interrupted upgrade left a schema that reported success and a
  `schema_version` that said otherwise. It is one `IMMEDIATE` transaction.
- **a stopped `!` command and a `/bg` child outlived their stop** (`#583`, `#585`). `!` ran in the
  caller's process group, so the ceiling killed the shell and left the pipeline; it now runs in its
  own group and the ceiling kills the group before draining. `/bg` never reaped its child, and a
  write starting while the row still said `starting` clobbered it.
- **a run stopped mid-thought said it was still thinking** (`#615`, `#590`). A cancel arrives as
  `on_done`, which settled only the last reply: a `thinking` line and a running `⏺` stayed open
  forever. And the cursor was hidden before the first read in the approval menu and restored only
  on the normal path, so three unreadable events or a `?` on the way out left it hidden for the
  rest of the session.
- **a plugin that timed out kept its grandchildren** (`#569`). The group was set at the spawn and
  `kill_on_drop` armed, but drop signals the direct child only, so a plugin that shelled out left
  its grandchild running past the timeout. The timeout kills the group and reaps it.
- **`setup --config` wrote a file it had not read** (`#587`). The wizard asked every question about
  the file the process had loaded, which was not the one `--config` named, so a second run
  overwrote the first run's answers with the defaults.
- **the full-screen terminal's four blocks** (`#607`, `#608`, `#609`, `#610`). A goal that continued
  into a second turn lost its cancel handle; the print boundary was the last block rather than the
  first unfinished one, so a reprint could cut a block mid-line; the approval modal outgrew the
  live region; and `j`/`k` were eaten by the command menu.

### Changed

- **five documented claims were false** (`#611`, `#613`, `#616`, `#617`, `#618`). The README's
  install example used a prefix `--purge` then refuses; three files said the scripts directory is
  first on `PATH` when the code puts it last on purpose; the named-profile state paths did not
  exist; both slash-command tables were missing five commands and described `esc` as stopping a
  run when it denies one call; and the web's own account of `/healthz`, the CSP, the login throttle
  and the session routes was wrong on all four counts.

## [0.13.4] — 2026-12-03

The same audit, worked in batches instead of one issue per pull request: twenty findings, and
every one of them a place where the tool said something it did not do. Three of the batches were
one file family each, so a fix could not quietly contradict its neighbour.

### Fixed

- **`config` wrote the wrong key and reported success** (`#535`, `#540`, `#541`, `#546`). A
  `[[provider.route]]` header did not end `[provider]`, so `config set provider.timeout_secs 45`
  edited the route's value and `config get` showed the route's as the section's; `set_in_text`
  validated the route keys but not `provider.fallback`, and never re-ran `context.validate()`, so
  an out-of-range `compact_at` or a `fallback` naming a route that does not exist was written and
  then refused by every later command; an MCP per-tool policy rendered its tool name as a bare TOML
  key, so `a b` did not parse and `mcp add` rejected its own output; and `cli.approval`'s choices
  left out `smart`, which has shipped since `#340`, so the dashboard could not offer it.
- **a path, a variable and a profile were applied where there was no room** (`#542`, `#543`,
  `#544`, `#537`). `bot_memory` joined `[user] memory_file` onto `bots/<name>` and `Path::join`
  discards the prefix for an absolute path, so every bot read and wrote the operator's own
  `MEMORY.md`; an exported `ECLIPSE_BASE_URL`/`ECLIPSE_MODEL` invented a `default` route in a
  routes-only config and `validate_routes` then refused a file that loads from a clean shell;
  `--profile default` split one install across `profiles/default/` and the root; and the catalogue
  said an unlisted hook "runs after the ones that are", while `hooks.rs` does not run it at all.
- **`shell_isolate_hide` hid the directories and missed the files** (`#552`). `~/.netrc`,
  `~/.git-credentials` and a `.env` were neither hidden nor reported — the files the setting exists
  for. A file now gets `/dev/null` bound over it, the overlap test resolves both sides before
  comparing, and every skipped path is reported with its reason instead of vanishing.
- **the MCP transport lost working servers** (`#564`, `#567`, `#568`). The stderr reader kept its
  tail with a byte-range `drain` that panics mid-character, killing the thread that drains the pipe;
  `sse_payload` split only on `\n\n`, so a CRLF server's notification and reply arrived as one
  unparsable blob; and an expired `Mcp-Session-Id` was re-sent forever, so a server restart broke
  every tool until Eclipse restarted. The HTTP body is also capped now, as stdio already was.
- **a standing goal could not be stopped** (`#584`, `#589`, `#591`, `#592`, `#594`). Every outcome
  of a goal turn fell through to the same `continue`, so Ctrl-C re-fired it and an error spun;
  `doctor --fix --json` reported the findings it had just repaired and exited 1;
  `eclipse approve` ignored `--yes` on the resumed turn and put markdown colour on stdout;
  `flares run --dry-run` pruned stored sessions and could still call tools; and `eclipse run -`
  drained stdin, so every gate answered "declined at the prompt" — a refusal nobody made.
- **a cancelled run left a row nobody could cancel** (`#553`), and a deferred resumed call was
  recorded as a tool error with its approval row deleted (`#556`), and a `tracing` guard was held
  across an `.await` inside `join_all` (`#557`), polluting the span stack whenever
  `tool_concurrency > 1`.
- **`setup` kept the policies and the profile the file already has** (`#586`), and **every tool
  that starts a process answers to the same sandbox** (`#550`).

### Added

- **a unified diff is parsed once** (`#656`) and **a plan the session keeps** (`#657`), with the
  `plan` tool that writes it. Both are public API in `eclipse-core` with no renderer yet: they are
  groundwork for the panel work, and the version that ships them to a person is 0.14.0.

## [0.13.3] — 2026-12-03

The remediation pass over the `agy` audit: thirteen findings, every one of them a place where the
tool told a person something untrue, or told a model something that let it past a gate.

### Fixed

- **`config explain` printed a secret's live value** (`#595`). Redaction existed for `config show`
  and nowhere else, so the command whose whole job is explaining a setting read the value out loud.
  Both surfaces now share one rule, and it keys on the *name* — `token`, `secret`, `password`,
  `api_key`, `*_key` — rather than on a list of known fields, so a setting added tomorrow is
  covered the day it is added.
- **`config show` printed the credentials in an `[[mcp]] url`** (`#539`). An MCP entry keeps its
  endpoint under the bare key `url`, which the URL rule did not match, so
  `https://user:pw@host/mcp?token=…` went into a printout documented as safe to paste into an issue.
  The same endpoint was printed verbatim by the `http <url>` line `mcp list` shows; both are
  scrubbed now, and a URL with nothing to hide still reads exactly as written.
- **`judge::parse_reply` read a refusal as consent** (`#551`). The allow arm matched the first word
  of the line and the separator list included a bare hyphen, so `allowed: false` and
  `allow-list check failed — deny` both came back as `Allow` and the gated call ran with no card.
  Only a line that *is* `allow` is permission; the prompt gives `deny` and `escalate` a reason after
  a colon and gives `allow` none.
- **`approve --list` printed model-controlled text raw** (`#588`). The listing is the text a person
  reads immediately before typing `--all`, and a newline in a path printed a second, invented row
  on it. Both fields now go through the same escaping the approval prompt already used.
- **a `.env` read error was treated as an empty file** (`#538`). `unwrap_or_default()` turned
  `EACCES`, `EIO` and invalid UTF-8 into `""`, and the write that followed replaced `.env` with one
  line — saving a variable destroyed every other secret in it, with a success message. `NotFound` is
  an empty file; anything else is a refusal that leaves the file alone. The value is read back
  through the loader after writing, so a line that does not survive its own writer is reported
  instead of passing as saved.
- **`settings set` replaced the file before it knew the result loaded** (`#596`). An edit that the
  next run would refuse is now caught before it becomes the file on disk.
- **a piped `web passwd` read the password as the username** (`#597`), and could echo it. It now
  asks for a name it can be given, and never prints what was typed.
- **`upgrade --dry-run` rewrote `config.toml`** (`#601`) on an up-to-date release install: a
  rehearsal that changed the thing it was rehearsing.
- **a release swap could leave a mixed install** (`#599`) with a marker that disagreed with the
  tree beside it. A swap that cannot write its record now goes back.
- **`/cron` always reported the timer as disabled** (`#600`) — on a healthy install, the one line
  that answers "will this job run again?" was wrong. The enable check now looks where the unit says
  its symlink is.
- **`gateway install` never restarted a running gateway** (`#603`), so a rewritten unit kept the
  old process; `start` now enables what is already running instead of reporting it up.

- **`cron run` read the state and picked due jobs before it took the tick lock** (`#598`), so two
  ticks could both decide the same job was due and run it twice — the second read before the
  first had recorded its run, then found both run and lock finished when it asked for the lock,
  and decided from a snapshot that still said *never run*; the loser's save then put its older
  `cron.json` over the winner's counters. The decision happens under the lock now. A pre-lock
  read survives only to answer *is this tick worth a lock at all* — nothing is decided from it —
  and a tick whose only work is anchoring a newly added `daily` job counts as work (`#561`).
- **`decide_pending`, `clear_goal` and `set_goal` each wrote two tables in autocommit** (`#565`),
  under a comment claiming they were written in the same transaction as the answer. A `clear_call`
  landing between the ruling and its log row lost the entry that says who allowed the call, while
  the tool ran; a crash between `clear_goal`'s two deletes left a dead goal's judgements for the
  next goal on that session to inherit; a failed `set_goal` insert left the session row it had
  created behind. Each pair is now one `Immediate` transaction, which takes the write lock at
  `BEGIN` instead of at the first statement, so two processes settle who writes before either has
  half-written.

### Changed

- **the docs stopped describing a tool that no longer exists**: the dashboard serves `/yolo` and
  accepts attached pictures (`#614`), and file writes default to `allow` and are confined rather
  than prompting (`#612`).

## [0.13.2] — 2026-12-03

The release that reaches the registry: `eclipse-core`, `eclipse-web`, `eclipse-cli` and
`eclipse-gateway` are published to crates.io for the first time (`#241`).

### Fixed

- **`eclipse-web` now ships the logos it embeds.** `app.rs` read the mark and the favicon through
  `../../../assets/logo/…`, which resolves inside the workspace and nowhere else: `cargo package`
  ships only files inside the package directory, so the tarball carried neither asset and its
  verification died on `couldn't read …` before an upload byte left the machine. Nothing caught it
  earlier because the other three crates could not be rehearsed at all until `eclipse-core` was
  live — the strict publish order is what finally ran a real packaging pass on them. The two files
  now live in `crates/eclipse-web/static/` as symlinks to the single copies at the root, and cargo
  dereferences them into the tarball byte-identically: the rule `LICENSE` already follows, one
  source of truth per asset, no second copy to drift.
- **`eclipse-core` 0.13.1 is on the registry alone.** It published cleanly before `eclipse-web`
  failed, so the first version of the set is 0.13.2 rather than three companions under a version
  that was already spent. 0.13.1 of `eclipse-core` is left in place rather than yanked: it is a
  correct crate, and yanking it would only hide a number that already exists.

## [0.13.1] — 2026-12-03

A patch release: two bug fixes and an ordering fix, no features.

### Fixed

- **An `[[mcp]]` token kept in `.env` is now read.** `token_env` names a variable, and the value
  was looked up in the process environment only — but eclipse never loads `.env` into the
  environment; it parses it into the config, and every other credential (`base_url` keys, the web
  `auth_token`, the gateway) is resolved environment-first, file-second. So a token stored exactly
  where eclipse says secrets go was invisible to the one path that needed it, and the server it
  belongs to could not authenticate. The lookup is the same rule the rest of the build uses, not a
  second loader: the environment wins, `.env` answers when the environment does not, an empty value
  still means absent, and the refusal still names the variable without printing the token (`#516`).
- **The dashboard's MCP pane can edit an entry.** The pane's own comment called it "a viewer and an
  editor" while its routes were list / add / remove / enable / test: a typo could only be deleted and
  retyped, and the add form had no `token_env` field at all, so a server added from the page could
  never be authenticated. There is now `PUT /api/mcp/<name>` and an *edit* button on every row, and
  the form carries `token_env`. The write is a line-level edit, not a remove and an add: the entry
  keeps its ordering and any comment written inside its block, unchanged fields keep their exact
  lines, a field cleared to its default loses its line, and the config is re-parsed and read back
  before it is saved. A rename is refused by name — an edit does not rename. The listing also gained
  a `token` column saying `env`, `.env` or `unset` beside each entry, from the same lookup the
  connection performs, so a server that cannot authenticate says so without pressing *test* —
  including a disabled one, which is never tried at all. `mcp list` and `mcp test` say the same words
  (`#517`).
- **`sessions list` orders two rows written in the same millisecond the right way round.** The
  ordering was by identifier, compared as text, where `…-9` sorts above `…-10`; two rows in one
  millisecond are ordinary (a session cleared and rewritten in the same tick), and the wrong one
  came out on top. A tie now breaks by the order the rows were stored. This was also the one
  intermittent failure in CI (`#530`).

## [0.13.0] — 2026-12-03

### Added

- **Flares: N read-only sibling agents on one task, from the terminal and the dashboard** (`#171`,
  three parts). `delegate` hands one job to one child; `flares` hands N jobs to N siblings — each one
  a session (`origin = "flare:<run>:<n>"`) with its own route, its own small iteration budget, and a
  registry with the write tools **removed** rather than denied, so a `tool_call` bridge cannot reach
  them, two flares cannot write one file, and a read-only fan-out asks nothing at approval time.
  Effective concurrency is `min(max_concurrent, sum of the group bounds)` with `max_parallel`/`group`
  per route, so N flares on one local route are N sequential turns **by design**: what a run buys is
  isolation, not speed. A run keeps its own ledger (`flare_runs`/`flare_jobs`), so
  `eclipse flares run -n / --dry-run / list / show / cancel` answers after a restart and a cancel
  from one process reaches a run started in another — checked between children, so a queued flare is
  dropped before it pays for its first turn. The dashboard's **Flares** tab reads the same ledger:
  runs newest first with state, age, routes, job count and cost, a run expanding in place to its
  children, a child with a session opening in the ordinary transcript view, and a **dropped** child
  shown with its reason rather than as a blank row.
- **Bots: a declared identity with its own memory and one conversation** (`#509`). `[bots.<name>]`
  declares `instructions`, `skills`, `memory` and an `adapter` lane; the bot's conversation is a
  session with `origin = "bot:<name>"`, reused on every open, and that string — not a field in the
  send request — is what makes a turn run on the bot's own agent, so talking to it in the dashboard
  and talking to it through an adapter would be the same run. A bot writes to its own `MEMORY.md`,
  reads its own skills, and stays out of the human's `sessions list`/`search` and out of
  `session_search` unless the call asks for it. The dashboard grows a **Bots** tab that lists, opens,
  renames, clears and shows each bot's prompt; clearing archives the conversation and keeps the
  identity. No adapter speaks a lane yet — that is the next slice.
- **`/loop` — re-enter this session on an interval** (`#173`). Cron grammar and bare intervals
  (`30m`, `every 2h`, `0 9 * * *`), one state record per session, pause/resume/end, an owner-alive
  probe, and `--until` asked on the aux route so a tick can stop on a condition rather than a clock
  alone. A busy session records a skipped tick instead of queueing a run, and the dashboard sweeper
  fires ticks under an `Unattended` approver — a call that needs a card is refused with a reason,
  because no browser is listening to a tick's stream. In the plain REPL a tick is taken at the turn
  boundary rather than while someone types, and the `/loop` sentence says so.
- **`/goal` — a standing goal, judged after every turn** (`#172`). A request becomes a goal with a
  budget; after each turn one aux call answers done/continue/blocked through a strict three-word
  reader, the verdict is redacted, and a garbage answer twice in a row blocks rather than loops. The
  judge's command passes the gate through the `shell` tool, and the state machine (budget, done,
  blocked, pause/resume) is one pure function every front shares, so the TUI, the REPL and the
  dashboard cannot disagree about whether a session owes a turn.
- **Attachments: keep the original, send a copy that fits** (`#499`). An attached file is stored
  whole (hash-named, `0600`/`0700`) and a working copy is produced by whichever helper is present —
  `magick`/`convert`, then `python3` with Pillow, then `ffmpeg` — with a least-recently-used byte
  budget that prunes copies and never the originals. `MAX_UPLOAD_BYTES` (32 MiB) is the attach cap;
  the wire's 2 MiB picture limit applies to the copy. The user message carries a note naming the
  copy, the original's path, its size and its dimensions, so a turn can say what it was given.
- **The dashboard shows what the loaders complained about** (`#505`). `problems` collects, from a
  fresh read every call, the plugin manifests that did not load, the skills with their reasons, and
  the context-file notes — each with a kind, a source and a path — and `GET /api/problems` answers
  `200` even when the config itself failed, with `config_error` set. The sidebar button carries the
  count and the pane groups the rows by which loader said it, so a broken skill is one click away
  instead of a line on stderr nobody reads.
- **A third approval mode where the aux route decides** (`#340`). `[cli] approval = "smart"` installs
  a judge as a wrapper around whatever approver the front passed, so every front gets it: it answers
  allow, deny-with-a-sentence (which lands in the tool result), or defer to the person. Three
  consecutive failures silence it for the run, so a dead aux route degrades to asking rather than to
  guessing. The decision's *decider* is now recorded (`approvals.by`, an approval log), and the mode
  shows on the stats row next to the YOLO chip — the rule that a mode which decides without asking
  is on screen before the first call it decides.
- **A session-list section opens and closes, and stays that way** (`#345`). The date headings are
  controls now — a button, a chevron and the row count — and the state survives a refresh and a
  reload, because a collapse that forgets is the same annoyance as a stats row that forgets. A
  closed section's rows are not dropped from the page's model, so the open session's own heading can
  still carry its mark.

### Changed

- **The crates' internal dependencies are pinned, and a bump that forgets one fails the build**
  (`#241`). `cargo publish` needs a `version` beside every `path` dependency, and a pin goes stale
  the moment the workspace version moves — so `packaging.rs` reads the workspace version and every
  internal dependency line and refuses with the crate, the line and the command, and the release
  order (core, then web, then the two binaries) is asserted rather than remembered.

## [0.12.7] — 2026-12-03

### Added

- **MCP servers are a first-class part of an install, manageable from both the terminal and the
  dashboard** (`#352`, three parts). `[[mcp]]` now lives in `config.toml`, so a server no longer has
  to be published as a plugin: one loader reads both providers, the config wins a name clash and says
  which manifest entry it shadowed, and a tool reports its origin as `config:mcp:<server>`. On top of
  that: `eclipse mcp list` (source, command, policy, prefix, timeout, tool count — `failed` carrying
  the reason rather than a misleading zero) and `eclipse mcp test <name>`, which prints the
  `initialize` handshake it actually got — protocol version, the server's own name and version, the
  tools it listed. `eclipse mcp add|remove|enable|disable` edit exactly one `[[mcp]]` block, so a
  hand-written entry and the comments around it come back byte for byte, and every one re-parses and
  reads the entry back before it saves. And a pane beside the cron one in the dashboard does the same
  work with a table, a per-row on/off toggle, a test that reports the real handshake, remove with a
  confirm, and an add form — built on the same writers under the same config write lock, so the page
  and the CLI cannot drift apart. `plugins list` counts MCP servers instead of calling a server-only
  plugin empty, and both commands gained `--json`.
- **An MCP server with no stdio mode can be reached over Streamable HTTP** (`#502`). `[[mcp]]` gains
  `transport = "stdio" | "http"`, `url` and `token_env`; the connection becomes an enum of a pipe and
  a session, and everything above it — `tools/list`, `tools/call`, policy, prefix, the sanitising —
  never learns which one it is on. The async client is confined to one thread per exchange, so
  timeout and cancellation behave exactly as they do on a pipe.
- **The standing prompt is assembled per model family, with an off switch** (`#244`).
  `[agent] prompt_blocks` = `auto` (the default) | `off` | a list of names. `auto` resolves per model:
  the universal pair for everyone, the enforcement/execution pair for the families they were written
  for, `google-operational` instead of `execution-guidance` for Gemini and Gemma. `off` restores the
  pre-`#244` prompt — the sentence and the context files, nothing more. A name the build does not
  ship is a parse error, not a silent no-op.
- **`skill_search` finds a skill the index had to drop** (`#350`). A skill that did not fit the index
  budget used to be invisible to the model — the note naming it went to stderr, which only a terminal
  user reads. The index now ends with the count and the two verbs that recover a dropped skill,
  `skill_search` is that verb (keyword search over name, description and tags across every loaded
  skill), and `doctor` reports the truncation with the knob to fix it.
- **`omit` — the word that asks for no reasoning field at all** (`#278`). `#276` made an absent
  `reasoning_effort` mean the route's declared `medium`, which took away the only way to say "send
  nothing". The sentinel is that word, in the place a level goes: it is answered before the ladder
  and before the off switch, the read-out calls the outcome `not sent`, and `none` keeps meaning what
  it always meant — a field the model reads.

### Changed

- **MCP tools are deferred out of the box** (`#351`). A tool is described in every request whether or
  not it is called, and an MCP server is where forty of them come from; the deferral existed but
  defaulted to nothing and was invisible, so the cost was paid silently. A `deferred` pattern now
  matches a tool's name **or its source** (`builtin`, `plugin:<name>`, `plugin:mcp:<server>`), and
  `plugin:mcp:*` is the shipped default — MCP tools keep the name the server published, so they
  cannot be deferred by name. A wildcard that matches nothing is a filter over an empty set, not a
  typo, so only a literal name is reported. `doctor` builds the real registry and prices name +
  description + parameters per source, warning past 20 tools or past 4000 characters the built-ins
  did not contribute, and naming the heaviest source in its `fix:`.

### Fixed

- **A dead MCP server can no longer kill the command meant to report it** (`#352`). A server that
  exits before the handshake lands signalled the process with `SIGPIPE` — the CLI sets `SIGPIPE` to
  `SIG_DFL` so `eclipse … | head` exits quietly, and `mcp list` starts every server it lists. Both
  handshake writes now run with the disposition switched to `SIG_IGN`, because thread-scoped blocking
  does not help: a signal goes to any thread that has it unblocked. `mcp list` also no longer starts a
  disabled server at all, and `started` on a disabled row is false in both surfaces.
- **`config check` stops reporting a working key as a spelling nothing reads** (`#496`). A route
  inherits `[provider]`'s keys, so it inherits the list of keys that still mean something when they
  hold nothing.
- **One finding for the pile of lock files, not one per session ever run** (`#497`). `doctor` warns
  only for a lock naming a session the store does not have, and prints one line for a lock a run is
  holding.
- **`session_search` no longer answers with its own call** (`#498`). Rows that are a `session_search`
  call, or its answer, are skipped out of the hits, and a page of nothing but them widens the read
  instead of answering "no match".

## [0.12.6] — 2026-12-02

### Fixed

- **A route can declare that it can see a picture, so a local `llamacpp` install can use pictures**
  (`#491`). "Can this connection see" was only declarable in a plugin manifest — and per *wire*, not
  per route — so on an install where the same `llamacpp` profile serves a blind text model and a
  vision model, every picture was refused: `mode = "native"` correctly said the main model cannot
  see, `[vision] route` named a route whose profile declared nothing, and the refusal advised
  setting a key that did not exist. Routes now take `vision = true | false` in `config.toml` (and
  `provider.vision` through the settings catalogue), an explicit value wins over the wire profile in
  both the planning path (`route_sees`) and the provider (`can_see`), and `false` overrides a
  profile that says `true`. The refusal now names the route, its profile and the key to add instead
  of "set one", and `doctor` reports the state the shipped default starts in: `mode = "auto"` with
  no route that declares vision says every attach will be refused, and a blind `[vision] route`
  warns with the key to add.
- **`memory` writes that copy tool output from the same turn now ask before landing in `MEMORY.md`** (`#482`).
  `memory` used to be registered unconditionally as `allow` while its writes are injected into every
  later system prompt of the session, so text copied verbatim from a fetched page or command output
  persisted across turns without a prompt. It now defaults to `[tools] memory = "ask"` with a
  per-turn verbatim-overlap gate (`>= 40` normalised characters after collapsing whitespace and
  stripping reader `123|` / `123:` line prefixes): the model's own prose still runs without
  friction, while a tainted `add`, `patch` or `remove` prompts showing the source tool and the
  overlapping span before `MemoryTool::call` touches `MEMORY.md`. `[tools] memory = "allow"`
  restores the old un-gated behaviour; paraphrase is not detected and deliberately escapes the
  check.

## [0.12.5] — 2026-12-02

### Fixed

- **A job the agent schedules is described in full before it is approved** (`#370`).
  `cronjob_manage add` showed `cronjob_manage add backup (daily 03:00)` — a name and a schedule —
  while the prompt, `workdir`, `deliver` path and `route` were stored exactly as the model sent
  them, and the job then ran alone with every `ask` tool auto-approved. The approval line now
  carries a clipped prompt and every field that decides what runs later. The tool also builds
  through `cron::Draft::to_job`, the check a person's `cron add` already got, so a workspace typo is
  refused at approval instead of discovered at 03:00; a `workdir` or `deliver` outside the
  workspace is refused, a `~` path is refused rather than resolved by the timer against another
  home, and a field sent with the wrong type is an error instead of being ignored.

- **A picture now counts against the context budget** (`#387`). `estimate_message_tokens` counted
  `content` and `tool_calls` only, so a native picture cost nothing in `plan_windows`: a turn
  carrying pictures could pass the window with no compaction planned, and the request was refused
  where a drop should have happened. Each picture costs a flat charge — a data URL's base64 length
  says nothing about the tokens a model spends on the pixels — plus its name and any stored
  description.
- **A picture description is written as one transaction, and says whether it wrote** (`#384`).
  `set_image_seen` ran a `SELECT`, an `UPDATE` and an FTS `UPDATE` as three autocommit statements,
  ignored `db.fts` (so a build without FTS5 failed *after* the body had been written), and returned
  `()` for a message that does not exist — which a caller could not tell from a write.
- **A picture-only turn asks the describe route a real question** (`#383`). The dashboard composes
  an empty message into `--- attached picture: shot.png (image/png) ---`, and `sight` used that whole
  string as the question — so the default question in `describe_request` was unreachable from the
  web, and the marker was repeated back to the turn's model. Marker lines are structure now
  (`vision::asked_text`), and a message made only of them has no words.
- **The describe call can be cancelled, and its answer is capped and redacted** (`#386`). It was the
  one request in the loop with no `select!` on the run's flag, so Stop during a description waited
  for that route to answer or time out; and whatever it said was stored on the picture and re-sent in
  every later prompt. The answer is redacted, then cut at 8 000 characters with the cut marked.
- **`vision.mode` offers its three values** (`#424`). It was the one enumeration with no `choices()`
  arm, so the settings form and `config set vision.mode <TAB>` had nothing to offer for a key that
  accepts exactly `native`, `text` and `auto`; and a redundant `unsupported` arm came out of
  `refuses_images`, which `support` already matches.
- **An empty first message no longer takes the preview** (`#388`). A user row whose content was
  `""` stored `preview = ""`, and the listing's `COALESCE` fills only a NULL, so the session showed
  an empty title for the rest of its life even after a real message arrived.

- **A picture is decoded and checked when it arrives** (`#381`, `#380`, `#379`, `#382`).
  `ImagePart::from_data_url` sized the payload as three bytes per four base64 characters and never
  decoded it, so `data:image/png;base64,` passed (the bound was three bytes) and an invalid or
  mixed-up payload was stored for good and re-sent on every turn of that session. The payload is
  decoded once now, the cap is the decoded length, and the bytes have to begin like the type the
  data URL claims. The name is flattened to one line and capped at 100 characters, because it is
  interpolated into the block a model reads; an unnamed picture used to fall back to the item's
  value — the whole data URL in the message text, the store and the naming call. And the turn's
  body cap is derived from the attachment rules instead of a flat 4 MiB that refused two honest
  2 MB pictures with advice that does not apply to a picture.

- **A `kill` that arrives the moment `/tasks` shows a run is caught** (`#432`). `follow_signals`
  spawned the `SIGTERM` stream inside a task, so the handler was installed whenever the runtime got
  round to polling it — sometimes after the entry already said `running`. A signal landing in that
  window took the default action and ended the process outright, leaving a row that claimed to be
  alive behind a dead pid, and the transcript with no record of the stop. `signal()` registers the
  handler before it returns, so the install is synchronous now and only the wait is spawned.
  Measured with a harness that starts a background run and signals the instant its entry appears,
  under CPU saturation: **2 of 30 lost the stop before, 0 of 30 after**.
- **The dashboard drains on `SIGTERM`, not only on Ctrl-C** (`#425`). What `systemctl stop` and a
  container runtime send was killing the process outright, with in-flight runs, their tool process
  groups and their session writes still open — a clean stop that left the state directory mid-turn.
- **`/healthz` tells an anonymous caller only that it is up** (`#425`). The route is unauthenticated
  by design, and it was answering the version, whether a provider is configured, when the model was
  last reachable and the *names of failing cron jobs* to anyone who could reach the port. A job is
  often named after what it backs up. The report is behind the login; a probe gets `{"status":"ok"}`.
- **`Authorization: bearer …` is accepted** (`#425`). The scheme was matched case-sensitively, so the
  lowercase form RFC 7235 allows — and that several SDKs and curl examples emit — got a 401.
- **The browser cannot choose an unbounded turn count** (`#425`). `max_iterations` from the page
  refused only 0, so anything driving that route could ask for a bound that holds the model for as
  long as it liked. It is refused above 200, with the ceiling named.
- **Sign-in no longer runs PBKDF2 on an async worker** (`#425`). One attempt is milliseconds of CPU;
  a burst occupied every worker, and the throttle meant to slow an attacker was waiting behind the
  attacker's own attempts. The cron listing reads on the blocking pool for the same reason.
- **`/v1` refuses `n` other than 1 and says what it does not report** (`#425`). `n` was not parsed,
  so a client asking for three choices got one silently. The reply's missing `usage` and its always
  `"stop"` `finish_reason` are now documented rather than implied.
- **A script no longer shadows a real command under `shell`** (`#427`). The scripts directory was
  first on the `PATH` a `shell` call runs with, and `write_file` is `allow` — so a model-written
  script named `git` ran in place of the real `git` under every later `shell` call, including one
  you approved by name. The directory is last now: a real command wins, and a script fills only a
  name nothing else has.
- **An approval answer this build does not understand is a denial** (`#427`). `Decision::parse`
  read anything without a `deny:` prefix as `allow`, so a row written by another version — or a
  hand-edited `state.db` — became consent for a call nobody consented to. Only the word `allow`
  allows, and anything else is a denial that says what it did not understand.
- **`eclipse approve --index 0` no longer answers the first call** (`#427`). `saturating_sub(1)`
  made 0 mean 1, so asking for nothing approved the one call you did not ask about. Numbers start
  at 1 and 0 is refused.
- **A skill write is approved on what it will contain** (`#427`). The gate showed `skill_manage
  write_file greeter scripts/deploy.sh (412 bytes)`, and a file under `scripts/` is a program
  `shell` runs later without a prompt — the byte count was never the thing being approved. The
  summary now carries what the file opens with (whitespace collapsed, clipped by character) and,
  for a script, says plainly that `shell` can run it.
- **A supplied search pattern may not build an unbounded machine** (`#427`). The pattern is
  compiled before a single file is read and its NFA was only bounded by the library's 10 MB
  default; it is capped at 1 MB now, which leaves every real pattern untouched.
- **A replayed session draws the mark the live one did** (`#447`, `#392`). The dashboard inferred a
  call's verdict from its stored result text, which only works for a tool that prints an exit code
  or declines by name — so a `read_file` or `fetch` that broke stored a bare error sentence and
  replayed as `✓`. The verdict is now recorded beside the message (`tool_outcomes`, keyed by call
  id, written when the result is appended), and the live loop and a resumed `eclipse approve` both
  write it. The message shape is untouched, so the request the model receives is unchanged. A
  session recorded before the table existed has no verdict and still falls back to the text, which
  is the old behaviour and is documented as such.
- **A call that needs an answer, made from inside a script, is refused and told why** (`#453`). The
  bridge answered a deferral with "not approved yet; the call is waiting for an answer" — but a
  script is mid-execution and the parent turn is inside the `script` call, so there is no boundary
  to pause at and nothing would ever answer. It says the call was refused, and that the route which
  can wait is the model's own turn. `docs/USER.md` now has the three routes side by side: a model's
  call pauses, a script's is refused, a `delegate` child's pauses in the child's session and is
  settled there rather than resuming anything on its own.
- **A cassette is written for its owner only, and says what it is** (`#456`). `Cassette::save`
  used `fs::write`, so a recording landed at the umask's 0644 — and a cassette is the run verbatim:
  every message of every request it recorded, the tool surface, the replies. It is created `0600`
  now. It is deliberately **not** redacted: replay compares each live request with the recorded one,
  so a redacted cassette diverges from the run it exists to reproduce at the first turn that carried
  a key. `docs/USER.md` says plainly that the file is a secret, does not belong in a repository and
  does not belong in an issue.
- **A poisoned cassette index no longer fails the run with a mutex story** (`#456`). The record and
  replay providers both took their locks with `.unwrap()` on a counter; a panic while a guard was
  held poisoned it, and every later call died on `PoisonError` rather than on anything about the
  recording. The counter is recovered from the poison instead.
- **The MCP teardown test waits for the tree instead of one second** (`#432`, tests only). The pid
  check is a proxy for "the grandchild holding the pipe is gone", and a reaped-by-its-own-parent
  pid can take longer than a second to disappear on a loaded runner — which failed the whole-suite
  run about once in ten and never failed alone. The window is ten seconds, and the message names
  how long it waited.

- **Redaction sees a whole secret, and a cut never publishes half of one** (`#414`, `#415`). The
  output cap ran before the `redact-secrets` hook, and it cut on a character boundary — so a token
  that ended at `max_output_bytes` reached the redactor already half-written, and no length-bounded
  pattern matches half a key: `sk-abcdefgh` reads as prose. Two changes, one for each half of that.
  The cap belongs to the caller now and is applied *after* the loop hooks, and it backs up to the
  last separator inside a short window, so a fragment is dropped rather than published. With
  `[agent] trace_content` on, the 500 characters a span records are redacted first too — they were
  recorded raw, before the hook ran.
- **`password=…` is redacted whatever it looks like** (`#415`). The assignment rule scanned the
  value as a base64url run and required twelve characters, so `password=hunter2` and a password
  with punctuation in it — the shapes a `cat .env` actually produces — passed through untouched,
  and so did the same line inside an escaped JSON string, where the backslash in front of each
  quote made the scan give up. For `password`/`passwd`/`pwd` the value is any run without a
  separator, six characters is enough when something in it is not a letter, and one escape before
  a quote is skipped.
- **`docs/USER.md` says which surfaces redaction covers** (`#414`): tool results and the store, and
  not tool-call arguments, prompts, memory writes, cassettes or the dashboard's rendering of them.
- **`/cron run` tells the child which config to read** (`#442`). The composer passed `--profile` and
  never `--config`, so a session started with `eclipse --config somewhere.toml` fired its job against
  whatever the default path resolved to — the job was found and listed from this process's root and
  run against another. Both flags are global, and both now go before the subcommand.
- **`session_search`'s truncation notice counts what is left** (`#421`). It printed the size of the
  whole window, so a reader shown four of six messages was told six were left, and a model decides
  whether to read further from exactly that number.
- **`config set` refuses a route name that does not exist** (`#385`). `set_in_text` proves an edit
  with `parse_text`, which does not run the route checks `load` runs, so `config set vision.route
  <typo>` was written happily and the *next* load failed. The keys that name a route are validated
  by the command that writes them; other keys are not held hostage by a file that was already broken
  elsewhere.
- **`gateway.*` says "restart", not "next run"** (`#403`). `gateway.check_interval_hours` and
  `gateway.api_session_ttl_hours` are captured when `eclipse-gateway` starts, and both were
  classified as taking effect on the next run — so `config set` printed no note and the settings
  page promised something that does not happen.
- **A restart that cannot run is a warning, not a failed upgrade** (`#404`). `after_the_binaries`
  was `?`'d, so a gateway unit whose `systemctl` failed reported failure for an upgrade whose
  binaries were already in place — and skipped the config migration and the cleanup behind it,
  leaving the file a shape behind while the next run said "up to date".
- **A fetch pins the host name reqwest will actually look up** (`#422`). `check_url_host` trims a
  trailing dot, so `example.com.` was vetted under one name and pinned under another, leaving the
  rebinding window the pin exists to close. Both spellings are pinned, and a vetted fetch does not
  go through `HTTP_PROXY`.
- **A release answer over the cap says so** (`#426`). The body was cut mid-JSON and parsed, so a
  larger answer read as a serde error; and an upgrade's tarball is unpacked with
  `--no-same-owner --no-same-permissions`, with its single directory chosen through
  `symlink_metadata` rather than a `is_dir()` that follows a link. `install.sh --upgrade
  --with-timer` installs the timer now instead of returning before the flag is read.
- **`bridge_available` is gone** (`#423`). Nothing called it, so the sentence it was written to
  guarantee — "the tool and the docs cannot disagree about when a script gets a bridge" — guaranteed
  nothing.

## [0.12.4] — 2026-12-02

### Fixed

- **Wide characters no longer misplace the cursor or overflow the pane** (`#409`). `view.rs` counted
  `char`s where the terminal counts cells, and a CJK character or an emoji is one `char` and two
  cells. Two visible consequences: the hardware cursor sat left of the real insertion point once a
  line held any wide character, and `truncate`/`wrap` produced lines twice as wide as the pane,
  which were then clipped at the right edge — the end of every wide paragraph was lost. The cursor
  offset, the tail-window of the input line, `truncate` and the wrapper now measure with
  `unicode-width` (already in the tree through `ratatui`). The wrapper also stops instead of
  looping when a single character is wider than the whole line, which a 1-cell pane can produce.
- **The interface gives the terminal back when it is killed** (`#410`). Raw mode and bracketed paste
  are turned on by `ratatui::init_with_options` and turned off by `Drop`, and a `kill` or a
  `systemctl stop` never runs destructors: the reader was left with echo off and `?2004h` set, in a
  shell that looked broken until they ran `reset`. `SIGTERM`, `SIGHUP` and `SIGINT` are now caught
  and recorded in an atomic — all a handler may touch — and the loop leaves the way `q` does, so the
  guard restores the terminal and one line says what happened. Ctrl-C is unaffected: raw mode turns
  `ISIG` off, so the keyboard's Ctrl-C arrives as a key event, not a signal; `SIGINT` is caught only
  for `kill -INT`. Verified in a real pty: with the handler, paste is disabled and the process exits
  0; without it, `?2004h` stays set and the process dies of signal 15.
- **The interface cannot outlive its input** (`#413`). `spawn_input` stopped on a crossterm error
  without telling anyone, and the loop only exits on `Disconnected` — which never arrives, because
  `run` holds a sender clone for its whole body. The result was an interface redrawing a prompt that
  could not hear anything, with no way out. The reader sends a `Quit` before it goes.
- **A settings file is no longer truncated on the way to being replaced** (`#408`). Every writer
  opened the target with `truncate(true)`, which is two operations on disk: the size goes to zero,
  then the bytes arrive. Everything in between is a file a reader can open, so a crash, a full disk
  or a `kill -9` in the gap left a zero-length `config.toml` — and an empty config *loads as
  defaults*, so every `provider.*` value silently vanished with no message. The same shape sat in
  the three `jobs.toml` writers, `state.json` and `config migrate`. One helper now writes a sibling
  and renames over the target, with `0600` set on the temporary file (no window where the secrets
  are readable) and a `sync_all` before the rename (so the promise survives a power cut, not just
  a killed process). The scratch name carries the pid **and** an in-process counter — a fixed
  `<path>.tmp` gives two writers one scratch file to interleave inside.
- **One bad block in `jobs.toml` no longer stops every job** (`#405`). The file is meant to be
  edited by hand, and a single unparseable schedule, empty prompt or duplicate name was an `Err`
  for the whole file — so a typo in a job nobody was looking at silently stopped all the others,
  with a failed systemd unit as the only trace. A bad block is skipped and named on stderr (the
  journal for a tick, the terminal for `cron list`), and the schedule error carries the job's own
  name, because `unrecognised schedule "evry 5m"` in a file of twelve blocks is a hunt.
- **An interval too large to count is refused instead of wrapping** (`#406`). `every <N>d`
  multiplied in unchecked `u64` and a release build has no overflow checks, so
  `every 144115188075855873d` wrapped to exactly 86 400 seconds — a schedule somebody wrote as
  "never" ran daily. A debug build panicked instead; both are the same bug. Checked now, with a
  ceiling that `next_due` can represent, and the arithmetic saturates rather than wrapping.
- **A long tick is not taken for a dead one, and a tick that lost the lock does not delete it**
  (`#407`). Staleness was judged from the lock file's mtime, which was written once: a tick that
  legitimately ran past thirty minutes was "stale", the next minute's tick started with its own
  list and ran the jobs the first had not reached yet — in both — and when the first finished its
  `Drop` removed the file that now belonged to the second. The tick now says it is alive between
  jobs, stops if the lock was taken over, and only removes a lock it still holds.
- **An upgrade now sees a run held by any profile** (`#376`). The guard that stops the binary being
  replaced under a live turn built its list as `<state>/profiles/<name>/sessions`, a layout that
  stopped existing when a profile became `<root>/profiles/<name>` with its own `state/` inside. It
  saw only the profile the upgrade itself was run from and silently did nothing for every other one
  — the documented safety property, not held, failing quietly. The test made the old shape by hand,
  which is why it passed. It scans from the root now, and the test asserts the real layout *and*
  that the old one is not a place it looks.
- **A tarball missing one binary names the one it is missing** (`#412`). The check requires three
  and the refusal named two, so a download missing only `eclipse-gateway` was described as though
  the other two were wrong — at the one moment when nothing has been replaced and the message is all
  the reader has.
- **The docs describe the layout the binary actually uses** (`#377`). `USER.md`, `TECHNICAL.md` and
  `--config`'s help text all still described the pre-0.9 XDG layout — `$XDG_CONFIG_HOME/eclipse` for
  the config, `$XDG_STATE_HOME/eclipse` for state — which nothing has read since the move to one
  root. Following the manual meant setting a variable that does nothing and editing a file the
  binary never opens, with no message either way.
- **The Rust floor is documented as the 1.95 it is** (`#378`). `README.md`, `USER.md` and
  `TECHNICAL.md` each called it 1.75 and said CI did not check it, in documents whose own other
  halves said 1.95 and named the `msrv` job. Someone on a 1.75–1.94 toolchain followed the install
  line and the build died inside `rustyline`, pointing at the dependency rather than the doc.
- **`README.md` states the current figures, once each** (`#402`): four crates rather than three, the
  version and tag from the release rather than from 0.9.0, the real test count, one MSRV, and the
  duplicated M23/M26 rows gone.
- **Four flags that existed are documented** (`#411`): `cron add --skill`, `cron logs --limit`,
  `config docs --out` and `--open`.

## [0.12.3] — 2026-12-02

### Fixed

- **A malformed `memory` patch no longer deletes the entry** (`#420`). `patch` takes an optional
  `text`, and omitting it is the documented way to delete — but `args["text"].as_str().unwrap_or("")`
  made a `text` that is *not a string* take the same path, so `{"action": "patch", "old": "x",
  "text": 5}` deleted an entry silently, under an `allow` policy with no prompt and no undo. Absent
  (or null) still deletes; anything else is refused with a message saying so.
- **An MCP server can no longer exhaust memory one line at a time, and dies as a group** (`#418`).
  `BufReader::lines()` grew a `Vec` to whatever the server sent, so one that never wrote a newline
  could take the machine's memory before any cap existed; `read_line_capped` keeps at most 8 MiB of
  a line and reports the drop. The reader-to-request channel is bounded, so a chatty server blocks
  on its next write instead of queueing. And `Drop for Conn` killed only the direct child: a server
  started through `npx` or `sh -c` is a grandchild that inherits the stdout pipe, so it outlived the
  connection and held a reader thread blocked for the life of the process. Servers now run in their
  own process group and the drop takes the tree.
- **A plugin that is not enabled cannot expose its skills** (`#419`). A manifest that declares
  nothing but provider profiles is loaded while *not* enabled — its wire settings are needed before
  anyone opts in — and it was pushed into the same list as enabled plugins, which
  `skills::roots_for` walked to add `<plugin>/skills` for every entry. A user-installed plugin with
  a `skills/` directory on disk therefore had its skills visible without being turned on. `Plugin`
  now carries `enabled`, set false on the profile-only path, and only an enabled plugin's skills are
  roots.
- **`read_file` refuses a FIFO instead of hanging the turn** (`#416`). The "not a regular file" check
  ran *after* `open(2)`, and opening a FIFO with no writer blocks until somebody writes — so the check
  was never reached, the tool call and the turn hung, and a blocking-pool thread went with them.
  `/dev/stdin` is confined, but a FIFO inside the workspace is not, so this was reachable. The stat
  now comes first and anything that is not a regular file is refused before it is opened. The same
  tool answered a *binary* file with lossy garbage when it was over `max_output_bytes` and with an
  error when it was under — one file, two answers depending on size, and the model reasoned about the
  garbage. Not-UTF-8 is an error at any size now; the only exception is the character the cap cut in
  half, whose prefix is kept.
- **A remote MCP tool name can no longer break every request** (`#373`). A server names its own
  tools, and those names were registered as published — straight into the `tools` array of every
  chat request. An OpenAI-compatible endpoint rejects the *whole request* with a 400 on the first
  name outside `[A-Za-z0-9_-]` or past 64 characters, so one third-party server advertising
  `a.b` or `get repo` made the agent unusable for the session, with an error that named the model
  rather than the server. Names are sanitised the way plugin command tools already were, with a
  `problems` entry naming the server and the name actually used; the wire keeps the published name.
  A description is capped at 2000 characters and an input schema over 16 KiB becomes a plain
  object, marked in the description — a tool costs its prompt on every request.
- **A patch keeps the file's mode, and edits through a symlink instead of replacing it** (`#374`).
  `patch` and `skill_manage` write beside the target and rename over it, and the rename brought the
  temp file's default mode with it: an executable script came back `0644`, so `./run.sh` — and
  anything on the scripts `PATH` — stopped working while the edit reported success. A symlinked path
  was replaced by a regular file, leaving the real file untouched, which is the opposite of what
  "edit this path" means. Both keep the mode and resolve the link first, so the link stays a link
  and the file it points at is what changes.
- **A shell keyword, a quote or a backslash no longer hides the program** (`#372`). The classifier
  takes the first word of each segment, and a loop starts its segment with `do`: `for f in *.o; do
  rm "$f"; done` was read as `for`, `do`, `done`, so nothing was asked — and a loop over `rm` is
  ordinary model output under a policy whose default word is `Dangerous`. `then`, `else`, `elif`,
  `if`, `while`, `until`, `{`, `}`, `!` join the skip list; a leading `\` and shell quotes are
  stripped, so `\rm x` and `'rm' x` are `rm` as the shell runs them. `-delete`/`--delete` is a shape
  wherever it appears (`find . -delete`, `rsync -a --delete`), and `git push origin +main` — `-f`
  spelled another way — is caught like `--force`.
- **A replayed reply in a non-ASCII script no longer panics** (`#417`). The replay provider speaks a
  recorded answer in two chunks, split at `text.len() / 2` — bytes, not characters — so a reply like
  `日本語` (9 bytes) split at byte 4, inside `本`, and `--replay-cassette` died on a slice rather
  than replaying. The split moves to the nearest character boundary below.
- **A large payload no longer stops a plugin from starting** (`#371`). The whole call payload — and
  for `after` hooks the output — was copied into `ECLIPSE_ARGS`, and one environment string cannot
  exceed 131072 bytes: past it `spawn` failed with `E2BIG`, which every `before` hook reported as
  "could not run", i.e. deny, with a message that never mentioned size. Above 64 KiB the variable is
  not set and `ECLIPSE_ARGS_BYTES` carries the size instead; stdin was always the authoritative
  copy. The stdin write also moved inside the run's timeout, so a plugin that never reads its input
  and never exits can no longer hold the call on a full pipe.
- **A deferral inside `tool_call` pauses the turn instead of failing quietly** (`#369`). A
  `[tools] deferred` tool is reachable only through `tool_call`, and the nested call collapsed the
  gate's "not answered yet" into an ordinary failure: no row reached `eclipse approve`, the turn
  carried on, and the model was told something was waiting when nothing was. The deferral goes up
  as the same "waiting" outcome a top-level call produces, and the outer call's id travels with it,
  so the answer recorded against `tool_call` is the one a resumed run matches.
- **A background child cannot keep the call alive** (`#368`). The output readers end at pipe EOF,
  which is when the *last* holder of the write end closes it — and `sleep 1000 & echo started`
  leaves that holder behind. `wait` returned in a millisecond, the guard was disarmed, and the turn
  then sat in the drain for as long as the grandchild lived. The result of a finished child is
  complete the moment it is reaped, so a pipe still quiet after half a second is abandoned: the
  text read so far is returned with a sentence saying the call did not wait. `shell_isolate =
  "process"` usually ends the holder with the namespace, which is why this only bit where
  bubblewrap was missing.
- **`replace_all` no longer panics on a needle that matches inside itself** (`#367`). A needle of
  repeated lines (`x\nx\n` in a file of `x` lines) produced overlapping hits, and the walk that
  applied them sliced `before[8..4]` — a panic out of a tool call and into the turn. The scan is
  leftmost-first and non-overlapping, like `str::matches`, so a repeated pattern is one match at a
  time rather than two shared bytes.

## [0.12.2] — 2026-12-02

### Fixed

- **The dashboard can show the pictures it stores** (`#365`). The CSP was `img-src 'self'` from
  before pictures existed, and `ImagePart.url` is always a `data:` URL, so the browser refused every
  replayed screenshot: attach one, reload, and it is a broken-image box. `img-src 'self' data:` —
  a `data:` image cannot execute script and `script-src` is untouched, so nothing can phone home.
  The assertion in `responses_carry_hardening_headers` had been written to lock the wrong header in.
- **A tool result lands on the call it answers** (`#366`). The loop emits a turn's calls and then its
  results in call order, and the event carried the tool's `name` and no id, so the dashboard scanned
  backwards for the newest row with that name: two `read_file` calls in one turn swapped their
  output and their ✓/✗ mark, and replay — which pairs by `tool_call_id` — drew the transcript
  differently after a reload. `AgentEvent::ToolCall`/`ToolResult` now carry `call_id`, the page keys
  rows by it, and the TUI's `Block::Tool` does the same: its comment claimed "newest running call"
  while `position()` took the oldest, which was right only because results arrive in call order.
- **The bearer token is checked before the body is read** (`#393`). `chat_completions` took the
  request body as its last extractor, so axum parsed it before `bearer_ok` ran: an unauthenticated
  caller learned whether their JSON was well formed — 400, 415 or 422 with the parser's own
  sentence — instead of a flat 401. The handler takes the bytes, answers 401 first, and parses
  after; a body that is not JSON is a 400 in the OpenAI envelope, one of the wrong shape a 422, and
  no path to either reaches the model.
- **A failed run answers by its class, not by its error text** (`#394`). Every `run_with` failure
  was a 502 carrying `e.to_string()`: the provider's URL, whatever the model server had answered,
  a path on this machine. `failure()` classifies instead — a provider failure is 502, a vision
  refusal 400 with the sentence it wrote, a run that hit its iteration budget 502 naming the
  number, anything of this process's own 500 — and the whole error goes to stderr, where the
  operator can read it and the caller cannot.
- **A call that cannot tag its session is refused before it runs** (`#395`). `begin_api` marks the
  conversation `api` so the TTL sweep collects it; its failure was printed and the run went ahead,
  leaving a conversation nothing would ever prune. The refusal happens before the turn starts.
- **The hour counts saturate instead of wrapping** (`#396`). `api_session_ttl_hours` and
  `check_interval_hours` were multiplied into milliseconds as plain `u64` arithmetic, so in a
  release build `2^57` hours wrapped to exactly zero and the sweep pruned every session on the
  disk. `saturating_mul`: a value that large now means "keep forever" rather than "delete all".
- **A run-now click is waited on** (`#397`). `run_cron_now` spawned `eclipse cron run` and dropped
  the `Child`, which is one zombie per click. The wait happens on the blocking pool, so the
  request still answers 202 at once.
- **The tick inherits the dashboard's profile and config** (`#398`). The child was given neither
  `--profile` nor `--config`, and a dashboard started with either as a *flag* has neither in its
  environment: the job was found in one root and run against another — 202, a pid, and a run the
  page polls for that never comes.
- **One writer at a time to the config file** (`#399`). A setting is a read-edit-write over the
  whole file, so two overlapping writes — two tabs, or `/set` beside the settings window — both
  read the text they found and the later one silently dropped the earlier one's key, while both
  answered "here is what the file says". `AppState::config_writes` makes it one transaction.
- **A cancelled turn leaves the session queue** (`#400`). `run_checked` awaited the per-session
  lock and read the cancel token only after it had it, so a turn queued behind another kept Stop,
  a closed tab and a SIGINT unread until the turn ahead of it finished — while holding one of the
  dashboard's four chat slots. The wait is raced against cancellation; queuing itself is unchanged.
- **The effort label is read from the page, not written into it** (`#401`). `{{EFFORT}}` was
  HTML-escaped on the way out and then used inside a JavaScript string literal: a backend whose
  sentence contains an apostrophe showed `&#39;` in the fallback tooltip, and one ending in a
  backslash left the string unterminated and the whole inline script dead. The span carries
  `data-label` and the script reads it — no placeholder is interpolated into JavaScript now.
- **A turn that never started gives the composer back** (`#389`). The composer was emptied before
  the POST and a refusal only added an error row, so a 413, a refused attachment, a 429 ("too many
  chats") or a 503 cost the words *and* the chips, and the file had to be picked again. The words,
  the pastes and the attachments go back, and the bubble the press drew is taken away.
- **A command that never landed is not echoed above the next answer** (`#390`). `deferredLine` was
  cleared only by a `session`/`notice` event, so a failed POST left it set and the next successful
  turn printed the old `/command` in front of the new reply. It is spent in `finally`.
- **One bad event does not end the run in the page's head** (`#391`). A throw from `handle` jumped
  to the outer `catch`, which set `busy = false` and cleared `runId` while the reader stayed open
  and the server kept running the turn: no output, and no Stop because there was no id left. A
  malformed event is a row now, and the connection is closed on every exit — which is what tells
  the server to cancel a run the page can no longer show.
- **A refusal is the sentence the denial path writes, not the word** (`#392`). Replay decided
  "refused" with `contains("declined")`, so a call that succeeded and whose output happened to use
  the word — a `grep` over the module itself — replayed as ⊘. It is anchored to the opening the
  denial path emits. A *failure* with no exit code still replays as ✓: the stored result is the
  bare error and nothing records the flag, which needs the outcome persisted beside the message
  (`#447`).

## [0.12.1] — 2026-12-02

### Fixed

- **Sight: the first turn keeps its description, and a refusal keeps nothing** (`#359`, `#360`,
  `#361`, `#362`, `#363`). Five ways a picture crossed the seam into a session.
  `SessionStore::append` returns the sequence it assigned but the loop threw it away, so the turn's
  own message had no `seq` and `sight` could not write the description back — every fresh attach paid
  for two describe calls and could read two wordings (`#359`). The picture was stored *before* the
  vision plan was consulted, so a refused picture left a half-session that refused every later turn
  on it (`#360`). The capability came from the agent's default provider rather than from the route
  answering, so `/route` and a fallback chain planned a native request for a model that could not
  read it — and the refusal named a model that was not even running (`#361`). Only text-form readers
  saw a picture as `[name (mime)]` and none of them saw its description, so compaction, the
  transcript, `session_search` and the export forgot it (`#362`). The `auto` fallback matched a 400
  naming `image` on turns that carried no picture at all — a provider echoing "does this tool support
  image uploads?" was enough — and then re-sent the identical request, and the refusal was forgotten
  every turn, so a backend that lied about its manifest paid 2× on every picture forever (`#363`).
  Witnessed by tests that go through `Agent::from_config_with_env` and `run_with` with a real socket,
  which is the path the runtime takes; the 0.12.0 tests hand-built the struct and appended the
  message themselves, which is exactly how the first four shipped broken.
- **The gateway carries a picture instead of dropping it** (`#364`). `/v1/chat/completions`
  flattened every `messages` entry with `text_of`, which keeps text parts and discards the rest, so a
  client that sent `{type: image_url}` got a confident answer about a picture the model never saw —
  two of the four audit slices found this independently. The last message's `image_url` parts are now
  parsed, checked by the same rule the dashboard's composer uses (`ImagePart::from_data_url`, moved
  into core so both surfaces refuse in one sentence), and passed as `RunOptions.images`; a picture on
  an earlier message is named in the flattened text where it stood, and a part that is not a `data:`
  picture is a 400 naming the part.
- **A cassette records a picture's digest, not its bytes** (`#375`). A recorded request stored the
  full base64 payload, so a committed fixture grew by megabytes per picture and a person's screenshot
  sat in version control. Each picture is now stored as `stubbed:<mime>;len=<n>;sha256=<hex>`, and
  replay compares the same digest — which still catches a changed picture at the turn it diverged.
  Cassette format version 2; a version-1 file is refused with "re-record it" rather than silently
  compared against stubs.
- **A context file is read confined, and only so far** (`#358`). `AGENT.md` was selected with
  `is_file()` and read with `read_to_string()`, so a repository that shipped
  `AGENTS.md -> ~/.ssh/id_rsa` had that file's contents put in the system prompt at startup — no
  tool call, and therefore no approval, hook or `redact-secrets` rule, in the way. Project layers are
  now read only when the canonical target is a regular file **inside the tree the walk covered** —
  the rule `read_file`'s `confine` already enforced — every layer must be a regular file (a FIFO no
  longer blocks startup), and the read is capped at 1 MB before anything is allocated. The
  operator's own `AGENT.md`, `USER.md` and `MEMORY.md` may still be symlinks. A refused layer says
  why in `Context::notes`.
- **Sight: the privacy gate now actually fires** (`#356`). `[vision] allow_cloud = false` was never
  consulted, because the describe route reached the planner with `local: true` hard-coded — a
  `text` or `auto` route pointing at somebody's API was handed the screenshot. Locality is now read
  from the route's own `base_url` by `vision::Describe::of`, the one constructor the runtime builds
  it with, and `auto`'s retry after a backend refuses the image part plans again instead of
  substituting a description plan by hand, which skipped both the locality check and the manifest's
  `vision = true` claim. The promise in `docs/USER.md` was already the right one; it now has tests
  behind it that go through `Agent::from_config_with_env` with a route off this machine.
- **`--purge` refuses a directory that is not an Eclipse install** (`#357`). The prefix is the whole
  install root — config, `.env`, memory, skills, sessions, workspace — and not a bin directory, so
  the manual's old `--prefix /usr/local` followed by its documented removal ended in
  `rm -rf /usr/local`. A purge now refuses a system directory (`/usr`, `/usr/local`, `/opt`, `/etc`,
  `/var`), a directory that contains `$HOME`, or one with no `state/install.json` and no
  `config.toml` — before it removes a single binary. The install section of `docs/USER.md` says what
  the prefix is, that a purge deletes all of it, and where the config and install marker live.

## [0.12.0] — 2026-12-02

### Added

- **Sight: a picture on a turn, and three honest ways to send it** (`#346`). `[vision] mode` decides
  who sees the bytes — `native` sends them to the turn's own model, `text` has `[vision] route`
  describe them and gives the turn the description, `auto` picks by whether the manifest declares
  `vision = true`. A picture is a content part on the wire (`image_url`), a `data:` URL in the store,
  and the description is written beside it, so a session reopened later shows what was sent and does
  not pay to describe it twice. `native` with a model that cannot see refuses the attach before the
  turn, naming the model; a backend that declares vision and then refuses the part gets one
  described retry. A describe route that is not on this machine needs `[vision] allow_cloud = true`.
  The dashboard's `+` menu attaches a picture, and the transcript shows it with the turn that
  carried it.

## [0.11.3] — 2026-12-01

### Fixed

- **The stats row survives a session change, and stops inventing a context window** (#344). The row
  was painted only by a live run, so opening another session blanked it to a window frozen into the
  HTML when the page was served — a fact about the model *at serve time*, which is how one session
  could show `262K` while it ran and `328K` the moment you navigated. A turn's numbers are now
  written beside the session when it ends (`sessions.last_cost`) and read back with the list, so
  opening a session paints its last turn, labelled `· 4m ago` because a denominator belongs to a
  model and an unlabelled stale one reads as the current one. `ctx --` before the first turn is now
  the whole truth rather than a placeholder over a guess.

## [0.11.2] — 2026-12-01

### Fixed

- **The transcript stops dragging you back** (#339). Every streamed token scrolled the pane to the
  bottom, so reading anything older than the newest word was impossible — nine call sites each ended
  in `log.scrollTop = log.scrollHeight` and none of them asked where the reader was. The pane now
  follows a run only while you are at the bottom of it; scroll away and it stays put for a token, a
  tool result and an approval card alike, with a `↓ n newer` button over the corner to come back. The
  rule lives in one function (`pin`), read from the pane's own scroll event, and
  `only_the_pane_decides_where_the_pane_is` fails if a tenth call site appears.

## [0.11.1] — 2026-12-01

### Added

- **`/yolo` works in the dashboard** (#285), and only because the dashboard can now show it: a `yolo`
  chip on the stats row, in the alert colour, on screen before the first approval card it does not
  show. The switch belongs to the server — one `eclipse-web` process serves every tab, so it is read
  per call by `WebApprover` and a reload shows what is really in force rather than forgetting a mode
  that is still on — and the answer reports how many calls have run without a card. `eclipse_core`'s
  `yolo` module is shared by all three fronts now, so the terminal and the browser cannot word one
  mode two ways.

### Fixed

- **The manual now reaches an install that predates it.** `config init` wrote
  `~/.eclipse/docs/configuration.html` on a fresh install, but `upgrade` deliberately skipped
  writing it where no page existed — so every install made before 0.10 had no manual, and those are
  precisely the installs whose model has to answer "what does this key accept" without one. The
  upgrade now writes it either way, `install.sh` writes it when a config already existed, and
  `write_page` writes a `configuration.txt` twin beside the HTML: two readers, two files, and the
  agent gets one without tags in it. `eclipse-orientation` now names both, plus the `config docs
  --format text|json` forms, so a model reads the manual instead of guessing at a key.

## [0.11.0] — 2026-12-01

### Added

- **Two skills, shipped.** Eclipse had the whole skills machinery — `skill_view`, `skill_manage`,
  four discovery roots, an index in the system prompt with its own budget — and shipped none, so
  `doctor` said `ok skills 0 load(s)` on every install ever made. `eclipse-orientation` is the map
  (prefix layout, which tool for which job and its policy, what the sandbox hides, the config verbs,
  and the facts that are expensive to re-derive); `prove-it` is the discipline a weak model lacks
  (prove a change with the tool the rule applies to, sanity-check a negative observation, keep "I ran
  it" / "it returned 0" / "it is correct" apart, never write "this tool is a false positive" into
  memory). `install.sh` copies each one **only where nothing is there**, so an edited skill is
  theirs, and `release.yml` puts `skills/` in the tarball beside `plugins/`.

### Fixed

- **`doctor`'s stale-lock line named a check it never made.** "is held by pid X, which is not
  running" read as a liveness test; the decision is actually `flock`, which the kernel answers for
  the whole machine — so the finding is right even inside the `shell` sandbox, whose PID namespace
  hides every host process. A model read the old sentence the other way, concluded the warnings were
  false positives, and wrote that into `MEMORY.md`. The sentence now says
  `has no holder (checked with flock), left behind by X` (#327).
- **The seeded `AGENT.md` never said where a procedure belongs.** `MEMORY.md` is for facts; a
  procedure goes in a skill. It now says so — a 3000-char budget injected into every turn is the
  wrong home for steps, commands and pitfalls (#328).
- **`routes.rs`'s `dead()` handed its port to a parallel test.** It bound `127.0.0.1:0`, read the
  port and dropped the listener, leaving the port free for a neighbouring test's server — which made
  a "dead" route answer and failed `a_pinned_route_fails_instead_of_falling_back` intermittently. It
  is port 1 now, with a `connect_timeout` assertion that names the assumption (#329).
- **The test suite no longer leaves ~100 directories in `$TMPDIR` per run.** Three helpers built a
  temp directory by hand and never removed it; the two `OnceLock<PathBuf>` ones could not, because a
  static never drops. `Scratch<T>` keeps the `TempDir` beside the value and derefs to it, so not one
  call site changed (#325).

## [0.10.2] — 2026-12-01

### Fixed

- **The release channel migrates the config too.** #318 wired the migration into the path that
  installs a binary on the *source* channel; `release::run` has its own "already up to date" return
  and its own install path, and neither called it — so a tarball install upgraded to a new version
  and left its file a shape behind. Both channels now call the same `upgrade::migrate_config`,
  through the binary just installed: after the swap, and on the already-current branch (`--check`
  still writes nothing). The release fixture's tarball binary now records how it is called, which is
  the observable the missing test needed.

## [0.10.1] — 2026-12-01

### Fixed

- **An upgrade with nothing to install now migrates the config too.** `config migrate` ran only on
  the path that installs a binary, which left the case it exists for: a machine with the new build
  and an old file (an `install.sh --upgrade`, or an install that took a build from before the
  command existed). There `eclipse upgrade` answered "already up to date" and the file stayed a shape
  behind, with `doctor`'s warning as the only pointer. `--check` still writes nothing.

## [0.10.0] — 2026-12-01

### Added

- **`eclipse config migrate` — a config file comes forward without its values being touched.** The
  file now carries `config_version = 1`, which is its *shape*, not the release, and a file without
  the line is version 0 — every config written before this key existed. Migration is a three-way
  merge against the template the file was generated from (kept at `state/config.baseline.toml`): a
  key the file lacks is **added** at the shipped value; a key whose only off state is absence is
  added **as a comment**, so the file is complete without a setting being turned on; a default that
  moved takes effect **only where the file still held the old one**; a value you chose **stays**,
  whatever the new build prefers; a renamed key carries its value and leaves its old line commented;
  and nothing is ever deleted — a key this build does not know is left alone for `config check` to
  name. `--dry-run` prints the same list and writes nothing, `--json` gives a script one object per
  change, the file is copied to `config.toml.bak` before the first edit, and the result is read back
  through the loader before it is written, so a migration cannot produce a file the build refuses.
  `eclipse upgrade` runs it through the binary it just installed; `eclipse doctor` warns when a file
  is a shape behind and names the command, which is the path `install.sh --upgrade` takes.

### Changed

- **`config.toml` is settings only, and the manual is generated (`eclipse config docs`).** The
  shipped file used to be a 267-line document — 215 lines of commentary around 26 live keys — so
  finding a setting meant reading prose, and the two had already drifted apart. It is now every
  setting this build reads, one key per line, in the section named after the thing it configures,
  with a three-line header and nothing else. The explanations did not disappear: they moved into
  a manual rendered from the same table `config keys`, the settings window and the dashboard
  already read, so a key cannot be described one way in a document and another way in the program.
  `eclipse config docs` writes `~/.eclipse/docs/configuration.html` (self-contained: no fonts, no
  scripts, no requests), `--format text` prints it, `--format json` prints the same rows for a
  model to read, and `eclipse config explain <key>` answers for one key. `config init` writes the
  page, and `eclipse upgrade` rewrites it, so the manual always describes the binary you have.
- **An empty value means "not in use", everywhere.** `provider.api_key = "${OPENAI_API_KEY:-}"`
  with no variable now loads as *no key* rather than an empty one, `base_url = ""` is no base URL,
  and in `.env` a `NAME=` line is a variable that is not set — a later empty line unsets an
  earlier value, so a profile can empty what the shared file set. This is what makes a complete
  file safe to ship: a key whose off state is empty can be present without imposing anything.
  Related: `aux = ""` and `delegate = ""` used to be refused as empty route names; they are now
  "no route", which is what the shipped file says.
- **`.env` ships as the full list.** `config init` writes every variable this build reads, all
  empty except the dashboard token it generates — including `ECLIPSE_WEB_USER` and
  `ECLIPSE_WEB_PASSWORD_HASH`, which an install made before the sign-in existed does not have.
  The manual marks each one with where it belongs: `.env`, the shell only (`ECLIPSE_HOME`,
  `ECLIPSE_CONFIG`, `ECLIPSE_PROFILE` are read before `.env` is opened), or set by the tool itself.
- **The file says which version wrote it.** `config_version = 1` is the first line after the
  header: the shape of the file, not the release. It is metadata, not a setting — `config set`
  refuses it — and it is what a later release needs in order to add a key without touching a value
  you chose.

### Added

- **An update track: `[update] track = "release"` | `"develop"` (#305).** `release` keeps what
  every install did before the key existed — a release install asks `releases/latest`, a source
  install follows `main` and asks `commits/main`. `develop` makes a source install follow
  `origin/develop` and ask `commits/develop`, so a lab checkout on the branch work lands on is
  reported against what is coming instead of what was released. The ref comes from the setting and
  not from `@{u}`: `eclipse upgrade` now refuses a checkout that is on any branch other than the
  one its track names, naming both, instead of pulling whatever branch it is sitting on. A release
  install asked for `develop` refuses with the reason — the release workflow builds tags only, so
  there is no develop build to download. `[update] remote`, where it is set, still wins over
  either track. `install.sh --track develop` records the setting for an install that does not
  exist yet, checking the checkout out onto `develop` first when the tree is clean (never over
  edits), and `eclipse config set update.track develop` is the same change on an existing one.

## [0.9.0] — 2026-12-01

The release where the dashboard stopped being a viewer. Twenty-one commits closed seventeen
issues, and most of them are about the composer: two menus over it, its slash commands parsed and
run on the server against the terminal's own command table, the reasoning dial it had been
promising and refusing, and a sign-in that is a person and a password rather than a 64-character
token. Sessions learned to be filed away instead of deleted, and the terminal and the page stopped
disagreeing about what three numbers mean.

### Added

- **Sessions can be filed away without being deleted.** `eclipse sessions archive <id>` sets one
  column: the row leaves `sessions list`, the `/resume` picker, `-c` and the dashboard, and a
  retention policy leaves it alone — while every message stays, `sessions show` still prints them,
  and `sessions search` (and the agent's own `session_search`) still find it. That is the whole of
  the difference from `delete`, and it is why the flag exists here after `docs/TODO.md` argued
  against one: a soft delete would have made every later reader remember to exclude it, and the
  only reader that has to know is the list. `sessions list --archived` is the same listing with
  those rows back in it, marked `archived` in the row rather than with a glyph — `⊘` already means
  "someone declined this tool call" in a transcript. `sessions prune` keeps an archived session
  unless it is given `--archived`, and says so (`N archived session(s) were left alone`); the
  unattended `auto_prune` can never take one. In the dashboard the row menu gains
  `archive`/`unarchive` and the sidebar gains a `show archived` filter that re-asks the server
  (`GET /api/sessions?archived=1`) for the same list plus those rows, under an `Archived` heading
  at the bottom — the page filters nothing itself, so the order stays the store's. In the composer,
  `/archive` files the open session away, `/archive list` shows what is filed away and
  `/archive off` puts the open one back, in a terminal or a browser. The column arrives with the
  usual guarded `ALTER TABLE` and a `DEFAULT 0`, so every existing session stays in the list.
  (#240)

- **A username and a password can sign in to the dashboard.** The only human credential was a
  64-character token pasted into a box labelled "Token", which is a machine's door. `ECLIPSE_WEB_USER`
  and `ECLIPSE_WEB_PASSWORD_HASH` in `.env` are the human one, and `web.auth_token` stays for `/v1`.
  The hash carries its own parameters — `pbkdf2-sha256$<iterations>$<salt>$<digest>`, 600,000 rounds,
  a fresh 16-byte salt — so raising the count later is a re-run of the verb for new hashes, not a
  migration. Parsing is strict and named: a wrong field count, an unknown scheme, an absurd
  iteration count, an empty salt and a non-32-byte digest are each their own error, because a
  lenient parser turns a `.env` typo into "wrong password" forever. An unknown user costs what a
  wrong password costs and both get one sentence; the throttle still runs first. No hash at all is
  the migration case and the token still signs in; a hash that does not parse fails startup with
  the parser's reason rather than silently downgrading to the token, because a dashboard that
  downgrades itself over a typo is a security decision taken by accident. `eclipse web passwd
  [<user>] [--stdin]` writes it — echo off, `0600`, other keys and comments untouched, refusing a
  password under 8 characters — and prints the path and the variable names, never the hash.
  `doctor` warns while the token is still the only door and names the user once a password is set.
  (#266)

- **The dashboard reasons, too.** The model picker's `Reasoning ›` submenu used to list six levels
  and disable every one of them: the effort is a property of the agent `eclipse-web` builds at
  startup, so a click could only have changed the next process. `GET`/`POST /api/reasoning` give the
  page the dial the terminal already had — a pick is the **next turn's** level, `default` goes back
  to the file, a reload keeps it because the server owns it, and `config.toml` is never written (the
  settings page is the durable path). The rows are no longer a union of every level this build knows:
  they are `Policy::vocabulary()` for the route in force, so `openai` offers its four rungs and no
  `none` — which is a 400 there — and llama.cpp offers three plus `none`, its off switch. Each row
  says what its click would send (`xhigh → sends high`), and a level the route cannot take is refused
  with that same sentence instead of being accepted and quietly clamped. A route with no dial shows
  the reason where the rows would be. (#275)

- **The composer's `/` menu.** `GET /api/commands` serves the command table filtered to the
  dashboard, and the menu is a render of it: type `/`, narrow with `/re`, walk with `↑`/`↓`,
  complete with `Tab` or `Enter`, close with `Escape` without losing the line. The page names no
  command of its own, so the menu cannot offer a row the server would refuse, and it is fetched once
  and failing silently — the parse is the server's, the menu is a convenience. (#282)
- **A command answers without a model configured.** The parse now runs before the agent is looked
  for, so `/help`, `/settings` and `/set` work in a dashboard started with no `provider.base_url`,
  and the verbs that need one refuse with the reason instead of the request being refused whole.
- **The dashboard's composer speaks the terminal's commands.** A line the command table serves for
  the web is parsed on the server and executed there — `/help`, `/model`, `/reasoning`, `/settings`,
  `/set`, `/status`, `/cron`, `/compress`, `/id`, `/new` — and its result is one row in the
  transcript, not a turn: no request, no tokens, no session. A verb the terminal has and the page
  does not (`/resume`, `/bg`, `/yolo`) says where it lives in the table's own words, and a `/` word
  the table does not know is refused the way the REPL refuses it instead of being sent to the model.
  `POST /api/model`, `/api/reasoning` and `/api/settings` became `apply_model` / `apply_reasoning` /
  `apply_setting` so the verb and the route are one function. (#281)

- **A `+` menu on the composer: a file, a path or a link can ride with the turn.** `file…` reads the
  file in the page and sends its text (a browser gets bytes, never a path); `path…` and `link…`
  spell a reference into the message and leave the reading to `read_file` and `fetch`, which already
  own those rules. Each is a removable chip above the box, a turn may be the attachment alone, and
  the caps are 64 KiB per item and 192 KiB per turn — refused in words, not truncated. The model
  gets one block per item between `--- attached file: name (n chars) ---` and `--- end of name ---`,
  so a file is never mistaken for the sentence. `image` and `audio` are rows that exist and are
  disabled, each saying what has to land first: the request has no part for either yet, so a picture
  would arrive as a filename. A command line carrying an attachment is refused rather than run with
  the chip dropped. (#239)

### Changed

- **The crates are packaging-honest now (#241).** `LICENSE` is in every tarball (one text at the
  root, a symlink in each crate, verified byte-identical inside the packed `.crate`), each crate has
  its own `README.md` and a manifest that points at it, and `rust-version` says **1.95** — the floor
  a new `msrv` job in `ci.yml` builds and tests on, and a number that job found rather than assumed
  (the dependencies declare 1.89, but `rustyline` 19 needs `cfg_select!`, stable in 1.95, which the
  job's first run proved). The old `1.75` was a claim nothing checked and nothing could have built
  with. The manifests
  also carry `repository` now, which silences cargo's missing-metadata warning honestly rather than
  with an invented URL. Raising the number surfaced four lints clippy had been suppressing as
  "newer than the MSRV" (`is_none_or` in `config/check.rs` and `doctor.rs`, `is_multiple_of` in
  `auth.rs` and the TUI's tick counter) — the first thing the honest floor bought. `cargo publish`
  is still unrun: it needs a credential and a clean tree on the release tag.

- **The context bar ends at the model's window, on both surfaces.** The dashboard divided it by the
  compaction rail, because that was the only number its `stats` event carried: `ctx 12.3K/279K`, a
  percentage of something the model had never been told, with the rail's own share of the window
  drawn nowhere. The terminal had it right and the two arithmetics disagreed in public. `eclipse_core::contextbar`
  now owns `short_tokens`, `bar`, `bar_marked` and a `Reading { used, denominator, marker }`, and
  `Agent::context_reading()` is the only place that decides the denominator — the window, with the
  rail as a marker inside it — so no surface computes a percentage of its own. A run with no window
  stated says so (`ctx 30.0K tokens · no budget`) instead of dividing by a guess. The same report
  carries the effort in force: `Dial::in_force_report()` and `Agent::reasoning_report()` fill one
  `InForce` that `/status`, the page's title and the TUI all format through, amber only while the
  level came from this session rather than the file. (#264)
- **One palette, and a test that closes the class.** `--faint` was asked for four times in the
  dashboard and emitted zero times; a missing custom property is not an error, so `color` inherited
  and a disabled row looked enabled. `login.html` was the same bug from the other side — its own
  hand-copied `:root`, still carrying the old blue accent — so the one page a person sees before
  trusting the dashboard was a different brand. `palette_css()` emits `--faint` from
  `palette::FAINT`, the sign-in page takes the same palette block, mark, wordmark and version as the
  dashboard, and a test reads the declarations back out and requires every `var(--x)` in either page
  to be one of them. (#269, #265)
- **The reasoning submenu opens with a switch, not a verb.** The first row used to be
  `show reasoning` / `hide reasoning` — a fold control borrowed from the transcript, wearing a
  label that renamed itself every render, in a menu of settings twelve pixels away from the real
  one. It is now one row labelled `Reasoning` with a track and a knob: on asks for the level in
  force, off asks this route for its own off (`GET /api/reasoning` gained `off_word` and `off_why`,
  and the word is always `none` — what goes on the wire is `Policy`'s business, so llama.cpp sends
  `reasoning_effort: "none"` and a route with no off draws the switch disabled with the reason in
  its title). Off is session-only like the rest of the dial, the level rows stay visible and dimmed
  while it is off (picking one turns thinking on at that level), and the off word is no longer also
  a row of its own — one dial, one control. `#thinkall` is untouched: the switch folds nothing.
  (#293)
- **The settings window has a frame, and it keeps it.** It was `width:min(880px, 92vw)` with only a
  `max-height`, so the dialog was as tall as its rows: `all` filled the cap and a six-row section
  collapsed it, and the whole window jumped every time a section was picked. It is now
  `min(1040px, 94vw)` by `min(760px, 84vh)`, the body is a column that fills it, and only the rows
  pane scrolls, with `scrollbar-gutter:stable` so a long section does not shove the text sideways.
  Rows are further apart (15/17px rather than 8/9px), type is 13px rather than 12px, the `now: …`
  provenance rides the control's line instead of starting a fourth one, and each section heading
  carries one line saying what the section is for. A boolean is a switch with its state word beside
  it — the one control whose state is a position — instead of a button shaped like the `set` beside
  it, and a `restart the dashboard` note is a pill rather than a coloured word. (#297)
- **A `!` line in the dashboard's composer is refused, not forwarded.** There is no `!command` in the
  browser and there will not be one (`#283`): the dashboard is one shared token and one machine, and a
  bang promises somebody is typing *and watching*. Until now the line fell through to the model as
  prose, which quietly redefined the keystroke — `!ls` became a prompt the model could answer by
  calling `shell`, so the person approved a command they thought they had already typed. It now
  answers with one refusal row and runs nothing. The rule is the terminal's: a leading `!` after
  indentation, `!!x` included; `fix the bug!` is still prose. `bang::Surface` documents the missing
  variant and a launch-hint test pins the surfaces, so adding one is a decision somebody types. (#283)
- **`AGENT.md`, `USER.md` and `MEMORY.md` are editable from the dashboard.** The settings window's
  rail lists them beside the config sections; each opens as a textarea over the file as stored, with
  its resolved path, a meter against the budget it is judged by (`MEMORY.md` has its own), whether the
  prompt is clipping it right now, how many wider `AGENT.md` layers ride above it, and the total
  against the file budget. `GET /api/context` reports the three and `POST /api/context` writes one —
  by id, from a closed set, never by path. The prose files are written temp-then-rename at `0600`,
  created on first save; `MEMORY.md` goes through the `memory` tool's own type, so its lock and its
  budget apply, and a save past the budget is refused rather than clipped. A test proves the loop on
  the request body: save, then run, and the next system prompt carries the line. (#268)
- **The settings button opens a window.** A `<dialog>` over the page instead of a 40vh scroll box in
  the sidebar: sections down the left with a count each, one row per key on the right, and a filter
  that matches the key *and* its description. A row is drawn entirely from the catalogue — a boolean
  is a toggle, a number is a number field, a closed set is a select over `choices`, a list is one
  item per line, a secret is a write-only box that is never filled — with the current value, the
  default, whether it is already the default, and whether a change needs a dashboard restart. Writes
  go through `POST /api/settings` and the row is redrawn from the file's answer; a refusal appears
  next to the field. **reset** sends `{"value": null}` and puts the key back to its default. (#267)

- **The settings catalogue explains itself.** `config/settings.rs` carries `about` — one line per
  key, beside the row it describes — and `choices`, the values a closed set accepts (`cli.approval`:
  `ask`/`auto`; a tool's policy: `deny`/`ask`/`allow`). `GET /api/settings` now serves both with the
  row's `kind`, so a settings window can draw a toggle, a number field or a select from the catalogue
  instead of a second table. A test refuses a new key with no description. (#267)
- **`POST /api/settings` takes `{"value": null}`**, which comments the line out and puts the key back
  to its default — the browser's half of `config unset`. A body with no `value` at all is a 400, so a
  forgotten field cannot read as a reset. (#267)
- **The command table moved into `eclipse-core` and names its fronts as a list.** `commands.rs`
  was in the CLI crate, so the dashboard could not read it; with a third front end about to parse
  the same lines, the table is the wrong thing for a front end to own. `Front::Both` is gone in
  favour of `fronts: &[Front]` — with three fronts, "both" would have quietly meant "not the web".
  Behaviour is unchanged: the two terminal interfaces serve exactly what they served, `/help` and
  completion print the same lists, and `Front::Web` is marked only on the verbs the dashboard
  already has as panes (`/model`, `/settings`, `/set`, `/cron`, `/reasoning`, `/new`, …), with a
  test that the web set stays a strict subset of the terminal's. (#280)
- **`reasoning_effort` ships `medium`.** A fresh install reasons at `medium` instead of putting no
  level on the wire at all: both shipped provider profiles declare `default = "medium"`,
  `config init` writes the key on a live line, and the read-out says `medium` before the first turn.
  A backend that declares no reasoning control — and a model whose only switch is on/off — still
  sends no field, and its read-out now says `not sent` rather than `(unset)`, the label that used to
  mean both "nothing configured" and "nothing sent". (#276)

### Fixed

- **`config set agent.max_iterations 40` was refused.** The catalogue inferred a key's type from how
  its default prints, and this one prints `"unlimited"` — so the key was a string and a whole number
  was the wrong kind. It is an integer now, and both `40` and `unlimited` are accepted, which are the
  two things a person types for a turn budget. Found while building the settings window, which needs
  the kind to pick a control. (#267)
- **An agent handed a provider configuration now seeds its dial from it**, the way one loaded from
  the file does. `with_provider_config` stored the configuration but left the dial empty, so such an
  agent reported the route's default and sent it, whatever `reasoning_effort` the configuration
  said.

### Known gaps

- There is still no way to follow `develop` with `eclipse upgrade`: the check asks about `main` and
  the source channel pulls whatever the checkout's upstream is. A track setting is designed and
  filed as #305.

## [0.8.0] — 2026-12-01

The release where the two surfaces became one program. Twenty-six commits closed seventeen issues,
and most of them are about the same thing from different sides: the dashboard stops being a viewer
with a composer attached and starts carrying the same verbs, the same words and the same brand as
the terminal.

### Added

- **`/reasoning`** — the effort a model thinks at, per request, and the display of what it thought.
  `/reasoning high` sets the next turn, `/reasoning` shows what is in force and where it came from,
  `/reasoning off` switches thinking off where the wire has a switch for it. Graded levels are
  clamped *down*, never up, so asking for more never costs more than asking for less; `minimal` on
  a Qwen3 template measured as an off switch and is mapped up to `low` so "think a bit" cannot
  silently mean "do not think". `/reasoning` also governs how much of it is *drawn*
  (`show` · `hide` · `clamp <n>`), and reasoning is folded in the transcript — while it streams and
  when a session is replayed — with `^T` unfolding what is still on screen. (#227)
- **Provider profiles** — the wire a provider actually accepts, declared as data instead of
  hardcoded per endpoint: `tool_choice`, `stream_options`, the max-tokens field, a context-window
  field *and its name*, an output ceiling, a temperature mode, `response_format`s to refuse, an aux
  model, and the reasoning field with its levels and its off switch. Two ship — `llamacpp` and
  `ollama-cloud`, both with measured levels and the note saying what each model really does —
  and a manifest declaring only a profile loads without being enabled. `config check` and
  `tools schema` say which profile is in force and what it will send. (#245)
- **`/gateway` and `/platforms`** — what the long-lived process is doing: uptime, the port it serves
  and whether that port answers, the jobs scheduled, and which profile and config the *unit* was
  installed for. Read-only, and `/platforms` shows the columns messaging will have rather than
  pretending there are platforms. (#229)
- **`/yolo`** — approvals off for this session, visibly (`approvals: auto` in amber), never written
  to a file, applied per turn, inherited by a `/bg` task, refused by `cron add`. (#226)
- **`/profile`** — which profile, from which file, under which home, with sessions written where;
  `/profile <name>` is refused, because switching is a new home under one transcript. (#228)
- **`/bg` and `/tasks`** — work that outlives the prompt: a detached run with its own session, a
  registry under `<state>/tasks/`, state read **through the pid** so a dead entry reads `died`
  instead of `running`, and `eclipse doctor` reporting the stale ones. (#225)
- **`/retry`** — the last question again, stored once. (#224)
- **`!command`** — a shell command from the composer without spending a turn, and the launch hints
  now name it. (#215, #217)
- **`search_files`** — so the model can find things instead of guessing at paths. (#216)
- **Cron from both surfaces** — `eclipse cron`, `/cron` in the session, and a pane on the dashboard,
  all reading the same store and rendering the same table; `/cron run` spawns the binary the timer
  spawns, not an approximation of it. (#230, #235, #167)
- **Sessions name themselves** — from their opening message, in one small model call, so a list is
  readable instead of a wall of prompts. (#168)
- **The dashboard wears the mark** — the eclipse and `eclipse` in the CLI's amber with the version
  faint, the same mark as the tab's icon; the SVG's geometry is the committed file's and its colours
  are `eclipse_core::palette`'s, so the brand is written down once. (#247)
- **A big paste becomes one chip** — `[Pasted #1: 12 line(s), 4210 chars]` in the line, the text
  restored on submit, the threshold `eclipse_core::paste`'s and rendered into the page; the
  transcript folds a pasted wall the same way. (#220)

### Changed

- **The model picker moved into the stats row** on the dashboard, where the rest of "what is this
  doing" lives, opening upward over the transcript instead of reflowing the column it reports on.
  Its Reasoning submenu shows and hides reasoning now and says plainly that the *effort* is fixed
  when the process starts — `/reasoning` in the terminal is the per-request dial. (#238)
- **The dashboard's transcript column is the pane** — the letter-sized page went, and the composer
  is full width with it. (#237)
- **One control for one job** — Send and Stop were two buttons for the same corner; now one button
  changes job and says `Starting…` while it does. (#236)
- **The dashboard is on the CLI's palette** — amber accent, same greys, same `◐`-style marks, from
  `eclipse_core::palette` rather than a second table in CSS. (#52)
- **`^T` prints history it cannot open** instead of saying nothing. (#219)

### Fixed

- **The command menu belongs to the line** — a wrong letter after `/` closed the menu for good;
  backspace reopens it, and `no command matches` is the only thing a wrong letter produces. (#253)
- **`/model` advertises the picker** rather than the syntax it replaced. (#218)
- **`/gateway` reads the port from this session's profile** when no unit is installed, so a
  hand-run gateway is not reported as broken. (#229)

### Known gaps

- The dashboard has no `!command`, no `/cron` verbs beyond the pane, and cannot parse what it does
  not implement: the command table is the CLI's, and the browser's vocabulary is a subset. (#254)
- The Reasoning submenu's effort rows are disabled rather than misleading: the dashboard builds its
  agent once, at startup.
- The composer's chip path is covered by tests, not by a driven browser paste.

### Added

- **`/bg <prompt>` and `/tasks`** — work that outlives the prompt. `/bg` starts the same run
  `eclipse run` would (same workspace, config, profile, tool policy) in a detached process with its
  own session id and returns to the composer at once; `/tasks` lists what those processes wrote —
  id, state, age and the last thing each did — and `enter` (or a number in the plain REPL) opens
  that session. The registry is `<state>/tasks/<id>.json`, and the state is read **through the
  pid**: an entry whose process is gone reads `died`, not `running` for the rest of the day, and
  `SIGTERM` cancels the turn so the entry says `stopped` and the question stays in the session.
  `eclipse doctor` reports the stale ones. Refused by `eclipse run`, `cron add` and the gateway,
  where there is no composer to return to. (#225)
- **`/yolo`** — approvals off for the rest of this session, and visibly: `/yolo` toggles,
  `/yolo on|off` sets, the readout says `approvals: auto` in amber for as long as it lasts, and
  nothing is written to `config.toml`, so a forgotten toggle cannot outlive the process. Applies to
  the next turn (the gate is chosen per turn); `/yolo off` also undoes a `--yes` session, and a
  `/bg` task inherits the mode at the moment it is spawned. `cron add` refuses it. (#226)
- **`/profile`** — which profile this session is, from which file it was loaded, under which home,
  and where its sessions are written; `/profile list` prints the same table `eclipse profiles list`
  does. The four answers come from the same code `eclipse doctor` and `/settings` read, so the three
  cannot disagree about a path. `/profile <name>` is refused: switching would mean a new config
  file, a new home and a new store under one transcript. (#228)
- **`/gateway`** (also `/platforms`) — what the long-lived process is *doing*, where
  `eclipse gateway status` only says whether the unit is up: how long it has been active (systemd's
  boot clock against `/proc/uptime`), the port it is configured to serve and whether that port
  answers (a connect capped at 400 ms, so a dead gateway cannot stall the composer), how many jobs
  are scheduled and enabled with the newest run's outcome, and which profile and config file the
  *unit* was installed for — so a gateway serving another profile is reported as another profile.
  Read-only: the verbs that change it stay outside the session, and nothing here writes a file or
  opens a store. `/platforms` prints the same report plus the truth about messaging platforms —
  there are none yet, and it shows the columns one will have rather than pretending. (#229)
- **A big paste becomes one chip** — paste a log and the composer holds it aside, leaving
  `[Pasted #1: 12 line(s), 4210 chars]` in the line; the text goes back in on submit, so the model
  reads the paste and never the chip, and clicking a chip drops it. The threshold is the terminal's
  (`eclipse_core::paste`, one constant rendered into the page), so the two surfaces cannot disagree;
  the transcript folds a pasted wall the same way (`9 lines · 314 chars — click to read`). A body over
  4 MB is refused by name — how big it was, how far over, and to send a path instead — from a check
  that runs before the body is read, rather than axum's bare `413`. (#220)
- **The dashboard wears the mark** — the mark and `eclipse` in the CLI's amber with the version
  faint, the three things the terminal's header line carries, and the same mark as the tab's icon on
  the sign-in page too. The mark is served as `/logo.svg` from `assets/logo`'s geometry with its four
  colours replaced by `eclipse_core::palette`'s, so the brand is written down once; both icon routes
  sit outside the login layer (an icon is requested before anyone signs in) and the page's CSP gains
  `img-src 'self'` for exactly them. (#247)
- **The model picker is in the stats row**, flush right, where the rest of "what is this doing"
  lives — not a footnote under the wordmark styled as a link. Its menu opens upward over the
  transcript, walks with `↑`/`↓`, closes one level at a time on `Escape` with focus handed back, and
  carries a **Reasoning** submenu: the show/hide toggle is the page's own display and works now,
  while the effort levels are listed and visibly disabled with the reason (the effort is fixed when
  `eclipse-web` starts; `/reasoning` in the terminal is what changes it per request). (#238)
- **The dashboard's column is the pane** — the transcript and the composer were a letter-sized
  ribbon centred between two gutters (`max-width:800px`/`840px`) while the sidebar ran to its own
  edge; both caps are gone, one 20px gutter is the only margin, and there is no breakpoint to jump
  on a resize. Only your own turn is still a block (panel fill, blue left rule): the model's answer,
  its reasoning fold and its tool rows render on the page background with no fill and no frame, the
  way the terminal prints them. Approvals and errors keep their frame — they are a question and a
  verdict, not a turn. (#237)
- **Send is Stop** — one control in the composer instead of two, one of which was always dead. It is
  the height of one line rather than stretched to the textarea, and it names all three states: Send,
  Starting… (the few hundred milliseconds before the run's id arrives — a press there says so
  instead of doing nothing), and Stop, which cancels. (#236)
- **The command menu is a function of the line** — one wrong letter used to cost it for the rest of
  the line: `refilter_menu` took the menu out and returned when nothing matched, so backspace had
  nothing left to filter and only clearing the line brought it back. Now every keystroke refilters,
  a no-match line keeps the menu with one row saying `no command matches — esc closes this`, and
  backspace walking `/cron` → `/cr` → `/` filters the list out again. A space still ends the command
  word, `esc` still shuts it for that line, and `Tab` — an explicit ask — is the one thing that
  reopens it. (#253)
- **`/cron`** — the job table from the composer, and the two things you do to a job while working:
  look at it, or fire one now because it is about to be wrong. The table is the bytes
  `eclipse cron list` prints (one renderer, and the test compares the two rather than a copy);
  `/cron run <name>` runs the same `<binary> cron run` the timer runs, in a child process with the
  job's own route, workspace and approvals, waits, and reports the run's own summary and its exit
  code with the composer still open; `/cron logs <name> [n]` prints the last runs, defaulting to the
  same five as the command. The line under the table says what is actually firing the jobs — the
  systemd timer, which is not the gateway, since the gateway deliberately keeps cron on its own
  timer — so "installed but not enabled" and "nothing installed" are named instead of guessed.
  `add` and `remove` refuse and name the CLI, where the schedule and every named tool are validated
  while they are typed. (#230)
- **The cron pane no longer swallows the next session** — opening a session from the list, a hit in
  the find box, `+ New session` or a run that starts one all close the pane. The class behind it
  (`main.cron`) was written by the cron button and cleared by nothing else, so a session row still
  highlighted and its transcript was written into the DOM behind a pane only a reload would remove.
  One `setView(view)` now owns the column's class, the button's `.on` and its `aria-expanded`, and
  every path that changes what the column shows calls it. (#235)
- **`/reasoning`** — how much the model thinks, and how much of it you see, both from the composer.
  The effort is read **per request** (it used to be frozen into the client at startup, so the one
  moment you wanted a different level was the one the session could not do): `/reasoning high`
  changes the next body, `--global high` writes `[provider] reasoning_effort`, and `default` drops
  the session override. The display is this process's screen — `show`/`full`, `hide`, `clamp <n>` —
  and is never written to the file. What a level *becomes* is the backend's answer: a provider
  profile declares its vocabulary, its off switch and any vendor renames, so `xhigh` on llama.cpp
  reports `xhigh → sends high` and a model with an off switch and no graded dial says `no levels`
  instead of sending a level that is ignored. Two manifests ship and are editable
  (`provider-profile-llamacpp`, `provider-profile-ollama-cloud`), with the levels measured on
  Inkling 2 Mini, gemma-4-12b-it-qat and PC1's 125B. (#227)
- **Provider profiles decide, not just forward** — a profile now sees the model and the base URL, so
  the things that used to be folklore are manifest keys: a reply ceiling that clamps an ask down (and
  applies when nothing was asked), a context window and the field it goes in (`n_ctx` is not
  `options.num_ctx`), a temperature a route refuses outright, a `response_format` type it rejects
  (dropped, so a schema-constrained run degrades to a prompt instead of a 400), and the cheap
  `aux_model` it publishes. The **off switch is per-backend**: a level, a bool, or a whole table —
  and `ollama_off` picks the switch by host, because an Ollama server ignores `reasoning_effort` and
  takes `think = false` while `ollama.com` is the OpenAI wire and takes the opposite. `config check`
  and `tools schema` now say which profile is in force for the configured model and URL, and what it
  will send, so "which quirk is on" is a command rather than a manifest hunt. (#245)

## [0.7.0] — 2026-11-30

A day of repairs with three small additions, cut as a minor because one of them changes what an
upgrade does to the machine. Fifty of the seventy-six commits since `0.6.0` are fixes to things
that misbehaved in ways tests did not catch; the numbers below are the issue each closed.

### Added

- **`eclipse gateway start`** — `systemctl --user enable --now`, the exact inverse of `stop`. That
  mattered because `stop` is `disable --now`, a one-way door: a bare `systemctl --user start`
  afterwards brought the gateway back for the current boot and left the unit disabled, and nothing
  said so. `stop` now prints the way back. (#187)
- **`eclipse gateway restart`** — `systemctl --user restart`, enablement untouched. Deliberately not
  composed out of `stop` and `start`, which would disable the unit on the way past. It refuses
  without a unit, waits for the unit to report `active` instead of trusting the exit status, and
  says `restarted` or `started` depending on which it did. (#184)
- **`eclipse upgrade` restarts a running gateway.** The binaries on disk were replaced and the
  process went on executing the old image, with one sentence telling the reader to remember to
  restart it. Now the upgrade restarts it, or says why it did not (no unit installed; unit
  installed but not running), and `--no-restart` leaves the moment to the caller. Both upgrade
  channels go through the same code, so they cannot drift. (#184)
- **The interface says goodbye.** An interactive exit clears what it drew and prints one line —
  `eclipse 0.7.0 · session …a1b2c3d4 · 12 turns · 93.3K tokens · 3m20s` — because a shell prompt
  under a half-drawn frame reads exactly like a crash. `[cli] clear_on_exit` is `screen` (the
  default: the visible screen goes, the scrollback stays), `all`, or `off`. The plain REPL prints
  the same line with no escapes. (#170)
- **`AGENTS.md` is read as an alias for `AGENT.md`** — same walk, same labels, same precedence.

### Changed

- **The opening pane has no picture.** The braille mark, the block-letter wordmark, the two fallback
  arrangements and the 48-column width floor they forced are gone; halving the mark (#169) only
  moved the problem. The pane is a header and a table now — the same at 40 columns as at 140 — and
  the name sits on its own line instead of floating above a column of values.
- **`eclipse gateway status` says which state it is in.** It keeps systemctl's own word (`inactive`,
  `failed`) and adds what it means: not installed, or installed with the unit disabled — the two
  states that need different commands. It still exits 1 when the gateway is down. (#187)

### Fixed

**The dashboard and the gateway**

- A wrong token is slower than a right one, and the login path answers `429` rather than handing out
  attempts. (#198)
- One cookie parser for the guard and the login check: two of them disagreed about a `; `. (#197)
- The auth-token floor is 32 characters, the same number Hermes uses, and it is enforced where the
  token is set rather than where it is compared. (#206)
- `POST /v1/chat/completions` takes the chat concurrency slot instead of bypassing the cap. (#125)
- `/v1` names the model that actually answered and refuses a request for a different one instead of
  silently serving something else. (#195)
- An API call is tagged, and the gateway sweeps its own sessions. (#136)
- `gateway install` and `gateway run` carry the profile they were given. (#134)
- The scheduled upgrade check has a deadline: a hung `git fetch` could hold a worker for ever. (#194)
- The store, the cron state and the settings write run off the async workers.
- A unit command systemd refused is a failure and exits non-zero: `install` that could not enable
  the unit, `stop` that left the process running. (#180) The unit's `ExecStart` is quoted, and
  `gateway status` fails when the gateway is down. (#179)

**Upgrade**

- A swap that stops half-way puts the replaced binaries back instead of leaving a mixed install.
  (#181)
- The printed rollback recipe actually rolls back: `install.json.old` is kept. Restoring only the
  binaries left the marker naming the new version, so the next upgrade called it up to date. (#182)

**Sessions, context and compaction**

- A delete that fails halfway leaves the session alone. (#150)
- The session directory and its WAL sidecars are owner-only. (#128)
- A stored handoff is keyed by its range, not by its size. (#129)
- Search answers newest first whichever backend runs (#148), and a search box has no wildcards in
  it. (#147)
- The store refuses a memory record its own reader cannot read back. (#130)
- The previous round's verbatim user messages survive a merge, and the handoff budget counts
  characters rather than bytes. (#131, #151)
- `{"result": false}` is empty, not content. (#149)
- The AGENT.md walk stops at the `$HOME` boundary instead of walking below it. (#152)

**Runs, approvals and tools**

- A resumed tool call belongs to the run — cancel included — replays the row the human approved
  rather than the transcript, records itself when it is collected, and runs the loop hooks like a
  live one. (#84, #124, #137, #138, #154)
- The budget note counts model requests, not tool calls (#156), and a reply that cannot be parsed
  out of budget reports the parse error instead of an empty answer. (#157)
- A shell's `-c` argument is read as a command line of its own by the risk policy, so the command
  inside it is what gets judged. (#132)
- Manifest-referenced plugin files are capped, and a cut prompt is marked. (#153)
- `--approvals-out` is refused when approvals are automatic; there is nothing to write. (#185)
- The approval menu gives up on a terminal that stopped answering instead of waiting for a key that
  cannot arrive. (#189)

**Providers**

- A request that already went out is not repeated by default; a retry is for a request that never
  reached the server. (#178)
- Reading a failed attempt's body is bounded by the idle budget, not by the read timeout. (#127)

**Config**

- `config set --profile` writes the overlay that actually wins. (#183)
- Every `Option` field is a setting, with a test that walks them all. (#177)
- `redact()` scrubs URL userinfo and secret query parameters, and `Dotenv` has a redacting `Debug`
  rather than a derived one. (#165, #175)
- `config init` writes the `.env` where the loader reads it. (#163)
- An empty `.env` value is absent, not an override, and a missing `.env` no longer fails every
  command. (#126, #162)

**Smaller things**

- A cron job runs in the workspace `--workdir` names (#135), and a failed delivery write no longer
  aborts the whole tick. (#188)
- `install.sh` refuses a `--prefix` that trims down to the filesystem root (#192), and does not
  re-point a symlink it did not make. (#191)
- `once_per_process` remembers no sessions, only that it spoke. (#159)
- The committed watermark is reset with the transcript it counts. (#133)

### Known gaps

Unchanged from `0.6.0`, and worth repeating because nothing above touches them: no MCP, no
sandboxing for `shell` beyond the policy, no TLS or multi-user auth on the dashboard, Linux x86_64
binaries only, and durable runs still not there — a run that dies takes its pending approvals with
it.

## [0.6.0] — 2026-11-30

### The whole thing stays up

The dashboard, the API and the scheduled check are one process now, and that process is what a
user unit runs. Before this, three things had to be started by hand and remembered: the
dashboard, the update check and nothing at all that answered an OpenAI-shaped request.

**The gateway (`eclipse-gateway`).** A new binary and its own crate. It serves the dashboard's
routes unmodified, merges `POST /v1/chat/completions`, and runs two background jobs: a minute
probe of the provider so `/healthz` is a read rather than a timeout inside a conversation, and
`eclipse upgrade --check` every `[gateway] check_interval_hours` whose verdict is logged and
nothing more — a version change stays a decision. `eclipse gateway install` writes and enables
`eclipse-gateway.service` (`Restart=always`, `WantedBy=default.target`, `Documentation=` the
installed `USER.md`); `run`, `stop`, `status` and `uninstall` are the rest of the family. Cron
keeps its own systemd timer, so a wedged tick still cannot take the dashboard with it.

**The layout.** `eclipse-web` is a library (`eclipse_web::{app,startup}`) plus a thin dashboard
binary; the gateway depends on that library, so the two can never disagree about what a profile
or a login token means. Three binaries ship: `eclipse`, `eclipse-web`, `eclipse-gateway` — in
`install.sh`, in the release tarball, and in the `upgrade` path that verifies them.

**The API.** `Authorization: Bearer <token>` — the same `web.auth_token` the dashboard uses, so
there is no second credential to keep. A browser cookie does not ride an API call. A
conversation is flattened to one prompt, each call gets a fresh session with `DenyAll` approvals,
`stream: true` is refused with a 400 instead of a silently non-streamed 200, and `model` /
`max_tokens` / `max_completion_tokens` are accepted and ignored rather than mis-mapped. The
loopback origin guard covers both halves: a foreign `Host` or `Origin` is refused with a 403.

**Verified live**, not only in tests: installed on a second box from a source checkout, unit
enabled and running, one pid answering dashboard + API + health, `kill -9` bringing it back on a
new pid, and a real completion through the API with the token from `.env`.

## [0.5.5] — 2026-11-30

### The window holds the work, not the thinking

Two things were being paid for that could not do any more work.

Reasoning was echoed back for the whole session, not just the turn that produced it: the `openai`
profile asks for `reasoning_content` because a backend with interleaved thinking needs its plan
back, and that was read as an instruction to keep every earlier thought in every later request. It
now stops at the newest user message. On a real session measured here, thinking was 35% of the
window, and in a multi-turn session all of the finished turns' share of it was waste.

`write_file` would clobber a large existing file without a word. A rewrite carries the whole file as
a tool-call argument and that argument stays in the conversation: rewriting a 44 KB file to change
two lines costs about 12k tokens of context for the rest of the session, and the same file was
rewritten twice in the session that prompted this. Past `[tools] rewrite_guard_bytes` (32 KB; `0`
turns it off) an overwrite needs `force: true`, and the refusal names `patch` and the size it would
have cost. Creating a file is never guarded, and neither is a rewrite below the threshold.

## [0.5.4] — 2026-11-30

### A turn is not capped at ten tool calls

Ten was a chat budget wearing a build budget's clothes: read, patch, test, retry is six, and a run
that writes a file and verifies it needs more than that before it has delivered anything. The cap is
gone by default — the same default Hermes' engine has — and `[agent] max_iterations` takes a number
when a box wants one, or the word `unlimited`, with `0` and `-1` meaning the same thing for the
people who type that.

A config written by an older `config init` still says `max_iterations = 10` and keeps that cap: the
default moved, the file did not. Delete the line, or set it to `unlimited`.

When a cap is set, the model is told. Two tool calls left earns a paragraph saying to finish the
deliverable before starting a new check; the last call earns one saying to deliver what exists. A
run with no budget is told nothing, because that would be noise in every request.

### The tool says where it may write

`write_file` and `patch` described themselves as writing "inside the workspace" and never said which
directory that was — so a model asked to save a file somewhere else spent the whole file on a call
that could only be refused, and found out afterwards. Both now name the root, in the description and
in the `path` field itself, which is what a model reads while composing the call.

## [0.5.3] — 2026-11-30

### A turn is framed, and a tool call is one line

The transcript answered "what was said" and "what was run" in the same column, so the answer was
buried under three lines of exit code and stdout per call. Now a question sits between two rules, the
answer under a line that names it and is closed by its own rule, and a tool call is a single line —
`✓ shell({"command": "date"})` — where the glyph is the verdict: ran, failed, or declined. What a call
printed goes to `~/.eclipse/state/log/<session>.log`, which did not exist before and should have.

An answer with no text draws no card: the tool-calling message would otherwise leave a name on an
empty frame.

### The mark is dots, not blocks

The logo was drawn in half-blocks, which meant compositing it over the near-black it was designed
against — and a tile of almost-your-background is a tile you can still see. It is braille now: a
2x4 grid of dots in a single glyph, so there is a foreground and no background, and the terminal's
own colour becomes the mark's dark disc. The grid is twice as fine as the old one in both
directions, the light still runs round the rim from the upper left, and the sweep never reaches
white or black — a rim that fades to either extreme stops being a ring on a background that matches
it. Nothing in the mark sets a background colour any more, and a test says so.

### The transcript is the terminal's own scrollback

The interface no longer takes the screen. It draws a small live region at the bottom — the turn still
being written, the composer, the readout — and *prints* everything that has finished above it, into
the terminal's ordinary buffer. So the wheel scrolls real history instead of a viewport this program
had to invent, the scrollback can be selected and copied like any other output, and the interface has
no view of its own to scroll: `⇧↑`/`⇧↓`, `PageUp`/`PageDown`, `⌃Home`/`⌃End` and the `scroll` field
behind them are gone, and `↑`/`↓` walk the prompt history again.

The pane is told how much room it has. It used to be told the window's height, which is ten, so the
splash quietly demoted itself to its letters-beside-the-facts arrangement and the mark vanished; it is
now given the terminal's height less the window and the header — what a printed pane can actually
occupy — and the letters sit against the mark's bottom instead of hanging off its top, where they
crowded the curve and read as level with the facts column.

The screen is cleared on entry — `ESC[2J`, home, `ESC[3J`, scrollback included — the way Hermes does
it: without the third sequence the banner starts under whatever the last command printed and the two
read as one document. It is also the anchor the inline viewport needs, since after a clear-home the
cursor is at a row the program knows.

Printing and drawing cannot both be true of one cell, so the transcript is append-only:
`stable_line_count` marks where the finished lines end, the last block is held back until it stops
changing, and a watermark in `App` stops anything being printed twice.

### The pointer goes back to the terminal

The full-screen interface no longer asks for the mouse, and with that goes the whole layer that
asking for it required: the selection drawn over the pane's own lines, the right-click menu of Copy
/ Paste / Clear selection, `shift+ctrl+c` and `ctrl+v` bound to a clipboard of this program's
making, and `tui/clipboard.rs`, which shelled out to `wl-copy`, `xclip` or `xsel` and fell back to
an OSC 52 write. All of it existed because mouse reporting was the only way to get the wheel, and
mouse reporting is also what takes a terminal's selection, its own menu and its own clipboard away
from it. What that bought in practice, on a machine with none of those three tools installed, was a
copy that announced "copied 41 character(s) via osc 52" — a send, so unverifiable, and refused in
silence by a great many terminals — and a paste that answered "no clipboard tool found", while the
terminal next door had been able to do both the whole time.

So drag, the menu, copy and paste are the terminal's again, and whatever it binds `Ctrl+Shift+C`,
`Ctrl+Shift+V`, `Ctrl+Shift+Insert` or right-click → Paste to is what they do; none of them reaches
Eclipse. The interface still reads the *result* of a paste, through bracketed paste, because that is
the only door a terminal's own paste comes through — long or multi-line pastes still become a
numbered chip, and the model still gets the text behind it. `tests/native_terminal.rs` now fails the
build if the `tui/` sources name mouse reporting or a clipboard tool again.

Keys follow from that. With nothing reporting the mouse, an unreported wheel notch arrives as an arrow
key, which is why the interface no longer takes the screen at all — the section above is what hands
the wheel back — and `↑`/`↓` are the prompt history again, with `Ctrl+P`/`Ctrl+N` beside them.

## [0.5.2] — 2026-11-29

### Copy and paste with the mouse

Right-click over the transcript opens a small menu — Copy, Paste, Clear selection — and a drag
selects without copying anything by itself. `shift+ctrl+c` copies the selection, `shift+ctrl+v`
pastes (`ctrl+v` too — the legacy keyboard protocol gives both the same byte), and `shift+insert`
and `shift+drag` still reach the terminal for anyone who wants the screen as plain text.

Copy goes through `wl-copy`, `xclip` or `xsel` when one is installed and falls back to OSC 52, and
the note says which route ran: OSC 52 is a send, and a terminal configured to refuse it refuses it
in silence, which is what "mouse copy does nothing" looked like. The wheel, the selection and the
menu all exist here for the same reason — mouse capture is what buys the wheel, and it is also
what takes the terminal's own selection and menu away.

### A new session is a new session

`recall-sessions` is no longer on by default. It searched the archive with the first prompt of a
new session and pasted up to three earlier matches into the request before the model had said
anything — so a new topic started out carrying the previous one, chosen by keyword overlap, and an
agent that reads "## Recalled from earlier sessions" anchors on it. The archive is reachable the
way it should be: `session_search`, when the agent decides it needs history, with a query it wrote
itself. The hook is still there; name it in `[hooks] order` to turn it back on, and `config show`
now prints off hooks as `- recall-sessions @ on_completion_call (off)`.

## [0.5.1] — 2026-11-29

Four things found by using it, and one of them was not what it looked like.

### A long reply is not a hung reply

`provider.timeout_secs` was applied as reqwest's `.timeout()`, which bounds the **whole**
request including the body — so it was a wall-clock deadline on the reply. A reasoning model
producing 11 885 tokens at 99 tokens/s takes 120 s, and the default was 120: the client hung up
one token before the model finished and reported "the connection dropped mid-reply", blaming the
server for a drop it caused itself. The server's own log said so — `end=cancelled` — while it had
been streaming smoothly the whole time.

The budget now means what a person means by it: **seconds of silence tolerated**. `connect_timeout`
covers the head; every body read is bounded by it, so a reply that keeps arriving can take as long
as it takes, and a genuinely wedged endpoint still fails inside one budget with a message that
says which rule broke. Both doors had the bug: the streaming read and `chat`'s whole-body read.

### Reasoning folds

A reasoning block now shows five lines and a count that grows while the text arrives —
`+36 line(s) · thinking · ^T shows it all` — so it reads as proof the run is alive instead of
burying the answer a screen further down. `^T` opens every block; `^Home`/`^End` jump to the top and
back to the tail, and while the view is held back the hint line says how to return.

### The mouse can select

Dragging over the transcript selects what it crossed and copies it on release through **OSC 52**,
which also works over ssh. A click selects nothing. Dragging past the edge scrolls. This is the
half of mouse capture that was missing: turning capture on bought the wheel and took the
terminal's own selection away.

### Approvals are about risk, not about tools

Every tool call used to ask, which is how a run that wanted to build a Tetris game was stopped at
`ls -la && pwd` and would have been stopped at every step after it. A prompt per call teaches a
person to press `y` without reading, and the one prompt that matters then arrives in a stream of
them.

`risk::danger(command)` now decides: `rm`, `dd`, `sudo`, service and power changes, filesystem and
partition tools, a forced push, `curl | sh`, a pipe into a shell, a redirect at a block device,
package managers, account and permission changes — each with the *reason*, which the prompt shows.
It reads the command segment by segment, so `cat x | xargs /bin/rm` is caught and
`grep -rn 'rm -rf' docs/` is not. `write_file` and `patch` no longer ask at all: they refuse
everything outside the workspace already, and the refusal is the gate. The old behaviour is still
available — `write_file = "ask"`, and the new `[tools] shell_ask = "always"`.

## [0.5.0] — 2026-11-29

Settings you can change, a doctor, and the archive as memory.

Three milestones: M23 (sessions you can manage), M24 (settings in both surfaces and
`eclipse doctor`), M26 (the archive as memory).

### M24 — settings, and a doctor

- **One catalogue of keys, and `config set` over it.** `Config::settings()` derives every key
  the build reads — value, default, whether it is a secret, when it applies — from the config
  itself, so `eclipse config keys`, `config set key value`, `config unset key`, `/settings`,
  `/set`, the dashboard's `GET`/`POST /api/settings` and `doctor` read one list. A write is
  **proved before it lands**: the edited document is parsed again and refused if the loader
  would reject it, and a key nothing reads is refused by name with a did-you-mean list.
  Comments in the file survive, because the write edits text rather than re-serialising.
  `unset` comments the line out, so the default comes back and the old value is still
  readable.
- **A secret is a credential, not a word.** `context.window_tokens` was being redacted because
  its name contains `token`; a count is not a secret.
- **`eclipse doctor`.** Config loads, the provider answers (`--offline` skips it), layout,
  permissions, the session database and full-text search, stale locks, plugins, skills, and
  whether the shell isolation the config asks for exists on this machine. Every finding
  carries the command that fixes it. `--fix` applies the repairs that need no judgement —
  create a directory, restore `0600`, clear a lock whose holder is gone, disable a plugin whose
  directory is missing — then re-reads, so the summary describes the state it leaves.
  `--strict` exits 1 on warnings, `--json` is one object, `--enable NAME` puts a plugin back.
  A config that does not load is the first finding, not a refusal to run.
- **`/settings` and `/set` in both interfaces**, one module behind both so the full-screen
  interface and the plain REPL answer with the same words; a secret shows as `(set)`, never as
  a value.
- **Settings in the dashboard**: a panel over `/api/settings` behind the login and CSRF guard,
  reading and writing the file on every request. Rows are built as text, never as markup.

### The terminal: the wheel and the paste

- **The wheel scrolls the transcript.** `ratatui::init()` does not enable mouse capture, so a
  wheel notch arrived as an arrow key — and ↑/↓ walk the prompt history. The wheel scrolled the
  command line instead of the conversation. Capture is on; three lines a notch, and a notch
  stops following the tail. Text selection needs shift held, and the hint line says so.
- **A paste is one paste.** Bracketed paste was off, so every newline inside a paste arrived as
  `Enter` — and `Enter` submits. Pasting a prompt with a blank line in it produced a dozen
  "a run is in flight" refusals instead of the text. Now a short single-line paste goes into the
  line, and anything longer or multi-line becomes `[Pasted #1: 4 line(s), 96 chars]`: kept
  aside, put back on submit, deleted whole by backspace.

### M26 — cross-session recall

- **`recall-sessions`: the archive, injected as memory, on by default.** Before the first model
  request of each prompt, Eclipse searches this profile's archive for the prompt's content words
  and puts the closest earlier sessions in front of the model as a labelled document — with the
  session id, its title, its age and the row — plus the `session_search` call that reads around
  it. Computed, not generated: full-text queries over the same SQLite index `sessions search`
  uses, no model call, so the block cannot contain a fact that was not in the archive. Once per
  prompt (it fires only when the newest message is yours), silent when there is nothing, and
  capped by `budget_chars` including its own pointer. `[hooks] order = []` turns it off.
  Settings: `results` (3), `budget_chars` (1200), `min_query_chars` (24),
  `include_this_session` (false).
- **`session_search` can now reach the whole archive.** A `query` with no `session` searches
  every session and answers with the ones that matched — id, title, age and row, at most three
  rows per session — and ends with the call that reads around a hit. Before this the search was
  filtered to the running session and a miss said "3 other session(s) had matches" without ever
  naming one, so the pointer was a dead end. A named session still narrows the search, and its
  miss now lists the sessions that did match.
- **`hooks::from_config` takes the session store**, because `recall-sessions` reads it. One
  builder, so a hook cannot derive a state directory of its own and disagree with the run.
- `session::ago_words` renders an age for both surfaces, so the hook and the tool cannot spell
  "3d ago" two ways.

### M23 — sessions you can manage

- **`pinned` is a column on `sessions`.** A pinned session sorts first in `sessions list`, in
  the `/resume` picker and in the dashboard, and no retention policy deletes it. `eclipse
  sessions pin <id>` / `sessions unpin <id>`; `sessions list` marks a pinned row `★`, and the
  `/resume` detail line says `pinned`, so an old session above a newer one is explained.
- **A prune works under a pin and says what it left.** `prune_candidates` now returns a plan
  (`candidates` plus `pinned_kept`): `sessions prune` prints `N pinned session(s) were out of
  reach`, and auto-prune appends `; N pinned kept`. A pinned session keeps its place in the
  ageing ranking — the same accounting `-s` and `auto_prune`'s protected session already had — so
  `--keep-count 1` with a pinned older session removes nothing rather than two.
- **The dashboard can rename, pin and delete.** `POST /api/sessions/:id/rename`,
  `/pin` and `/delete`, each behind the existing login cookie and `X-Eclipse-CSRF` token, each
  calling the store function the CLI calls — so a rename in the browser is the rename
  `eclipse sessions rename` performs. Rows show `pin`/`unpin`, `rename`, `copy id` and `delete` on
  hover; `delete` asks first and is the whole session (transcript, title, memory, lock file);
  `copy id` needs no token because it changes nothing. The list is rebuilt from
  `GET /api/sessions` after every write, with `textContent`, so a title is never markup.
- **The column is added to an existing database in place.** `CREATE TABLE IF NOT EXISTS` says
  nothing about a table that already exists, so `Db::open` checks `PRAGMA table_info` and runs
  `ALTER TABLE sessions ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0`. Without it a 0.4.1
  `sessions.db` would keep opening and fail later with "no such column".

## [0.4.1] — 2026-11-29

Two corrections to 0.4.0, both found by reading what the installed binary actually printed.

- **`eclipse tools list` now reports the shell isolation in force** — the mode, the path to
  `bwrap` when it was found, and, in yellow, the two cases that matter: `process` running
  uncontained because the package is missing, and `fs` refusing for the same reason. 0.4.0
  documented this line and did not print it, which is the exact failure mode the documentation
  exists to avoid.
- **The state directory left the default hide list.** `~/.eclipse` contains the scripts
  directory every run writes into, so a hide over it could never be applied — the status line
  carried a "not hiding" warning on a default install that never meant anything. The list is
  now `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.hermes`; a profile that keeps its state elsewhere can
  add its own.

## [0.4.0] — 2026-11-29

M8 was the last open milestone and it was mostly honest about itself: one piece of work and a
handful of stances nobody had written down. Both halves are now closed. The stances are
decisions 15–18 in `docs/TODO.md`; the work is the sandbox.

- **`shell` runs commands in a namespace by default.** `[tools] shell_isolate = "process"`
  puts every command in a private PID namespace through bubblewrap: the filesystem is
  untouched, but nothing the command starts outlives the call, because the namespace's init
  dies and the kernel takes the rest with it. That is the hole the cancellation work could not
  reach — a daemon that double-forks and is reparented to init — closed without a cgroup.
- **`fs` is the stronger mode, and opt-in.** Read-only `/`, a fresh `/tmp`, the workspace and
  the scripts directory writable, `shell_isolate_hide` paths replaced by an empty directory,
  network optional. A build that writes outside the workspace needs that path in
  `shell_isolate_writable` — the honest reason this is not the default.
- **What happens without bubblewrap is decided per mode, not globally.** `fs` promised a
  read-only machine and **refuses** rather than run uncontained — that refusal is the mode
  working, not failing. `process` runs the command plainly and appends one sentence to the
  result saying it was uncontained and how to fix it, because a default that broke every
  command on a fresh machine would be an outage wearing safety's clothes. A test caught the
  first version of this: an environment with a minimal `PATH` could not run `chmod`.
  `eclipse tools list` and `config check` report the mode in force and whether `bwrap` is on
  `PATH`.
- **A hide that would erase the workspace is dropped and reported**, since emptying the run's
  own directory would break every command in it. Found by a test whose tempdir lived under a
  default-hidden path — which is exactly how a user would find it, only later and less
  pleasantly.
- **Containment is announced when it stops something.** A command that looks like it
  backgrounds a process gets one sentence after its output saying it was stopped and which
  setting to change, instead of leaving a server to vanish silently.

bubblewrap is a system package, not a dependency Eclipse ships (decision 15). Both binaries
are unchanged otherwise; the 721-test core suite runs with `process` in force.

## [0.3.1] — 2026-11-29

The dashboard refused a browser that reports `Origin: null`, which is what an embedded pane, a
sandboxed frame, a `file://` page or a header-rewriting extension sends. The refusal was correct
about the header and wrong about the person: the page had loaded fine, the token was right, and
the sign-in post was turned away before the token was ever compared.

- **Writes need either this origin or the session's CSRF token.** The page carries the token in
  `<meta name="csrf">` and sends it as `X-Eclipse-CSRF` on every request that changes something;
  the token is minted with the session and compared in constant time. A page on another site
  cannot read it, so the guard did not get weaker — it stopped depending on a header browsers are
  free to leave blank.
- **Reads are never judged by `Origin`.** A cross-site `GET` changes nothing, and the session
  cookie is `SameSite=Strict`, so it does not even arrive with one. Refusing these only broke pages
  that a browser renders inside a frame.
- **The sign-in post accepts an anonymous origin.** The token in the body is the credential, so a
  page with no origin can do nothing a guesser could not, and a named foreign origin is still
  refused.
- **The sign-in page says when it is inside a frame**, where the session cookie cannot be kept,
  instead of letting a correct token look like a wrong one.
- `Origin: null` now has its own refusal, naming the four things that produce it, for the writes
  that still need the token.

## [0.3.0] — 2026-11-29

An install made from a tarball can finally upgrade itself, which is the half that made a
downloaded release worth downloading. Plus a refusal that explains itself.

- **A release install can be upgraded.** `eclipse upgrade` used to refuse a `channel: "release"`
  record outright: only a checkout could be pulled and rebuilt. It now asks for the newest tag
  (`api.github.com/repos/mmhorda/eclipse/releases/latest`, or `[update] releases`), downloads that
  tag's tarball and `SHA256SUMS`, and verifies the SHA256 before anything is unpacked — a mismatch
  prints both digests and installs nothing. The unpacked `eclipse --version` then has to name the
  tag that was just downloaded, which is what catches a wrong-platform or truncated tarball before
  it is worth anything. Only then are the two binaries copied beside their targets and renamed
  over them, with the previous ones kept as `<name>.old`: there is no moment with no binary, and a
  rename back is the documented rollback. The install record is rewritten last, so a failure at
  any earlier point leaves an install that still runs what it ran before. `--check` asks the
  release question and downloads no assets; `--dry-run` asks it (it must, to know the tag) and
  prints the plan instead of fetching.

- **`install.sh` understands a release tarball.** Run from an unpacked tarball — the two binaries
  beside the script and no `Cargo.toml` — it installs those binaries instead of trying to build,
  and records `channel: "release"` with the tarball's `VERSION`. A checkout still records `source`
  and its commit. The record gains a `version` field for both channels; a `release` record from
  before it existed is refused with a message naming what records it. `--uninstall` now removes the
  `.old` copies too.

- **The update notice compares versions on a release install.** A source install still compares
  commits (`a newer eclipse is available (a1b2c3d, installed 9f8e7d6)`); a release install asks for
  the newest release and says `(v0.3.0, installed 0.2.0)`. `[update] releases` points that question
  at a mirror, the same way `[update] remote` points the commit one.

- **A major version asks first.** A tag whose major number differs from the installed one prints
  the version pair and the release page and wants a `y`; with no terminal to ask in — a cron job,
  a pipe — it refuses rather than assuming.

- **The dashboard's origin refusal says which check failed.** Every refusal used to read
  `forbidden: non-local host or origin`, which cannot tell a request that arrived through the wrong
  name (a LAN address, a proxy, a stale bookmark) from one another page sent — so a login that
  never reached the token looked like a rejected token. It now names the header, the value and the
  rule, and points at the SSH tunnel for reaching the dashboard from another machine. A trailing
  dot is treated as the same name (`localhost.` is `localhost`), and the Origin comparison takes
  the authority whatever the scheme instead of requiring a literal `http://`.

## [0.2.0] — 2026-11-29

The first release since `v0.1.0` (2026-11-28): 51 commits, 836 → 1 071 tests, and four
subsystems that did not exist in it — compaction as a compiled handoff (M22), durable
approvals (M13), structured output (M15) and MCP as a plugin kind (M7) — plus the dashboard
catching up with the terminal, `config check`, cancellation that reaches the work, tracing
and cassettes, `session_search`, and `cron` accepting a schema.

Two changes are not additive, which is why this is a minor version: the compaction engine was
replaced — the oldest-turn trim is gone, `/compress` was added — and the `context_summarize` key
under `[context]` was removed with it (a config that still sets it is named by `eclipse config
check`). The `stats` event's `budget_tokens` also stopped echoing the config field and now
carries the rail the request was planned against.

- **`eclipse upgrade` no longer names a release version in its refusal.** A release install is
  refused because the download-and-swap channel is not implemented, and the message used to add
  "v0.1.0 is public with one" — a fact that goes stale at every release. It now says tagged
  releases exist with a tarball attached, and names none.

- **The dashboard picks a model.** The name under `eclipse` was a static caption of whatever the
  process started with; it is now a button that lists what the endpoint serves (`GET /api/models`,
  answered from the provider's own `GET <base_url>/models` so a name it does not serve cannot be
  chosen), marks the one the next turn will use, and switches with `POST /api/model`. Like
  `/model`, the choice is for the next run only — the config file is not written and a reply
  already streaming keeps its provider — and the list offers `back to <name> (what the config
  names)` while a pick is in force. A pick also re-probes the endpoint for that model's window in
  the background (2 s bound), so the read-out's rail and compaction follow the model instead of
  the startup one. An unreachable endpoint is a 502 that says why, not an empty list.

- **The dashboard prints the numbers the terminal prints.** A read-out bar above the message box
  is filled from the `stats` event of each model call: `ctx 30.0K/279K · first 1.5s · wall 2.9s ·
  ↑48 t/s · ⚡19.0K (63%)` — the prompt the server counted against the rail the request was planned
  with, time to the first streamed character, wall time, decode speed, and the prompt tokens the
  server served from its cache. `tokens()` and `duration()` are ports of the CLI's
  `short_tokens`/`short_duration`, so `30.0K` and `1m35s` spell the same in both surfaces, and a
  field the server did not report is `--` — never `0`, and `latency_ms` of 0 counts as unreported.
  The bar clears when a chat is opened or started, because stored messages carry no usage. The
  event's own documentation was three events behind (it never listed `stats`, `reasoning`,
  `tool_call_delta` or `schema_rejected`); both event tables now do.

- **Two numbers the bar exposed are fixed.** `TurnStats.budget_tokens` carried
  `provider.context_budget_tokens` verbatim, so a session governed by `compact_at` of the window
  reported `0` while the loop was watching a real rail; it now carries `Agent::context_budget()`.
  And `eclipse-web` never asked the endpoint for the model's window, so a browser process with only
  `[context] compact_at` configured had no budget at all — nothing for compaction to trigger on,
  where the terminal would have compacted at 85% of a probed 328K. The probe is now
  `Agent::probe_advertised_window`, called once at startup by both front ends (bounded at 2 s, best
  effort). `ctx` follows the CLI's rule of preferring the server's own prompt count over the
  chars/4 estimate.

- **The last named follow-ups are closed: the two M5.4 leftovers, `cron --schema`, and the MCP
  switch.** `/resume` in the interface gained a filter — every printable key narrows the list by
  case-insensitive subsequence over the title, the preview and the id, arrows move, `esc` clears
  the query and then closes the list, and the title counts `3 of 12 stored`. In the dashboard a
  find box searches the *transcripts* through `GET /api/search?q=`, which is `store.search` per
  message with the session's name joined from one `list()`; a hit draws as `session · #n role ·
  the line that matched`, the query is debounced with a newest-answer-wins sequence number, and
  clearing the box restores the session list from a DOM clone rather than an HTML string. A cron
  job can now demand a shape (`cron add --schema`, `schema =` in a `[[job]]`, or the tool's
  `schema` argument): it rides in the request as `response_format`, a reply that is not JSON
  fails the job and the tick, and the schema is resolved when the job is added so a typo is
  refused at the terminal instead of at 07:30. And `--no-mcp` starts no server at all — no
  process, no tools, no warnings — with `[plugins] mcp_timeout_secs` as the machine-wide ceiling
  for `[[mcp]]` entries that state none. `j`/`k` no longer move the picker: they type.

- **Install seeds the context files.** `eclipse config init` (and `eclipse setup`, which is the
  front door) now writes `memory/AGENT.md`, `memory/USER.md` and an empty `memory/MEMORY.md` on
  first install — the three files the context layer is built on, so an install whose agent knows
  neither who it is talking to nor how to work here is not considered finished. The starter text
  is shape, not facts: `AGENT.md` is instructions about how to work, `USER.md` is who the operator
  is, and `MEMORY.md` starts empty — it is what the `memory` tool fills. Existing files are never
  overwritten, and a blank file no longer prints an empty section in the system prompt.

- **The hook surface's two held-back items land.** `RequestPatch` gained `documents` (extra
  messages spliced in after the system block, never stored) and `history` (replaces the
  conversation after the system prompt, never stored) — both are this turn only, and a hook's
  system prompt is always kept. `DispatchAction::Repair { name, arguments }` rewrites a call in
  the guard loop before it runs, so a malformed call can be repaired instead of spinning to the
  malformed-call guard; the event stream reports what actually ran. Both merge by the same rules
  as the rest of the patch (documents concatenate, history is last-writer-wins) and both are
  covered by tests that name the sentence they prove.

- **`eclipse upgrade` no longer states a stale fact.** A `release` marker was refused with "upgrading
  one needs tagged releases to download, which do not exist yet" — but `v0.1.0` is tagged and public
  with a tarball, so the sentence told the user something they could check and find false. It now
  names the half that really is missing: there is no download-and-swap path. Two tests changed with
  it (one asserted the old wording, one asserted the message names `v0.1.0`).

- **Docs caught up with the code, pass two.** The first pass fixed the honest list; a second read
  against the tree found the parts that had drifted earlier and stayed wrong: `README.md` called the
  conversation store "plain JSONL files" (it is `sessions.db`, with FTS5, and the JSONL files are
  imported once and left behind), described context as dropped oldest turns (M22 keeps a head and a
  verbatim tail around a compiled handoff), said the handoff lives in `<id>.memory.json` (it is a
  `memory` row), and claimed three crates with "four built-in tools" in the guide (thirteen).

- **Docs caught up with the code, pass one.** `README.md` still called MCP "parsed and reported as
  unsupported", said no release binaries were built (they are: `v0.1.0` ships a tarball plus
  `SHA256SUMS`), and described a `shell` child escaping the process-group kill — all three were
  true when written and none of them is true now. The "Done" list also never gained entries for
  skills, `scripts/`, MCP, deferred tools, `execute_code`, subagents, durable approvals, structured
  output, resume or `upgrade`, so the README read as if the last third of the project had not
  happened. `docs/TODO.md`'s M8 row was the last milestone still unmarked, its "next work" paragraph
  still pointed at M7 and M8, and the M3b record's "no skills and no MCP client yet" read as
  present tense. `docs/TECHNICAL.md`'s limitations carried the same three stale claims. Fixed by
  checking each statement against the tree (`release.yml`, `skills.rs` search paths, `/proc`
  descendant walk, `run_typed`, `run --approvals-out` → exit 3) rather than by trusting the prose.

- **Cancellation now stops the work, not just the transcript.** Ctrl-C (or `Cancel`) used to end the
  run at its next checkpoint and leave the machine busy: a `delegate` child kept calling the model,
  an MCP tool call kept waiting for its server, and a `shell` child that ran `setsid` escaped the
  process-group kill. `RunScope` carries the run's flag, so a subagent runs with it and stops at its
  own next checkpoint; `McpTool` honours it, ending the wait within 100 ms and stopping the server;
  and the shell's kill now walks `/proc` for descendants before signalling the group, because the
  parent link is what survives `setsid`. The first attempt at that walk silently did nothing —
  `Running`'s `child` is `kill_on_drop` and dropped before the guard that walks, reparenting the
  escapee to init — which is why the guard is now declared above the child and the case has a test.
  A server that dies mid-handshake also reports its own stderr now instead of just `Broken pipe`.
  New `cancel_reach.rs` proves the model request's socket closes and the child tree dies.

- **`eclipse config check`: the keys nothing reads.** A typo in the config (`shell_allowist`,
  `max_iteration`) or a key in the wrong table (`api_key` under `[web]`) loaded cleanly and did
  nothing, which is how a config looks right and sends no key. `config check` reads the base file
  and the profile overlay, names the table and the key, and points at the table that *does* read it.
  The schema is the loaded config serialised back to TOML, so there is no second list of key names
  to drift. It warns rather than refuses — an overlay may legitimately carry a key this build does
  not know — with `--strict` for an exit code and `--json` for a script. The load itself is
  unchanged.

- **MCP servers are a plugin kind now.** `[[mcp]]` in a plugin manifest names one stdio
  JSON-RPC server (`command`, `args`, `env`, `cwd`, `timeout_secs`, `policy`, per-tool `policies`,
  `prefix`, `override`, `disabled`), and every tool it lists is registered as a normal tool with
  `source = plugin:mcp:<name>` and the server's own `inputSchema` — same policy, approval prompt,
  hooks and `disabled` list as anything else. `crates/eclipse-core/src/mcp.rs` speaks
  `initialize` → `tools/list` (following `nextCursor`) → `tools/call`; the process is started on
  first use, published only after the handshake, killed on timeout or exit, and restarted by the
  next call, so a crashed server costs one failed call instead of a dead session. Calls into one
  server are serialised (a stdio pipe cannot answer two questions) and run on `spawn_blocking` so a
  slow server never parks a runtime worker. A tool name that collides with a built-in is refused
  with a warning naming the fix, and `kind = "mcp"` on a single `[[tool]]` now points at `[[mcp]]`
  instead of saying "not supported". Verified against `@modelcontextprotocol/server-filesystem`:
  12 of its 14 tools registered, and a live run called `list_directory` through it.
- **A run can ask for a shape, and check it.** M15's structured output: `RunOptions.output_schema`
  sends a JSON Schema as `response_format` (`json_schema`, `strict: true`), riding in
  `RequestPatch::extra_params` so the provider trait gained nothing; `Agent::run_typed::<T>` sends a
  schema and parses the reply into `T`, returning `Typed { value, session_id, reply }`; and
  `Agent::run_checked` is the one loop every entry point now shares, taking an optional
  `&Validator` so the parse belongs to whoever promised the shape rather than to the loop, which
  cannot know what it is parsing into. On the command line that is `eclipse run --schema
  <file|json>` (or `[agent] output_schema` as the default): the schema shapes the request, "is this
  JSON" judges the reply, a bad path fails before a request goes out, and a reply that does not
  parse gets **exactly one** retry carrying the serde error, then `Error::Unparsed { error, reply }`
  and exit status **4** — the reply is kept, because "invalid JSON" alone makes you re-run the
  prompt to see what it said. The failed reply stays in the transcript (nothing is swapped out
  behind the model's back) and `AgentEvent::SchemaRejected` reports both attempts, so the CLI
  readout, the TUI note and the dashboard's `schema_rejected` event say why a run took two turns.
  A backend that ignores `response_format` degrades to "parse anyway, report the failure". No JSON
  Schema validation and no `schemars` in core, deliberately: the caller's parser is the authority.
- **A run can stop on an approval and be finished by another process.** M13's durable approvals:
  `Approver::decide` now answers `Allow`, `Deny(reason)` or **`Defer`**, and `Defer` means nobody
  answered — the call does not run, nothing is invented for it, and the turn stops with
  `Error::AwaitingApproval`. The calls go into one `approvals` table keyed by the message that
  carried them, so "which calls are waiting" is a query rather than a state machine:
  `eclipse run --approvals-out <file>` records them and exits **3**, and
  `eclipse approve <session> --all | --index N [--deny REASON] [--no-resume]` answers them and
  resumes — the approved call really executes through the registry (same guards, same hooks, same
  policy), its result joins the transcript, and the model continues. A resume with no answer stops
  again instead of denying on your behalf, a turn is all-or-nothing across its calls, an answer is
  spent once its result is stored (so a second `approve` is a no-op, not a replay), and a second
  process is refused with `session <id> is in use by pid <n>`. The dashboard keeps its fail-closed
  timeout (a prompt you let lapse is a no) but a browser that vanishes now leaves the call on
  record instead of deciding for you. Tests: the store and trait contract, the loop's pause and
  replay, and an end-to-end CLI case that drives two separate processes.
- **The Session Log now outlives the prose ledgers, and gets a share of the budget.** The old
  fitting order spent the log first: on a 378-message middle at the 6 000-character default the
  document kept **three** log rows while `## Blocked` alone held 1.5 K chars, so the index that
  makes `[#N]` recoverable disappeared exactly when it was needed. Now the prose shrinks to
  `budget − 40%` (files, commands and blocked calls lose entries three at a time, then one at a
  time), the droppable sections and the verbatim block follow, the log's marker paragraph collapses
  to a single line under pressure — and **only then** are log rows given up, oldest first, with one
  `… N older log line(s) omitted` note. The prose is never given less than half the document either,
  so the split cannot run away the other way. Same session, same budget: 3 → 15 indexed rows. The
  identifier-retention tally falls (98/189 → 56/189) because 45 near-identical command lines stop
  being enumerated — a metric that rewards enumeration, recorded next to the gain rather than
  instead of it. `## Blocked` now says how many entries it lost (`(N older omitted)`), the way the
  file and command ledgers already did. Rationale and the precedent it follows (Hermes gives its
  `## Detailed Session Log` a 4 000-token budget and its mechanically extracted `## Anchor Index` a
  7 000-char one; Rig has no index concept at all) are in `docs/TODO.md`, decision 14.
- **The compaction harness: `eclipse compact verify` and `eclipse compact compare`.** M22's last
  slice, and the first time the handoff's claims are measured rather than asserted. `verify -s
  <id>` compiles the middle the way a run would — same planner, same tool-definition charge, same
  budget — and then re-reads the document's Session Log against the rows it cites: every
  alphanumeric fragment of every `[#N]` line against that row's own `clean`ed content, a
  `→ tool: target` line against the call the row really carries (read by the renderer's own
  `call_summary`, so the check cannot disagree with what was written), a `← …` line's tool name
  against the call it answers via `tool_call_id` — the name is never on the result row, so it is
  resolved by pairing rather than assumed. A fragment its row does not contain is a violation,
  printed with the ref, and the command **exits non-zero**. `--determinism` compiles twice from a
  fresh `Options` each pass and compares the bytes. `compare -s <id>` reports what compaction cost
  and what it kept: wall clock, the document's share of the middle's raw characters, and
  per-ledger retention (files, commands, error names, blocked calls) counted against the
  transcript. There is no A/B partner any more, so retention misses are reported and do **not**
  fail: they are the numbers `handoff_chars` has been waiting on. Both commands read the session,
  never write it, and spend no provider request. `eclipse context handoff` now plans its window
  through the same helper, so the two commands and the printer cannot drift apart.

- **One compaction, compute plus model. The model-written summary is gone.**
  `provider.context_summarize` no longer exists — key, code, schema field and wire field all
  removed — because keeping two descriptions of the same dropped middle meant two chances to
  disagree with the transcript, and the summary was both the slower and the less exact of the two.
  What remains is what shipped in practice: `compact::compile` builds the handoff
  deterministically (no provider call, `[#N]` rows that point at real messages), and the
  **judgement pass is now on by default** (`[context] judge`), so the default shape is
  *compute, then one bounded model call for the why*. `judge = false` still turns that call off
  for a run that must spend nothing. Memory schema is **v3** — `{version, handoff}` — and a v1/v2
  file still loads with its summary ignored and dropped on the next write; nothing half-reads.
- **Compaction is automatic *and* manual.** `/compress` (alias `/compact`, same command, in the
  REPL and the full-screen interface) drops the middle of the session now and keeps it dropped
  for the rest of the process, whatever the budget says: the head and the newest
  `protect_last_n` turns stay verbatim, the middle becomes the compiled handoff. It changes what
  is sent, never the transcript.
- **The judgement section is no longer the first thing a tight document drops,** and the readout
  no longer overstates itself: everything else in a handoff is re-derivable from the transcript,
  so the section goes last — and if it still does not fit, the status becomes
  `Rejected("the handoff had no room for the section")` and nothing is stored. The dashboard's
  `context_trimmed` event now reports `judgement`, `judgement_bullets` and `judgement_error`
  instead of `summarized` and `summary_error`.
- **The judgement pass: one bounded question about *why*, and a validator that keeps it honest.**
  `[context] judge` (on by default) adds one non-streamed call per dropped range to the
  auxiliary route, asking for at most eight bullets on the reasoning behind the dropped turns —
  the constraint that decided something, the option that was ruled out and why. It reads a
  7 000-character digest of those turns, redacted before the request leaves, never the transcript,
  and the answer is accepted only through `compact::clean_judgement`: bullets only, eight of them,
  300 characters each, exact repeats collapsed, a shingle count that catches a loop, and
  **grounding** — every path, port, number of three digits or more, dotted name, version, hex id
  and `ENV_NAME` must appear in the digest, so the pass can explain a decision but not invent one.
  Surviving bullets become `## Decisions & Rationale` inside the compiled handoff and are recorded
  as `Handoff::judgement { text, model, generated_at_ms }`. `judge_timeout_secs` (20) bounds the
  call; a timeout, an error, an ungrounded answer or nothing usable all leave the deterministic
  handoff exactly as it was, and `ContextTrimmed.judgement`
  (`Off`/`Used{bullets}`/`Rejected`/`Failed`) says which on stderr, in the dashboard's
  `context_trimmed` event and in `eclipse context show`. Off means no request at all.

- **The compiled handoff is stored with the session, and reused while it still covers the drop.**
  A long session recompiled the handoff on every request that dropped turns. A stored handoff is
  reused only when it was compiled for exactly the range being dropped and by the same
  `compact::VERSION`; a wider or narrower range, or another build's shape, is recompiled. A record
  this build cannot read (a newer schema) is refused rather than half-read. `eclipse sessions show`
  prints it with what it covers and, when the judgement pass wrote one, which route it came from.
- **The context bar's end is the model's window, and the compaction threshold is a mark on it.**
  The readout used the threshold as its denominator, so a 327K model was drawn as a 279K one: the
  bar read full while there was 40K of window left, and the last of the window was invisible.
  `UiEvent::Budget` now carries the window as well as the rail, `context_text` measures against
  the window (falling back to a configured `provider.context_budget_tokens` when nobody stated
  one, and to `-- · no budget` when nobody stated anything), and `status::bar_marked` draws the
  threshold as its own column — visible from an empty bar, `▓` fill once the prompt has reached
  it, no marker at all when `compact_at = 0`. The panel, `/status` and the readout now share one
  policy line: `budget 279K of 328K window · compacts at 85% · keeps last 20 turns verbatim`.
- **The context budget follows the model, not the process.** Switching to a model with a
  different window (or a different route) left the readout showing the window the process
  started with — 328K stayed on screen after moving to a model that serves 131K, and the other
  way round. A successful switch now asks the endpoint again (`Agent::advertised_context_window`)
  and the readout adopts the answer; a configured `context_budget_tokens` still wins, and a
  failed probe leaves the budget alone rather than inventing one.
- **`/model` says it is waiting.** The endpoint's model list is a request, not a keystroke: the
  readout shows `· listing models` while it is out, and Enter during that window says "still
  asking the endpoint which models it serves…" instead of doing nothing silently.

- **The advertised context window is read for the configured model, not the first row.** A
  multi-model endpoint (llama-swap namespaces ids as `provider/model`) was reporting whichever
  model the server listed first — the status line showed 131K while the configured model
  serves 327K. `advertised_context_window` now takes the model id, tries `/props` and
  `/props?model=<id>`, then matches `/models` rows by id (exact, then on the last path
  segment); a multi-row list with no match yields "no budget" rather than someone else's
  number, and only a single-row list is used unconditionally — with one candidate it cannot be
  the wrong model. Verified against the live endpoint.

- **`eclipse --profile <name> setup` writes that profile's overlay.** The wizard used to always
  write the main config; a named profile now gets its own `profiles/<name>/config.toml` and the
  base config is left untouched. New overlays start from a minimal starter
  (`config::STARTER_PROFILE_CONFIG`) rather than the whole annotated config, because a profile
  that restates every default pins it. The defaults offered are the merged ones, the dashboard
  question is skipped (it reads the base config), and an integration test covers overlay +
  base-untouched + `--profile work run`.

### Added

- **Reasoning and tool-argument deltas.** `AgentEvent` now carries `ReasoningDelta` and
  `ToolCallDelta { index, json }` alongside `Delta`, threaded through the provider, the router
  and the CLI/TUI/dashboard. Reasoning-capable backends stream `reasoning_content`; the TUI
  renders it as a dim `💭` block, the dashboard emits an `reasoning` SSE event, and the
  REPL ignores it. `Message` keeps `reasoning_content` end to end (skipped when empty, and
  only sent back to the server when the profile says it wants it) and now also records
  `finish_reason` from the wire, skipped on serialize so history never echoes a guess.
- **Tracing spans.** `invoke_agent` (one run), `chat` (one request: model, route, finish
  reason, tokens, cache hits, latency) and `execute_tool` (name, id, outcome, duration), with
  OpenTelemetry GenAI-style attribute names. Content is off by default; `[agent]
  trace_content = true` opts in (500-char caps). `RUST_LOG` drives the CLI's subscriber.
- **A cassette module, wired into `eclipse run`.** `cassette.rs` — `RecordingProvider` wraps
  any provider and records every request and reply; `ReplayProvider` answers from the
  recording and fails at the first divergence naming the turn. `eclipse run --cassette <name>`
  records to `<state>/cassettes/<name>.json` (saved on a completed run only); `eclipse run
  --replay-cassette <name>` replays instead of the network, with the cassette loaded at build
  time. Covers provider traffic only; the aux and delegate provider paths are not covered.
- **The dashboard renders reasoning, and a call being composed.** The `reasoning` and
  `tool_call_delta` events were emitted into a page with no handler for either, so thinking was
  invisible and a `write_file` appeared only once its arguments were complete. Reasoning now
  lands in its own dim `💭` block (closed by the next block, the same rule the TUI uses), the
  arguments of a call still being composed fill a block that becomes the real call instead of
  duplicating it, and reloading a session shows the reasoning it stored (`reasoning_content`).
- **A recorded run replays with no server running — proven at the CLI.** `a_recorded_run_replays
  _with_no_server_running`: a stub that speaks llama.cpp's streaming shape (a reasoning
  fragment, a text fragment, `finish_reason` + `usage`, `[DONE]`) records a cassette, is then
  stopped, and the replay points at the same dead port. The only way the second run prints the
  reply is from the cassette, and it must print byte-identical output.

- **Scheduled prompts: `eclipse cron`.** `add`, `list`, `run`, `logs`, `remove`, and a systemd
  user timer (`install-timer`, or `install.sh --with-timer`) that ticks once a minute. Schedules
  are local time — `every 30m`, `hourly`, `daily 07:30`, `weekly mon 09:00` — kept in
  `cron/jobs.toml`, a file you can edit by hand; the commands append and cut single blocks, so
  comments and formatting survive. Each run is a fresh session, logged to
  `cron/runs/<job>/<timestamp>.md`, optionally delivered to a file. A lock keeps two ticks from
  overlapping and is taken over after thirty minutes, so a killed run cannot wedge the schedule.
- **The `cronjob_manage` tool** (policy `ask`): the agent can list, add, remove, pause and resume
  jobs through the same file. It cannot run one — running a job starts another agent on a
  timer's authority, which belongs to the tick, where there is a lock and a log.

### Changed

- **A `[#N]` in a handoff can be read.** The new `session_search` tool follows a ref — the row
  it names plus a window either side — searches the archive for words with a ref on every match,
  or reads the newest rows. It defaults to the session the run is already writing to, so a ref
  needs nothing typed. `allow`: it reads the agent's own archive and writes nothing. The handoff
  marker now names the parameter the tool actually has (`session=`, not `session_id=`).

- **The dropped middle is compiled, not paraphrased.** Where a shortened request used to say
  "[trimmed N older turns]" — or carry a model-written summary — it now carries a deterministic
  handoff: the original request, the user's constraints quoted verbatim, blocked calls, fixes,
  error names, files touched with the verb they got, commands with their outcomes (failures
  reserve their place before recency), open threads, and a session log citing `[#N]` row numbers.
  Nothing is summarised, so nothing can be invented, and the same transcript twice produces the
  same bytes. It costs no provider request and no tokens to build. Bounded by
  `[context] handoff_chars` (6000) and never more than a quarter of the request's own rail;
  `eclipse context handoff -s <id>` prints what it would inject (`--chars`, `--json`). A failed
  or disabled summary now falls back to this instead of a bare note.

- **A long request is compacted at 85% of the model's own window, and the readout says so.**
  `[context]` is new: `compact_at` (default `0.85`, `0` turns it off), `protect_last_n`
  (default 20 turns kept verbatim at the tail) and `window_tokens` (a window to assume when the
  server will not say; `0` assumes nothing). The window is what the endpoint advertises —
  probed at startup and again after a `/model` switch — so the rail follows the model instead
  of being a config number nobody remembers to update. An explicit
  `provider.context_budget_tokens` still wins, a window nobody stated is never guessed, and the
  probe is skipped when it could not change anything. The readout reads
  `budget 279K of 328K window`, because a rail mistaken for the model's capacity is how people
  conclude their model shrank. `eclipse context show` prints the policy, plus — with `-s <id>`
  — exactly which turns the next request would keep and drop.

- **A request over the budget now loses its *middle*, not its oldest turns.** The first turn
  stays verbatim — it is the goal, and a summary of a goal is a guess — and the newest
  `protect_last_n` turns stay verbatim, because that is the live state. What does not fit is
  dropped from between them and named in the system prompt, and what replaces it — the compiled
  handoff, with the judgement pass's bullets on top — covers that middle rather than the prefix. The tail has
  priority; the ask is reserved first only when it costs no more than half the budget, so a huge
  pasted first prompt cannot starve the live state. `protect_last_n` is settable through
  `Agent::with_protect_last_n` (default 20); the config key and the threshold that make a
  default run use any of this land with the rest of M22.

- **`fallback` is the whole chain, and a `[provider]` endpoint left out of it is now refused.**
  `[provider]` with a `base_url` and `fallback = ["local"]` used to run `local` and never touch
  the endpoint written in `[provider]`. It now fails to load and says both ways out: name
  `"default"` first in `fallback`, or move those keys into a route.

## [0.1.0] - 2026-11-28

The first release. One directory, one binary, and an agent loop that runs against a local
or hosted OpenAI-compatible server. Alpha: minor versions may break things.

### Added

- Agent loop against any OpenAI-compatible chat-completions endpoint, with tool calling and
  a configurable iteration cap.
- Tools: `read_file`, `write_file`, `list_dir`, `shell`, `fetch`, each with a
  `deny`/`ask`/`allow` policy; workspace-confined paths; SSRF-checked `fetch` with
  HTML-to-text; shell timeout, output cap and process-group kill.
- Sessions as plain JSONL under the state directory: list, show, delete, rename, export,
  retention (`sessions prune`, opt-in `auto_prune`), one-run-per-session advisory lock.
- Token-level streaming to the CLI and to the dashboard (`delta` events).
- Cancellation: Ctrl-C in the CLI, a Stop button and `POST /api/runs/<id>/cancel` in the
  dashboard; the run stops at its next boundary and the prompt is kept.
- Context-window trimming with an optional summarising pass, and per-session memory of
  dropped turns.
- Retries with exponential backoff for provider 429/5xx, honouring `Retry-After`.
- CLI: `run`, REPL with history, `config init|show|path`, `sessions`, `plugins`, `profiles`.
- `eclipse-web`: loopback dashboard with token login, session list, streaming chat,
  interactive approvals, profiles.
- **Plugins**: a directory with `plugin.toml` adds tools (JSON Schema + command), prompt
  fragments, provider wire profiles and `before_tool`/`after_tool` hooks. Allowlisted, run
  as separate processes with a reduced environment, `override = true` required to replace a
  built-in. Examples in `examples/plugins/`.
- **Profiles**: `--profile` / `ECLIPSE_PROFILE` selects a config overlay plus its own
  sessions, history and plugins; the `default` profile keeps the plain state directory.
- **Provider wire profiles**: `openai` and `llamacpp` built in, pluggable and overridable by
  name, plus `provider.max_tokens`.
- `install.sh`: build, install, uninstall (with `--purge`), `--dry-run`.
- Documentation: `docs/USER.md` (operator guide), `docs/TECHNICAL.md` (architecture, security
  model, limitations, test map), `docs/TODO.md` (plan and handoff).
- CI on GitHub Actions: `fmt`, `clippy -D warnings`, build and test with `--locked`.

- **`/model` asks which provider first, when there is more than one.** With a route chain
  configured, `/model` opens a picker of the routes — each with the endpoint it points at — and
  the model list that follows belongs to the endpoint you chose. Choosing a model sets the route
  too, so a model name one server happens to share with another cannot land in the wrong place.
  The choice is for the session; the model chosen for the old route is dropped with it. One
  provider behaves exactly as before: a menu with one row is a question with one answer.
- **`execute_code`, and a bridge that lets a program call tools.** `execute_code` runs a short
  program the model writes for one job — `sh`, `bash` or `python` by name — from a temporary file
  in the scripts directory, in the **workspace**, deleted afterwards. Same limits as `script`:
  one timeout, a process-group kill, capped output. The new part is what a program can *reach*:
  every process Eclipse starts gets `ECLIPSE_TOOL_SOCKET`, and `eclipse tool patch '{"path": …}'`
  speaks to it, so a hundred edits can be a shell loop rather than a hundred round trips that
  each re-send the conversation. A call through the bridge is a call — same policy, same
  `[tools] disabled`, same hooks, same approval prompt, same output cap — because it is dispatched
  through `dispatch_scoped` like any other; the bridge is a transport, not a privilege. `script`
  gets the same bridge, and the child's `PATH` now carries the directory of the `eclipse` that
  started it, so `eclipse tool` means *this* eclipse even when it was started from `target/debug`.

- **Deferred tools: `tool_search`, `tool_describe`, `tool_call`.** `[tools] deferred` keeps a
  tool registered and callable but out of the request, so its description costs nothing on a turn
  the model does not use it — the difference between four tools and a plugin's forty. The model
  finds a deferred tool with `tool_search` (keyword, ranked; a query in its own words still finds
  the tool whose description matches *some* of them), reads its arguments with `tool_describe`,
  and runs it with `tool_call`. `tool_call` is a router and not a way around anything: it
  dispatches through the same funnel as a direct call — `[tools] disabled`, policy, plugin hooks,
  the approval prompt, the output cap — which is why all three default to `allow`; the thing
  being approved is the tool on the other side. The three are registered only when something is
  actually deferred, `"*"` defers everything, a trailing `*` is a prefix, and a pattern that
  matches nothing is reported rather than silently doing nothing. `eclipse tools list` shows a
  deferred tool as `deferred` in its `OFFERED` column.

- **`patch`: an edit, not a rewrite.** New built-in tool (`patch = "ask"` in `[tools]`). It takes
  `old_string` and `new_string` and replaces exactly that text, so changing one line of a
  two-hundred-line file no longer means re-emitting the whole file — no wasted output, and no
  way to silently drop an untouched line. The old text must occur exactly once, or the call fails
  and names the lines it found; `replace_all` is the only way to mean several. Nothing is written
  when nothing matches, so there is never a half-applied edit. When the text is not found
  verbatim it is looked for line by line ignoring indentation and trailing spaces — a model
  re-indenting a block it quoted is the commonest near miss — and the result says the match was
  relaxed. The result is a small unified diff of the lines that changed. `skill_manage patch` now
  uses the same matcher and the same temp-and-rename write, so two tools that edit text cannot
  drift into forgiving different things.

- **The logo, in the terminal.** The full-screen interface now opens on the actual Eclipse mark
  beside the wordmark: black disc, white-hot corona, amber bloom, drawn as truecolor half-blocks
  by `crates/eclipse-cli/src/tui/logo.rs` from the same geometry as `assets/logo/build_logo.py`
  — no image protocol, nothing a terminal has to support beyond the truecolor the palette
  already assumed. The wordmark itself is now a warm-white-to-amber gradient instead of one flat
  colour. The pane has three shapes by width: mark plus stacked name and facts from about 70
  columns, name and facts alone below that, and the name spelled out below that, so nothing
  wraps. The mark's numbers are the master's proportions apart from the ring, which is drawn
  about five times too thick because 9 units of 512 is a third of a subpixel at 32 across — the
  same compromise `optics()` makes for the small rasters.

- **Slash-command completion, from one command table (M19).** `crates/eclipse-cli/src/commands.rs`
  now holds every slash command once — name, aliases, argument hint, help line, and which
  interface has it — and the plain REPL, the full-screen interface, `/help` and completion all
  read it. They had drifted: the REPL's `/help` named four commands and the interface's seven.
  In the **plain REPL**, Tab completes a command while the word is being typed (`/ne` → `/new`)
  and lists the candidates when several match; Tab in ordinary text is unchanged (it still
  inserts nothing). In the **full-screen interface**, typing `/` opens a menu above the line:
  `↑↓` (`k` `j`, `⇧Tab`) move, Tab fills the highlighted command in, Enter runs it, `esc` closes
  it, and a typed letter narrows it; Tab on `/s` fills a unique match or opens the menu on
  several. A paste never opens it, and it does not open over an approval or the session list.
  `/clear`, `/resume` (`/sessions`) and `/model` remain full-screen only; the plain REPL now says
  so instead of "unknown command". Tests prove each front end handles every command the table
  gives it and nothing the table does not list. Not done: completing arguments (`/model <name>`).
  No new dependencies.

- **Loop hooks are reachable, and `redact-secrets` ships (M9b).** A `[hooks]` section names the
  in-process hooks and their run order: `order = ["redact-secrets"]`, with
  `[hooks.redact-secrets] allow = [...]` for literal strings that must never be redacted.
  **The hook is on by default** (an absent `[hooks]` means that order); `order = []` turns it off.
  A secret in a tool result is the failure worth preventing; the cost is that a fixture key in a
  file you read gets mangled, which is visible because the hook says so and which `allow`
  exempts. It runs at `on_outcome` and replaces matches in tool results with labels
  (`[redacted:api-key]`, `github-token`, `aws-key-id`, `slack-token`, `google-key`,
  `private-key`, `bearer-token`, `jwt`, `password`, and `<keyword>` for `API_TOKEN=…`-style
  assignments) before the model reads them and before the transcript is stored, so the secret is
  not in SQLite either. The scanner is hand-written, no new dependency. It says so once per run
  on stderr (a note in the TUI; once per process in the dashboard). **Not covered, and said
  plainly in the docs:** your own prompt and the model's own tool arguments are not scanned.
  Loading refuses an unknown hook name (listing the real ones), a `[hooks.<name>]` table for a
  hook that is not in `order` (configured but would never run), an unknown key, and a bad
  `allow`, each naming the file. `config init` writes the block, `config show` prints the
  effective order and the point each hook is wired at. `hooks::from_config` is the one place a
  config becomes hooks, so `run`, the REPL, the TUI and the dashboard share them.

- **Upgrading a source install (M18).** `install.sh` now records `<state>/install.json` (channel,
  prefix, the checkout it was built from, its commit or `null`, the time, the build profile) and
  `--uninstall` removes it. `eclipse upgrade` fetches the recorded checkout, lists what is new
  (count plus the first 20), refuses a dirty tree naming the files, refuses to run while a
  session is held by a live run, then `git pull --ff-only` and rebuilds and reinstalls through
  `install.sh --upgrade` (a new flag: build, replace the binaries, rewrite the marker, touch no
  config). `--dry-run` prints every command and runs none that changes anything; `--check` exits
  0 current / 1 behind (listing the commits) / 2 error, and prints one line when current. Config
  and sessions are never touched. Release-channel installs are refused with the reason: tagged
  releases do not exist yet.
- **The update notice.** `[update] check = "daily" | "weekly" | "off"` (default `daily`) and an
  optional `[update] remote`. At most once per period, one unauthenticated 2 s `GET` for the
  latest commit of the public repository; the answer is cached in `<state>/update.json`, a
  failure is silent, and the notice is one line, printed once per commit, saying how to upgrade.
  It is the only request the tool makes that is not a model call or yours, and `check = "off"`
  stops it. The request goes through the new `eclipse_core::http::get`, which `fetch` now uses
  too, so there is one place that talks to the network.

- **Model routes (M12, slice 1).** `[[provider.route]]` entries are full provider settings with
  a name, `[provider]` is the route `default`, and `[provider] fallback = [...]` orders them.
  `--route` / `ECLIPSE_ROUTE` pin one; unknown names, duplicates, empty names, routes without
  `base_url`/`model`, and empty or unknown `fallback` entries are refused at load, naming the
  route or key.
- **Fallback.** A `Router` provider tries the chain in order, one attempt per route, and hops
  only on a transient failure (no answer, timeout, 408/429/5xx, a stream cut before any text).
  A wrong key or a 400 fails the run and names the route. After text has been shown, a failure
  does not hop. `eclipse run` prints `route: local → big (timeout)` when it hopped, and says
  nothing otherwise; `/status`, the panel, `config show` and `models` are route-aware, and
  `run --route NAME` / `ECLIPSE_ROUTE` pin a run with no fallback.
- **Auxiliary route (M12, slice 2).** `[provider] aux = "cheap"` names the route that writes the
  summary of trimmed turns, so the model you talk to is not spent on housekeeping. Unset keeps
  today's behaviour (the route the run is on) and prints nothing new; an unknown name is refused
  at load, listing the routes that exist, and `aux` inside a `[[provider.route]]` is refused. The
  request is one call with no tools, no session and no approval, and never in the transcript. A
  dead aux route is not walked as a chain: the summary falls back to the plain trim note, as
  before. `eclipse config show` prints `# aux:` and the role table (`summary → cheap`, or
  `summary → default (no aux route set)`); `/status` and the startup panel name the aux route
  when one is set. Only roles with a consumer have a row: no `title` (nothing generates session
  titles), and `delegate` is the second role (below).
- **Subagents: the `delegate` tool (M12, slice 3 — closes M12).** `delegate { prompt, route?,
  system?, max_iterations? }` hands a bounded job to a child agent and returns its final answer as
  the tool result, followed by the child's own usage (`child usage: N prompt / M completion
  tokens, K iterations`). A child is a real `Agent` with its own provider, session, preamble and
  budget (6 iterations by default, 20 at most), and the parent's tools minus `delegate`: one level
  only, and at most four children per run, the fifth being refused with a reason the model reads.
  `[tools] delegate = "ask"` by default; the approval line names the route, the prompt's first
  line and the budget. `[provider] delegate = "big"` is where a child goes when the call does not
  say; unset means the route the run is on. An unknown route is a tool error listing the routes;
  a child that fails is a tool result, not a failed run. Nothing of the child lands in the
  parent's transcript.
- **Saying so.** `config show` prints `# delegate:` and a `delegate → big` row; `/status` and the
  panel show a `roles` row (previously `aux`); a run that delegated prints `delegated: N
  subagent(s) (routes) — child usage: …` beside its own usage, never merged into it.
- **Child sessions are visible.** A session a child ran in carries an origin
  (`subagent:<parent>:<route>`); `sessions list`, the interface picker and the dashboard list mark
  it `[subagent of <parent> · <route>]`, and `--continue` never picks one.
- **Skills (`SKILL.md`).** A directory with a `SKILL.md` is a skill; the format is Hermes's,
  and a real Hermes skill loads unmodified (nested `metadata` blocks are tolerated and
  ignored). Discovered under `<config dir>/skills/`, the profile's `skills/`,
  `<workspace>/.eclipse/skills/` and each loaded plugin's `skills/`; a later one shadows an
  earlier one by name, and the report says which path won. The frontmatter parser is written
  by hand, because there is no YAML crate and the build is offline.
- **A skills index in the system prompt**, after `MEMORY.md`: name, description and a note when
  the skill `requires` tools. `[skills] index_budget_chars` (default 4000) caps it; what does
  not fit is dropped with a note that names it.
- **Broken skills are reported, not ignored**: a missing `name`, an unterminated fence, an
  empty body, invalid UTF-8, a `SKILL.md` that is a directory, or a `SKILL.md` larger than
  256 KB shows up marked broken with the reason, and stays out of the prompt.
- **`skill_view`** (`allow`) loads a skill's body, or a linked file under `references/`,
  `scripts/` or `templates/`; `../`, absolute paths and symlinks that leave the skill's
  directory are refused, and so is a linked file over 256 KB rather than read into the
  conversation. **`skill_manage`** (`ask`) creates a skill (never over an existing
  one), patches `SKILL.md` or a supporting file, and writes supporting files. An argument of
  the wrong type is an error, never a silent default.
- **`eclipse skills list [--json]`, `eclipse skills view <name>` and `eclipse skills
  validate`** (exits non-zero and names every broken skill).
- The opening pane gains a `skills` group, by source.
- **`shell` takes an optional `cwd`**, accepted only inside the workspace or inside a
  discovered skill's directory, so a skill's `bash scripts/backup.sh` runs as it was written.
  This was the stand-in for the `script` tool, which now runs the scripts the agent writes.

- **Scripts: workflows the agent writes.** `<config dir>/scripts/` (or the profile's
  `scripts/`) is a directory the agent is meant to write into. The new **`script`** tool
  (`ask` by default, `[tools] script`) lists what is there with each file's first comment line
  (`{"list": true}`, answered without a prompt), or runs one by name with arguments, from that
  directory, with the limits `shell` has: `shell_timeout_secs` with a process-group kill, and
  `max_output_bytes`. An empty name, `/`, `\` or `..`, an absolute path, a missing file, a
  non-regular file, a file that is not executable (the reason says `chmod +x`) and a symlink
  that leads out of the directory are each refused with a reason. `list` combined with `name`
  or `args` is refused rather than guessed at.
- **`shell` finds scripts as commands.** The scripts directory is first on its `PATH` and in
  `ECLIPSE_SCRIPTS_DIR`, and is accepted as a `cwd`. With `shell_allowlist` set only the
  variable is given, so a script cannot stand in for an allowed program. Plugin tool and hook
  processes get `ECLIPSE_SCRIPTS_DIR` too.
- **`write_file` may write inside the scripts directory** as well as the workspace, and
  refuses anything else with a message naming both. It does not set the executable bit; the
  agent runs `chmod +x` through `shell`.
- **`eclipse scripts list [--json] | run <name> [args...] | cat <name>`.** `run` gives the
  script this terminal's stdio and exits with its exit code (`126` when it is refused).
  `script` appears in `eclipse tools list` and `eclipse tools schema`, its description
  naming the scripts that existed when the registry was built.
- `Tool::needs_approval`, so one tool can have a form that runs nothing (`script`'s listing)
  beside one that does, without a second tool.

- **Pick up where you left off.** `eclipse -c` reopens the most recently used session for the
  profile, and `-c run "…"` continues it for a single prompt. In the interface, `/resume` lists
  the recent sessions (age, size, id) with arrow keys and switches without a restart; `/new`
  starts a fresh one. `sessions show <id> --last N` is the look before the switch.
- **A resumed session shows its history** — earlier turns, with each tool call paired with the
  result it returned, rebuilt from the database rather than replayed.
- **A session cut off mid-tool-call says so.** The unanswered call is marked
  `no result: the run was interrupted before this call returned` instead of spinning, and opening
  the session warns that continuing will answer it with the placeholder the model then sees.

- **`./verify.sh` is the definition of green.** Format, `clippy -D warnings`, build, then the
  whole suite, `--locked`, in the order CI runs them — because CI now runs this script rather
  than repeating the four commands. `CARGO_NET_OFFLINE=1 ./verify.sh` does the same without
  touching the network.

- **An opening pane.** The interface opens on a drawn wordmark with what the agent actually
  is: version, model, endpoint, workspace, and every tool offered, grouped by source. It is a
  transcript block, so it scrolls away with the conversation, and it drops the picture rather
  than wrapping it on a narrow terminal.

- **Approvals are a menu, not a `y/N` prompt.** At a terminal an `ask` tool raises an
  arrow-key menu — allow once, allow this tool for the session, deny — with the cursor resting
  on deny. Through a pipe the prompt is `[y/s/N]`, so scripts keep working. "For this session"
  is remembered in memory for the rest of the interface session, per tool, and never writes to
  the configuration.
- **Choose a model at runtime.** `eclipse models` lists what the endpoint reports and marks the
  configured one; `--model NAME` uses another for one run, and `/model` (`/model`, `/model 2`,
  `/model NAME`) does the same inside the CLI or the interface for the rest of the session. The
  configuration is not touched, and a name the server will not take fails at the switch rather
  than mid-turn.

- **Tools you can inspect.** Every tool the model is offered — built-in or from a plugin — is
  one description: `eclipse tools list` prints policy, provenance (`builtin`,
  `plugin:<name>`) and whether the model is offered it, `--json` prints the same facts, and
  `eclipse tools schema` emits one JSON Schema (draft 2020-12, `$id: urn:eclipse:tools`)
  document describing every tool call the configuration allows, for an external client to
  validate arguments against.
- **`[tools] disabled = ["shell"]`** removes tools outright: not offered to the model, and a
  call that names one is refused with a message saying why. Stronger than `deny`, and it
  applies to plugin tools too. A name that matches nothing is reported with the real names.

- **Context files, layered onto the system prompt.** `AGENT.md` (the config directory, plus
  every one from the workspace up to its repository root), `USER.md` and `MEMORY.md` are read
  per run and injected in a documented order, each labelled `## <file> (<path>)` so a bad rule
  is traceable to the file that carried it. A project `AGENT.md` changes behaviour on a live
  run without a restart. `eclipse context show` prints every layer with its path and character
  count, plus the prompt it produces.
- **`MEMORY.md`, and the `memory` tool that writes it.** Entries are `§`-separated free text;
  the tool takes `add` / `patch` / `remove` / `list`, refuses past `user.memory_budget_chars`
  (default 3000) by handing back the current entries instead of overwriting, and every change
  is reported in the transcript. Writes take an advisory `flock` and replace the file
  atomically, so a CLI and a dashboard cannot interleave or leave half a file.
- `eclipse memory list | edit | prune` to read, edit and shrink the file by hand; `prune`
  drops the oldest entries until it fits.
- Budgets that never truncate silently, and never overshoot: `agent.context_file_max_chars`
  (default 6000, head and tail kept with a `[… truncated: N chars …]` marker counted inside the
  cap), `agent.context_files_budget_chars` (default 12000; past it files are dropped
  broadest-first, and the last survivor is clipped rather than lost), and `[user]` for the file
  names.

- **A provider failure you can act on.** `Error::Provider` now carries a `ProviderFailure`
  instead of a formatted string: `kind()`, `is_retryable()`, `status()`, `body()`,
  `request_id()`, `retry_after_secs()` and `hint()`, over `Transport`, `Unauthorized`,
  `InvalidRequest`, `Http`, `Truncated` and `Response`. Status, the server's own body and the
  request id (under any of the four header names servers use) are kept rather than flattened.
  Where the answer says enough, a hint names what to change — a 400 that mentions `top_p`
  tells you to remove `provider.top_p` and names the model it was sent to.
- **A retry policy instead of an inline status check.** 408/429/5xx, plus every failure that
  never got an answer (refused, reset, timeout) — a connection reset now retries and can
  succeed where it used to kill the run. A wrong key or a rejected option is never retried.
  A final failure says how many attempts were spent.
- **A cut stream is retried once**, and only when nothing has been shown yet: replaying text
  the reader has already seen is worse than failing. One retry rather than `max_retries`,
  because each attempt is a whole model call. A connection that drops after the headers is
  the same failure.
- `[provider]` typed options: `top_p`, `seed`, `stop`, `reasoning_effort`,
  `parallel_tool_calls` and `tool_choice` (`auto` / `none` / `required` / a bare tool name),
  each sent only when set; `extra_body` stays the escape hatch for everything else. An
  out-of-range `top_p` is a config error naming the key.

- **`eclipse setup`, and a first run that does not need an editor.** A fresh install used to
  be: `config init` writes a config with `base_url = ""`, `eclipse` refuses to start, edit the
  TOML by hand, try again. `setup` now asks for the model server URL, the API key, the model
  (offering the server's own `GET /models` list when it answers), the wire profile, a tool
  permission preset (standard / read-only / trusting) and whether to set up the dashboard —
  then writes them and says what it wrote. Bare `eclipse` with no provider configured offers
  the same wizard and falls straight through into the interface.
- `config::toml_set_string` (and friends): edit one key inside one section of a TOML file
  without touching comments, ordering or any other line, which is how a re-run of `setup`
  changes one answer and keeps the rest.
- `provider::list_models(base_url, key, timeout)` — the model list the wizard offers, and the
  reachability check behind "the server answers".
- Secrets from the wizard go to `.env` (`0600`) as `ECLIPSE_API_KEY`; the config carries only
  `api_key_env`, so it stays safe to paste into a bug report. The key is never printed back.
- The edited config is parsed and read back *before* it replaces the file, and a run with no
  input (Ctrl-D, or a script that runs out of answers) writes nothing at all.

- **A per-run turn budget.** `RunOptions { max_iterations }` with `Agent::run_with` /
  `run_cancellable_with`, `Agent::with_max_iterations`, `eclipse run --max-iterations N`, and
  an optional `max_iterations` in the dashboard's `POST /api/chat` body. The number that will
  actually apply is reported in the startup panel, in `/status` and in the `session` SSE
  event, and `Error::MaxIterations` names it rather than the config's.
- **Concurrent tool calls.** `[tools] concurrency` (default `1`, `0` read as `1`) runs up to
  N of one turn's calls at once through a semaphore. Results are still committed in the order
  the model emitted them, and approvals are still asked one at a time, in that order.
- `call_id` in the `before_tool` / `after_tool` plugin payload, so a hook can tell
  interleaved concurrent calls apart (`null` when the caller is not the loop).
- **A hook surface for the loop** (`eclipse-core/src/hooks.rs`): six intervention points —
  run start, the turn's request, the model's answer, a tool about to run, a tool's result, and
  the settled run — as one in-process `LoopHook` trait with an action enum per point, so a
  hook that only observes implements one method and changes nothing. An agent with no hooks
  behaves exactly as before.
- `RequestPatch` per turn: preamble, temperature, max_tokens, `tool_choice`, an active-tools
  allow-list and arbitrary provider params. Not sticky by design — the event fires every turn —
  and two allow-lists intersect rather than union, so a later hook cannot re-enable what an
  earlier one forbade.
- A turn can be repeated or retried with feedback (`RetryWithFeedback`), and a discarded answer
  is never stored, so a retried session reads as if the retry were the first attempt.
- A tool result can be rewritten before the model reads it — redaction and repair are the same
  mechanism.
- Stops are their own error (`Error::Stopped(reason)`), not cancellations: nobody pressed
  anything, and a caller that retries a cancelled run should not retry a stop.
- `[agent] max_consecutive_malformed_tool_calls` (default off) fails a run whose model keeps
  emitting calls that cannot be used at all, instead of spinning to the iteration cap.
- `ChatProvider::chat_stream_patched` applies a patch to the request body; a provider that
  cannot express one refuses it rather than silently dropping it.

- **`eclipse tools list` / `eclipse tools list --json` / `eclipse tools schema`.** Every
  registered tool with its policy, where it came from (`builtin`, `plugin:<name>`) and whether
  the model is offered it; and one JSON Schema (draft 2020-12, `$id: urn:eclipse:tools`)
  document describing every tool call the configuration allows, for an external client to
  validate arguments against.
- **`[tools] disabled = ["shell"]`** removes tools outright — not offered, and a call that
  names one is refused with a message saying why. Stronger than `deny`, and it applies to
  plugin tools. A name that matches nothing is reported with the list of real names.

- **`.env` for secrets, `${VAR}` in the config.** `config init` now writes a `.env` beside
  the config (`0600`) holding a generated dashboard token, and the config refers to it as
  `auth_token = "${ECLIPSE_WEB_AUTH_TOKEN}"`; `provider.api_key = "${OPENAI_API_KEY}"` works
  the same way. Precedence is environment > profile `.env` > shared `.env` > `config.toml` >
  defaults, resolved through one lookup so interpolation and overrides cannot disagree.
- `${VAR:-fallback}` takes the fallback when a variable is unset *or empty*; `$$` is a
  literal `$`; a lone `$` is left alone. An unset variable is an error naming the file and
  the key rather than an empty value that fails much later.
- Substitution happens on parsed TOML, so a comment mentioning `${HOME}` is documentation
  rather than a reference.
- `config show` prints which `.env` files were read, and redacts by key name (`token`,
  `secret`, `password`, `api_key`, `*_key`) instead of a hard-coded field list — a new
  `api_token` setting is covered the day it is added. `_env` keys hold variable names, not
  values, and stay readable.
- `.env` parsing: comments at line start or after whitespace, optional `export`, single
  quotes literal, double quotes honouring `\"` and `\\`, BOM and CRLF tolerated, invalid
  UTF-8 refused with the path, and no interpolation or command substitution inside the file.

- `[cli]`: `color`, `markdown`, `approval` (`"ask"`/`"auto"`) and `history_size`. `approval =
  "auto"` is the `--yes` flag written down; both reach the runtime through one function, so a
  setting and a flag cannot disagree. `color`/`markdown` default to *deciding from the
  stream*: colour on a terminal, markdown only where colour is, so piped output keeps the
  `**` and `` ` `` you wrote instead of silently dropping them.
- `[web]`: `session_ttl_hours` (one number behind both the cookie's lifetime and the
  server-side expiry; `0` means the default) and `default_profile` (which profile the
  dashboard serves when none is named, resolved by reloading so a `--profile` run and the
  dashboard see identical config).
- With an `ask` policy and no terminal to prompt on, a tool call is refused rather than
  allowed: a script gets a refusal, not a silent yes.

- **A full-screen interface.** `eclipse` on a terminal now opens a TUI (ratatui) instead of
  printing a banner above a readline prompt: a scrolling transcript that follows the tail
  until you scroll up, a composer that stays responsive while a reply streams (the run is a
  task, the terminal is a blocking loop on its own thread), tool calls with their arguments
  and output as they happen, approvals in a modal instead of a `[y/N]` on stderr, and the
  readout pinned to the bottom. Keys: `esc` stops the run, `⇧↑`/`PageUp` scroll, `⌃L` clears,
  `⌃D` quits. `--plain`, a pipe, or CI still gets the line-based REPL.
- **The CLI now shows its work.** A startup panel (model, endpoint, stream, profile, every
  tool, each plugin with what it contributes, context budget, workspace, session, and any
  plugin that failed to load) and a readout line under the prompt: context used against the
  budget with a bar and percentage, time to first token, wall time, decode tokens/s, prompt
  tokens served from the server's KV cache with its share, session totals, uptime and
  workspace. `/status` prints the full breakdown, including prefill vs decode and the
  session's cache ratio.
- Usage and timing parsing (`usage.rs`): OpenAI `usage` and its cached-token details, plus
  llama.cpp `timings`, where `prompt_n` is combined with `cache_n` because `prompt_n`
  excludes the cached prefix. New `AgentEvent::TurnStats`, one per provider request, carried
  to the dashboard as an SSE `stats` event. Nothing is estimated: an unreported field is
  `--`, and latency/time-to-first-token are always measured locally.
- Logo in `assets/logo/`: hand-authored SVG masters for dark and light surfaces, an
  optically tuned raster set (32–1024 px), a multi-size `.ico`, and `build_logo.py` which
  regenerates the rasters from the same geometry (`--check` fails if they drift). Marked up
  at the top of the README.

### Changed

- **One directory: `~/.eclipse`.** Config lived in `~/.config/eclipse`, sessions and
  `install.json` in `~/.local/state/eclipse`, the binaries wherever `--prefix` pointed, and the
  workspace was not recorded anywhere at all — four places to look for one program. Everything is
  now under `$ECLIPSE_HOME` (default `~/.eclipse`): `bin/`, `config.toml`, `.env`, `memory/`
  (`AGENT.md`, `USER.md`, `MEMORY.md`), `skills/`, `plugins/`, `profiles/<name>/`, `workspace/`
  and `state/` (sessions, history, the install marker). XDG variables are no longer consulted,
  deliberately: two roots for one agent is the thing this fixes. `install.sh` installs into
  `<root>/bin` and symlinks `~/.local/bin/eclipse` there, so PATH keeps working. An existing
  install is moved on the first command after upgrading, printing exactly what moved;
  `eclipse migrate --dry-run` previews it, nothing is overwritten, and anything the layout does
  not know about is left where it is and named.

- **A `--route` pin now moves the aux and delegate routes too.** `--route` / `ECLIPSE_ROUTE` is
  what you say when a run's text must not leave one server, so the summary route and the
  subagent route follow the pin even when `[provider] aux` or `delegate` name another: a role
  route that ignored the pin would be the leak the pin exists to prevent. `config show`,
  `/status` and the panel print `summary → local (pinned)` instead of the overruled key, and a
  `delegate` call that names another route is refused with that reason rather than obeyed.

- `eclipse context show` prints chars and bytes for every layer, the skills index, and the
  notes about what was dropped.
- `Context::for_config` takes the loaded plugins, because plugins can ship skills.
- `ToolRegistry::from_config_with` takes the skill directories `shell` may use as a `cwd`;
  `from_config` is unchanged and passes none.
- The summary of trimmed turns now goes through an **auxiliary provider slot** rather than
  straight to the main provider. It defaults to the main one, so behaviour is unchanged; the
  slot is what M12 will point at a cheaper route.

- The guards for a turn — in-process `dispatch` hooks and plugin `before_tool` — now all run
  *before* any of that turn's tool calls, so a guard that refuses or stops means nothing in
  that turn ran. A later call's guard used to be able to stop a run after an earlier call had
  already executed and been stored.
- Cancelling a run aborts the whole tool batch and stores nothing for that turn; results of
  calls that had already finished used to be written. The next run answers every dangling
  call instead, which is the same repair path a cancelled single call always used.
- `--max-iterations 0` is refused (a CLI error, HTTP 400 on the dashboard) rather than
  silently read as `1`.

- `config init --force` replaces the config and **never** an existing `.env`: rewriting a
  config is not consent to lose someone's secrets.
- **Sessions live in SQLite.** `sessions.db` in the session directory replaces one JSONL file
  per session: a `sessions` row (title, preview, counts, updated time), a `messages` row per
  message holding the message JSON verbatim, a `memory` row, and an FTS5 index. WAL, so a
  reader never blocks a write. `SessionStore` keeps its public API, so the CLI, the TUI, the
  dashboard and every test were untouched by the swap.
  Existing `<id>.jsonl` transcripts are imported once, in one transaction, with their title
  and memory sidecars, and the files are **left on disk** — a wrong database must never be
  the reason a transcript is gone. Import is idempotent; deleting the database re-imports.
  A legacy file corrupt in the middle is refused whole and reported rather than half
  imported. Deleting a session also removes its legacy files, because otherwise the importer
  would resurrect it on the next open.
- `eclipse sessions search` finds a session by what was said in it — message text and tool
  call arguments — with FTS5 when available and `LIKE` when not. Query terms are quoted
  before they reach `MATCH`, so quotes, `AND` and parentheses are a search, not a syntax
  error.
- Reading an unknown session is an error again ("no such session"), rather than an empty
  transcript.

- Licensed under Apache-2.0 only; the dual MIT option and `LICENSE-MIT` are gone. The text in
  `LICENSE` is the unmodified Apache License 2.0 with the appendix filled in.

Planned work lives in [docs/TODO.md](docs/TODO.md): `.env` and per-surface/per-profile
config, context files (`AGENT.md`, `USER.md`, `MEMORY.md`), a tools schema, skills
(`SKILL.md`), a `scripts/` directory the agent writes, MCP as a plugin kind.

### Fixed

- **A `delegate` subagent now inherits the parent's loop hooks.** It was built with none, so a
  child's tool output would have bypassed `redact-secrets`. Tested.
- `eclipse ... | head` died with a panic about a broken pipe; SIGPIPE is now left at its
  default, so a piped command exits quietly like any other.

### Known gaps

- **No MCP**, so a server that speaks it cannot be plugged in yet (M7).
- **No scheduling**: nothing runs a prompt on a timer.
- **No sandboxing for `shell`**: the policy can refuse a command, but an allowed one runs with
  the agent's own permissions.
- **OpenAI-compatible providers only**, and one wire shape.
- **The dashboard is loopback-only**, with a shared token and no TLS: one user on one machine.
- **Durable runs and out-of-process approvals** are not there yet (M13): a run that dies takes
  its pending approvals with it.
- **Linux x86_64 binaries** are what the release publishes; macOS and Windows are not built.
- Alpha software: minor versions may break things.
