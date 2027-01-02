# Eclipse — where we are, and what is next

This file is the live plan and the handoff. If a session dies, read this first: it says where the
tree stands, what exists today, what is next, and which decisions are already made so they are not
argued again.

The **record** — every milestone M1–M27 with its design, its "done when" and the things it
deliberately left out, plus the audit sweep and `eclipse verify` — is [HISTORY.md](HISTORY.md). It
is an archive, not a queue. Nothing in it is open.

## Where we are

Each number in this block is read off the tree, and each is one command to check again. Everything
that moves with every commit — Rust line counts and the per-crate split, the dashboard's
`index.html` length, the test-function count, `CHANGELOG.md`'s section count — is deliberately not
here: the tree is the source of truth for it, and `wc -l` over `crates/`'s `.rs` files,
`grep -rc '#\[test\]' crates --include='*.rs'`, `wc -l crates/eclipse-web/src/index.html` and
`grep -c '^## ' CHANGELOG.md` answer in a second.

- **0.42.15**, dated **2027-01-02** — **beta**; tagged on `main`, with the crates published from the tag (crates.io is the record of what is published). Two core enhancements (`#3253`, `#3240`): `skill_view` deduplicates identical `(name, path)` loads within the active uncompacted request window (invalidating on disk edits or compaction/pruning) and spills oversized skill/linked-file outputs via `Spill`; and `flares` / `delegate` gain workspace-confined, byte-capped `files` preloading, ledger-backed edit/file counts in footers and report lines, zero-edit budget nudges with a 10-turn default floor for `write: true` flares, and worktree-scoped LSP + `diagnostics` visibility without exposing `shell`. Config shape unchanged: **42**.
- **0.42.14**, dated **2027-01-02** — **beta**; tagged on `main`, with the crates published from the tag (crates.io is the record of what is published). The full audit-0.42.9 sweep plus two live dashboard steer fixes: **90** issues closed across seven merged PRs (`#3260`–`#3266`) — docs/skills/hooks/test guards (`#3213`, `#3217`–`#3221`, `#3229`–`#3236`), core tools/http/cancel/atomic/allowlist (`#3124`, `#3127`–`#3133`, `#3143`, `#3144`, `#3146`), core judge/route_health/provider/session/compact/changes/doctor/verify (`#3147`–`#3150`, `#3154`–`#3158`, `#3196`, `#3198`), core plugins/oauth/lsp/audio/md/cron/notice/steer/worktree (`#3159`–`#3161`, `#3164`, `#3165`, `#3199`–`#3201`, `#3203`, `#3205`, `#3209`–`#3212`, `#3214`, `#3215`), gateway API/Telegram (`#3166`–`#3171`, `#3178`–`#3180`), web server & dashboard (`#3111`, `#3112`, `#3172`–`#3177`, `#3222`–`#3228`), and CLI/setup/upgrade/cron/TUI (`#3181`–`#3194`). Config shape unchanged: **42**.
- **0.42.13**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from the tag (crates.io is the record of what is published). Seven token-efficiency and output-handling fixes (`#3251`, `#3252`, `#3254`, `#3255`, `#3256`, `#3257`, `#3204`, merged in `#3258`): foreground `shell` captures up to 2 MiB (`MAX_CAPTURE_BYTES`) so spill files are complete and commands do not `SIGPIPE` at `max_output_bytes`; `shell`/`process` outputs sanitize ANSI escapes and `\r` progress redraws and `truncate_spilling` keeps head+tail (30%/70%); background `process` drains into a rolling tail and serves incremental deltas via per-job read cursors; `prune::protected_from` honours `protect_last_tokens` and `stub_results` gates on text tokens only; `html::to_text` skips `<nav>`/`<footer>`/`<aside>` chrome with a small-page fallback; and `tools_script::collect_names` skips `__pycache__`/`node_modules`/`*.pyc` noise while preferring executable scripts in the schema preview. Config shape unchanged: **42**.
- **0.42.12**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from the tag (crates.io is the record of what is published). `patch` now supports atomic multi-hunk `edits: [{old_string, new_string, replace_all?}, ...]` in a single tool call (`#3242`) — all-or-nothing pre-validation with overlap and `MAX_BYTES` checks, one atomic write, one formatter pass, one LSP sync, and `present::call` reporting the edit count. Config shape unchanged: **42**.
- **0.42.11**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from the tag (crates.io is the record of what is published). An audit sweep and a cache repair: three merged batches close **29** audit findings — nine in the runtime's turn loop (`#3114`–`#3122`), ten across flares, redaction, the channel contract and delivery (`#3134`–`#3136`, `#3151`–`#3153`, `#3162`, `#3163`, `#3207`, `#3208`), and ten in the risk classifier, the sudo path, the verify gate, cgroup reaping, ComfyUI cancellation and the config migration (`#3113`, `#3123`, `#3125`, `#3126`, `#3145`, `#3195`, `#3197`, `#3202`, `#3206`, `#3216`) — and `#3245` stops the budget note and the cap summary from throwing the whole KV prefix cache away on a run's last three turns. Config shape unchanged: **42**.
- **0.42.10**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from the tag (crates.io is the record of what is published). A route's flare lane count comes from the profile that serves the backend (`#3238`) — `openai` 4, `ollama-cloud` 3, `custom` 1, and one lane for any local address, with the capacity declared on `ProviderProfile` and a manifest allowed to state its own; `[provider] max_parallel` is a setting at last, so a stock install can state one. Six `[provider.roles]` defects land with it (`#3137`, `#3138`, `#3139`, `#3140`, `#3141`, `#3142`). Config shape moves: **42**.
- **0.42.9**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A cancel control on every tool call,
  flare and delegate (`#3087`): a per-call `CallCancels` registry keyed by the model's `call_id`,
  raced per dispatch so a `×` on one card drops that call and the batch carries on; a cancelled
  call is its own state (`Outcome::Cancelled`, `■` warn) in a `tool_outcomes.cancelled` column; a
  delegate's `×` stops the child and not the parent; `POST /api/runs/:id/calls/:call_id/cancel`
  and the terminal's `Ctrl-X` are the two doors. And the rail remembers its selection (`#3107`),
  with a select-all on every date heading. Config shape unchanged: **41**.
- **0.42.8**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair to 0.42.7, which shipped `#3099`
  and `#3103` wired but not drawn: `drawCallLabel` appended the muted verb, the coloured target and
  the tail and then rewrote `host.textContent = phrase` whenever `phrase !== verb + target + tail`
  — which is the normal case for a `shell` call, whose phrase is only its verb. The guard is gone,
  so the folded card names its command and colours it; the shipped page was reproduced failing under
  `node` and the guard test now asserts the drawn text rather than the source. Config shape
  unchanged: **41**.
- **0.42.7**, dated **2027-01-01** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). One seam, five defects: the sentence a
  tool call reads as, and who re-words it. Core now says which part of a phrase is the argument
  (`present::Target` — verb, text, tail, kind), so a folded card names its command again (`#3099`)
  and the dashboard draws a muted verb beside a coloured argument without a prefix table of its own
  (`#3103`); a call that has returned reads in the past tense on the page, in the chat and in the
  card, not only in the terminal (`#3102`); reasoning is counted in characters by one function in
  core, with `thinking` and `thought` as the verb (`#3101`); and five registered tools — `process`,
  `web_search`, the three `generate_*` — finally have a phrase of their own (`#3100`). Config shape
  unchanged: **41**.
- **0.42.6**, dated **2026-12-31** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Three dashboard fixes. A legacy
  `.msg.tool` rule (0,2,0) outranked `details.tool` (0,1,1) and its `border-radius:0` plus left rule
  won on every tool card; the rule is gone and the card takes the phone's folded geometry — summary
  padding `7px 12px`, radius `14px`, inner blocks `6px` (`#3093`). The model pill stopped naming the
  session you just left on a blank pane: `paintModel` stated the blank answer instead of returning
  with nothing, and a blank-pane pick is remembered (`#3092`). And the sign-in page wears the
  dashboard's and Android's login theme — brandmark tile, gradient wordmark, 16px gradient card, 10px
  fields with the accent focus ring, 48px button, tinted error box (`#3094`). Config shape unchanged:
  **41**.
- **0.42.5**, dated **2026-12-31** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The dashboard's tool card is the phone's
  card: a phrase line over the tool name, the verdict beside it, the copy glyph on the header row
  (`#3085`); that glyph copies the raw arguments the row was built from rather than the summary the
  header drew, and the session menu's copy control is the mark alone (`#3088`); and the risk
  classifier reads `-delete`/`--delete` as their own token, so `gh pr merge … --delete-branch` no
  longer parks a turn on the approval card (`#3089`). Config shape unchanged: **41**.
- **0.42.4**, dated **2026-12-31** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Three dashboard defects on the pane a
  browser lands on when it reattaches to a turn in flight. An attach reads the page that ends at
  the run's own message rather than the newest page (`#3080`); `loadOlder` gates on ownership
  rather than idleness, so the `↑ load earlier messages` row pages there (`#3081`); and a turn
  parked on an approval reports its call as `waiting`, says so in this surface's words naming the
  `n waiting` press, and refuses a steer (`#3082`). Config shape unchanged: **41**.
- **0.42.3**, dated **2026-12-31** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The last three enhancements the roadmap
  had open, none of them needing a setting. A policy picks the turn's route (`#3000`): a seventh
  `LoopHook` event, `on_model_select`, asked once per turn, with a pin winning, the hop not
  sticking, and `turn_routes.hop_kind` saying `policy` rather than `fallback`. A chat lane is a
  plugin manifest (`#3066`): `[[channel]]` names a process, `channel::lane_turn` runs the turn, and
  `eclipse-gateway` is untouched. And `#3017`'s two remaining halves are proved rather than built:
  a `memory add` fact is recalled by the next turn, and compaction never forks a session, so there
  is no lineage to dedup. Config shape unchanged: **41**.
- **0.42.2**, dated **2026-12-31** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The last two dashboard defects the 0.42.1
  sweep left open, both presentation and neither needing a setting. The tools pane's NAME column
  stops collapsing: the shared name rule breaks with `break-word` instead of `anywhere`, the column
  gets a `24ch` floor and ceiling, and `#toolstable td.prompt` is the rule that lets the description
  absorb the squeeze (`#3073`). And the approvals pill says `smart`, the one word every terminal
  surface says, rather than `judged` (`#3072`). Config shape unchanged: **41**.
- **0.42.1**, dated **2026-12-31** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Three of the six issues the 0.41.21 sweep
  left open, and the gate defect they surfaced. `/compress` is per session and pins a compaction
  frontier instead of forcing `plan_forced` on every later turn (`#3067`); the Tools view wears the
  dock and table rules every sibling pane has, with `data-state` colouring its word-carrying cell
  (`#3068`); the rail's project chip is drawn only when two distinct projects make it able to hide a
  row, and its tooltip names the count (`#3069`); and the tool-log test pins `$ECLIPSE_HOME` as well
  as `$HOME`, so the PC1 gate recipe no longer fails it (`#3061`). Config shape unchanged: **41**.
- **0.42.0**, dated **2026-12-30** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The 0.41.21 issue sweep: 63 open audit
  issues worked in waves on one branch — 59 fixed, three left half built with what is left named on
  the issue, one deferred. `eclipse doctor --repair <area>` re-probes an area and writes nothing
  (`#3006`); `eclipse_core::tools_view` is one registry walker behind `eclipse tools list --json`
  and `GET /api/tools` (`#2997`); a turn has its own wall clock (`#3015`); the aux spend is counted
  (`#3007`); a skill whose `requires:` cannot be met is dropped (`#3012`); `scripts run` takes a
  timeout and scripts live in subdirectories (`#3013`); a cron job caps its own turns and resumes
  its own session (`#3004`); a shortened tool result becomes its digest (`#3005`); the dashboard
  exports, bulk-acts and tags sessions (`#3016`); the redactor reaches tool arguments and the
  prompt (`#3011`); a session records its project (`#2994`). Config shape moved: **41** — five
  keys together (`[tools] always_allow`, `[provider.roles]`, `[tools] script_allow`,
  `[skills] dirs`, `[agent] turn_timeout_secs`).
- **0.41.21**, dated **2026-12-30** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The 0.41.8 web audit lane: the seventeen
  fixes in the dashboard page merged as #3024 after 0.41.20 was tagged, and the eighteenth issue
  closed as falsified. A stats chip's accessible name is its measurement (`#2866`); a patch row
  says its delta once (`#2897`); the MCP empty cell spans the full table (`#2900`); a diff is
  `copy diff` (`#2871`) and its `▾ N more lines` marker is a button that draws the rest (`#2896`);
  `web_search` hits copy (`#2870`); a failed preview is not `loaded` (`#2872`); replay keeps file
  cards behind pictures (`#2867`); `loadOlder` does not collapse into the newest page (`#2868`);
  `/new` clears the stats (`#2884`); a blank rename is not sent (`#2892`); archiving the open
  session lets the pane go (`#2893`); a find hit is marked active (`#2894`); an orphaned paste chip
  goes with its placeholder (`#2883`); `https://` is refused for its missing host (`#2885`); the
  gateway pill agrees with its card (`#2898`); and a slow MCP save says so and disables the button
  (`#2899`). Config shape unchanged: **40**.
- **0.41.20**, dated **2026-12-30** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The 0.41.8 minor pile finishes here: the
  whole TUI behaviour lane, 27 issues across four PRs, plus ten batched audit fixes and the last
  CLI edges. `/help` opens a scrollable page instead of printing thirty-three rows off the top
  (`#2925`); an approval card is settled by the frame that draws it (`#2923`); a cancelled turn is
  `1 turn (interrupted)`, not `no turns` (`#2932`); a silent PTY gets a sentence and exit 1, not a
  panic (`#2933`); a streaming reply stops dropping a line out of its own window (`#2909`) and a
  table split across a chunk is handed over whole (`#2905`). Config shape unchanged: **40**.
- **0.41.19**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Seventeen issues off the 0.41.8 minor
  pile in three merged batches, plus #2981 — the calmer tool transcript — as its own PR. `md` grew
  the public tokenizer both surfaces draw a tool body with (`#2981`); `/yolo`'s toggle is one
  atomic (`#2793`); `SetupRecord::merge_and_write` refuses a record whose version it cannot read
  (`#2791`); a run that died mid-tool is `interrupted` whatever ended it (`#2801`, `#2802`); and
  thirteen more of the same size. Config shape unchanged: **40**.
- **0.41.18**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Four issues off the 0.41.8 minor pile:
  the test-guard quartet, one per file. Two are holes in the `docs_claims` gate's own parsers — a
  `### ` heading naming two issue groups lost the second (`#2874`), and a shape claim was read one
  line at a time so a second claim on that line or one wrapped across lines vanished (`#2875`).
  `cancel_reach.rs`'s header claimed a `delegate` child it does not test — that proof lives in
  `tools_delegate::tests::a_cancelled_parent_stops_the_child_run` (`#2876`) — and the per-path lock
  test handshakes instead of sleeping a fixed 20 ms (`#2877`). Config shape unchanged: **40**.
- **0.41.17**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Nine issues off the 0.41.8 minor pile,
  taken by file. In `crates/eclipse-core/src/runtime.rs`: a describe route that fails during the
  budget summary is a failed summary call and the run answers with the fallback, the summary
  request carries the note for what its own compaction dropped and takes the body-budget pass
  (`#2763`), and a pick probe that comes back silent marks the key it asked (`#2881`). In
  `crates/eclipse-core/src/session.rs`: a stored verdict is not overwritten by an older one and a
  write naming a missing session is refused (`#2803`), and `tool_changes`' comments say the column
  holds JSON diff rows (`#2806`). The rest is prose: the `eclipse-operations` skill's command count,
  precedence list and `/reasoning` durability (`#2863`, `#2864`, `#2865`) and two stale `TODO.md`
  entries (`#2860`, `#2861`). Config shape unchanged: **40**.
- **0.41.16**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Four issues off the 0.41.8 minor pile:
  three in `crates/eclipse-core/src/runtime.rs` — the reported model is the one answering
  (`#2760`), the probe files under the key it asked and a pinned probe no longer writes the
  process-wide atomic (`#2761`), and a resumed tool result keeps its row `seq` (`#2762`) — and the
  one major that was open: every reasoning carrier a backend uses, in
  `crates/eclipse-core/src/stream.rs` (`#2971`). Config shape unchanged: **40**.
- **0.41.15**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). `develop` is deleted: `main` is the one
  long-lived branch, every topic branch lands on it, and the `from-develop` required check and the
  develop ruleset went with it. `Track::Develop`, `DEVELOP_LATEST_URL` and `install.sh`'s
  checkout-switching block are gone, and `update.track` accepts `release` alone. Config shape
  moved: **40**.
- **0.41.14**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The first runtime batch of the 0.41.8
  whole-tree audit's minor pile, taken by file: six findings in `crates/eclipse-core/src/runtime.rs`
  — a hopped route's reply reserve and vision claim read from the route the run started on, a
  model-only pin called the default route, the warm-cache gate weighing the un-pruned history, a
  moving answer counted as a repeat, and a resumed call recording the transcript's arguments.
  Config shape unchanged: **39**.
- **0.41.13**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The second batch of the 0.41.8 whole-tree
  audit's minor pile, taken by file: three findings in the TOML and `.env` text editing of
  `crates/eclipse-core/src/config.rs` — a padded TOML header classified as `Header::Other`, a value
  keeping its trailing comment and its literal-string quotes, and a `.env` save missing `export KEY=`
  and `KEY =` lines. Config shape unchanged: **39**.
- **0.41.12**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). The first batch of the 0.41.8 whole-tree
  audit's minor pile, taken by file: three findings in `crates/eclipse-core/src/config.rs` — a named
  route carried the `[provider]` table's `approver`, `title` and `judge`; the `handoff_chars` floor
  refusal quoted a default of 6000 where the build ships 12_000; and `global_context_dir`'s doc
  contradicted its body. Config shape unchanged: **39**.
- **0.41.11**, dated **2026-12-29** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release for the full-screen
  interface: the six remaining majors from the 0.41.8 TUI behaviour audit — typing at the startup
  banner, a resize that wiped the transcript and stranded the composer, an approval card that
  truncated the command, `/clear` doing nothing, and a cancelled stream losing the partial reply.
  Config shape unchanged: **39**.
- **0.41.10**, dated **2026-12-28** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release: six issues from the
  0.41.8 behaviour audits — four in the dashboard's markdown renderer, the attach-menu toggle, and a
  free-text answer typed at a question card. Config shape unchanged: **39**.
- **0.41.9**, dated **2026-12-28** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release: sixteen issues from the
  0.41.8 whole-tree audit plus the `plugins --json` index warning that was closed and had not
  shipped — the sudo password leak (`#2764`) is the one that mattered. Config shape unchanged: **39**.
- **0.41.8**, dated **2026-12-28** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release: a pinned session's run
  now learns its own route's context window before its first turn (`#2750`), so a restarted gateway
  no longer runs pinned turns at `ctx N tokens · no budget` and no longer compacts against nothing.
  Config shape unchanged: **39**.
- **0.41.7**, dated **2026-12-28** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release: a GFM pipe table was
  drawn as a block of text with pipes in it on every surface, and is now columns — a grid in the
  dashboard, padded columns in the interface and the printer (`#2746`). Config shape unchanged:
  **39**.
- **0.41.6**, dated **2026-12-28** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A one-line repair: the model and effort
  menus dropped down over the composer after `#2717` moved their pills to the controls row; they
  open upward again. Config shape unchanged: **39**.
- **0.41.5**, dated **2026-12-28** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A feature release: the markdown parser
  gained GFM tables, nested list depth, escapes and an emphasis pass (`#2718`–`#2725`); the
  dashboard's notice button opened its session again (`#2716`) and the model/effort pills came
  back to the controls row (`#2717`); an upgrade now asks `doctor` about the install it produced
  (`#2715`); `tools list` reports each schema's byte cost (`#2714`); and a plugin index adds
  install by name (`#2713`). Config shape unchanged: **39**.
- **0.41.4**, dated **2026-12-27** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release: opening a session that
  had written files took seconds, from the dashboard and the Android app alike, because each stored
  `write_file` row re-ran a `git diff` over the whole snapshot to draw its diff — and drew it from
  the file as it is now rather than as the call left it (`#2709`). Config shape unchanged: **39**.
- **0.41.3**, dated **2026-12-27** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release with one addition: a
  notices feed says what the install has to tell you without being asked — a failed cron job, a
  turn that died mid-tool — read by `/api/notices`, the dashboard's Notices pane, `eclipse notices`
  and the terminal's read-out (`#2705`). Config shape unchanged: **39**.
- **0.41.2**, dated **2026-12-27** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release on top of 0.41.1: how a
  turn ended is recorded with the session (`eclipse_core::verdict`, a `sessions.last_verdict`
  column) and read by the dashboard row, `eclipse sessions list` and the Android app (`#2701`).
  Config shape unchanged: **39**.
- **0.41.1**, dated **2026-12-27** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). A repair release on top of 0.41.0: every
  session row in the dashboard names the model and effort its last turn actually used (`#2697`),
  and opening that session continues on exactly that model and effort. Config shape unchanged:
  **39**.
- **0.39.0**, dated **2026-12-27** — **beta**; tagged on `main`, with the crates published from
  the tag (crates.io is the record of what is published). Three of the six context-hygiene issues:
  a tool answer past `tools.max_output_bytes` spilled to a file the cut text names (`#2685`), an
  over-budget picture re-encoded smaller before its pixels are given up (`#2687`), and a
  deterministic prune before the planner (`#2683`). Config shape **37** (`context.prune`).
- **MSRV 1.95** (`rust-version` in `Cargo.toml`); `fmt` + `clippy -D warnings` clean, and CI green on
  both jobs — `verify` running `./verify.sh`, and MSRV compiling every target — for every push.
- **Config shape v41** (`CONFIG_VERSION` in `crates/eclipse-core/src/config.rs`), so `config migrate`
  and the stamp in a config file both have something to say, and `doctor` can warn when they
  disagree.
- **Every tag from `v0.1.0` up is a GitHub release** carrying an x86_64 Linux tarball and
  `SHA256SUMS`; the newest is whatever `git tag --sort=-v:refname | head -1` prints.
- **A TOML writer that keeps a file's comments**, so editing a config is a diff and not a rewrite.
- **The backlog is the open issues on GitHub**, not a range or a count kept here: this file does not
  count them, because a count here is a stale count tomorrow.

## What it is now

A whole agent from one binary, and no service needed to start it. The loop — streaming, reasoning,
tool calls, compaction — behind three front ends over one command table (REPL, full-screen TUI,
loopback dashboard). Sessions in SQLite with search and cross-session recall; approvals in and out
of process plus a third `smart` mode; providers as routes with fallback, an `aux` route and typed
provider options; skills, plugins (command, and MCP over stdio and Streamable HTTP), profiles,
scripts, `execute_code`, deferred tools, structured output, scheduled jobs and flares, and a `docs`
tool that answers questions about Eclipse itself with `path:line` citations it then checks; shell
isolation through bubblewrap; both write tools formatting what they wrote, and an `eclipse verify`
gate that runs after a run writes files.

The dashboard is a program, not a viewer: a transcript with folds and a gateway card, a session
rail, the settings catalogue, a panel above the composer, and three panes on the same workspace —
files, terminal, and the agent itself. Files and pictures attached to a turn are kept on disk as
files under the workspace (`attachments/`), listed by the file pane, openable by every reader, and
a dropped document, sound file or video is stored once and named in the turn rather than inlined.

The gateway carries the dashboard, the OpenAI-compatible `/v1/chat/completions` endpoint and the
scheduled upgrade check on one pid under one systemd user unit; cron keeps its own timer. Both
upgrade channels work — a checkout pulls and rebuilds, a release tarball is verified and swapped in
with `.old` kept for a rollback.

- **Repo:** https://github.com/mmhorda/eclipse (Apache-2.0), public since 2026-11-28. The repository
  is the only remote copy, so a push is the backup, and the update notice works because the release
  API answers without a token.
- **Crates:** all four are on crates.io, published bottom-up from the tag —
  `eclipse-core` → `eclipse-web` → `eclipse-cli` → `eclipse-gateway` (`#241`). The CLI's *package*
  is `eclipse-cli` and its binary is `eclipse`: the bare `eclipse` name on crates.io belongs to an
  unrelated project, so `cargo install eclipse-cli` is what a stranger types.

## Recent releases

| | | |
|---|---|---|
| **0.42.15** | Active-window `skill_view` deduplication and spill-on-truncation (`#3253`), plus verifiable `flares` & `delegate` write fan-out (`#3240`): optional workspace-confined `files` preloading, ledger-backed edit/file counts on `delegate` footers and `flares` report lines, zero-edit budget nudges + 10-turn write-flare default floor, and worktree-scoped LSP + `diagnostics` in `WRITE_TOOLS` — config shape does not move (**42**) |
| **0.42.14** | Full audit-0.42.9 sweep plus two web steer fixes — 90 issues closed across seven merged PRs (`#3260`–`#3266`): docs/skills/hooks/test guards, core tools/http/cancel/atomic/allowlist, judge/route_health/provider/session/compact/changes/doctor/verify, plugins/oauth/lsp/audio/md/cron/notice/steer/worktree, gateway API & Telegram, web routes & dashboard (`#3111`, `#3112`), and CLI/setup/upgrade/cron/TUI — config shape does not move (**42**) |
| **0.42.13** | Seven token-efficiency and output-handling fixes (`#3251`, `#3252`, `#3254`, `#3255`, `#3256`, `#3257`, `#3204`, `#3258`): `shell` decouples pipe capture (2 MiB) from `max_output_bytes` so spill files stay complete without `SIGPIPE`; `truncate_spilling` keeps head+tail (30%/70%) and `shell`/`process` sanitize ANSI/`\r` progress noise; `process` polls return incremental deltas from a rolling tail; `prune::protected_from` honours `protect_last_tokens` and `stub_results` ignores image tokens; `html::to_text` skips `<nav>`/`<footer>`/`<aside>` boilerplate with fallback; `tools_script` filters `__pycache__`/`node_modules`/`*.pyc` and prefers executable scripts in its description — config shape does not move (**42**) |
| **0.42.12** | Atomic multi-hunk `edits` in `patch` (`#3242`): pass `edits: [{old_string, new_string, replace_all?}, ...]` to apply multiple non-overlapping hunks to one file in one call with all-or-nothing pre-validation, overlap refusal, combined `MAX_BYTES` check, one format pass, and one LSP sync — config shape does not move (**42**) |
| **0.42.11** | An audit sweep and a cache repair, with no config key moved. Three merged batches close 29 audit findings — the turn loop's cancel path, guards and compaction (`#3114`–`#3122`), flares/redaction/channel/deliver (`#3134`–`#3136`, `#3151`–`#3153`, `#3162`, `#3163`, `#3207`, `#3208`), and risk/sudo/verify-gate/cgroup/comfy/migrate (`#3113`, `#3123`, `#3125`, `#3126`, `#3145`, `#3195`, `#3197`, `#3202`, `#3206`, `#3216`) — and `#3245` stops the budget note and the cap summary from throwing the KV prefix cache away on a run's last three turns — config shape does not move (**42**) |
| **0.42.10** | A route's flare lane count comes from the profile that serves the backend (`#3238`) — `ollama-cloud` 3, `openai` 4, `custom` 1, and one lane for any local address — with the capacity declared on `ProviderProfile` and `[[provider.route]] max_parallel` still the override; `[provider] max_parallel` is a setting at last, so a stock install can state one. Six `[provider.roles]` defects with it: a named route no longer carries the role table (`#3137`), and a route the table names is reached (`#3138`), stays in the picker (`#3141`), is referenced and detached (`#3139`), makes `aux` shadowed (`#3142`), and is refused inside a route (`#3140`) — config shape goes to **42** |
| **0.42.9** | A cancel control on every tool call, flare and delegate (`#3087`): a per-call `CallCancels` registry on the run, raced per dispatch, so a `×` on one card drops that call and the batch carries on; the cancelled call is its own state (`■` warn) kept in a `tool_outcomes.cancelled` column, a delegate's `×` stops the child and not the parent, and `POST /api/runs/:id/calls/:call_id/cancel` plus the terminal's `Ctrl-X` are the two doors. Plus the rail's selection (`#3107`): a `Set` of ids that survives the list refresh, a select-all on every date heading with a real tri-state, and active/selected as two distinguishable states — config shape does not move (**41**) |
| **0.42.8** | A repair to 0.42.7: `drawCallLabel` overwrote the coloured spans it had just drawn whenever `phrase !== verb + target + tail`, which is every `shell` row, so the folded card went back to a bare `Ran` (`#3099`, `#3103`) — config shape does not move (**41**) |
| **0.42.7** | Five defects in the call row. Core records the phrase's argument as `present::Target`, so a folded card names its command again (`#3099`) and the dashboard styles a muted verb beside a coloured target with no prefix table of its own (`#3103`); a settled call reads in the past tense on the page, in the chat and in the card (`#3102`); reasoning is counted in characters once in core, `thinking` then `thought` (`#3101`); and `process`, `web_search` and the three `generate_*` tools have a phrase instead of their bare id (`#3100`) — config shape does not move (**41**) |
| **0.42.6** | Three dashboard fixes. A legacy `.msg.tool` rule outranked `details.tool` and its `border-radius:0` plus left rule won on every tool card — the rule is gone and the card takes the phone's folded geometry (`#3093`); the model pill stops naming the session you just left on a blank pane (`#3092`); and the sign-in page wears the dashboard's and Android's login theme (`#3094`) — config shape does not move (**41**) |
| **0.42.5** | The dashboard's tool card becomes the phone's card: a phrase line over the tool name, the verdict beside it, and the copy glyph on the header row (`#3085`); the glyph copies the raw arguments the row was built from rather than the summary the header drew, and the session menu's copy control is the mark alone (`#3088`); and `-delete`/`--delete` are read as their own token, so `gh pr merge … --delete-branch` no longer parks a turn on the approval card (`#3089`) — config shape does not move (**41**) |
| **0.42.4** | Three dashboard defects on the pane a browser lands on when it reattaches to a turn in flight. An attach reads the page that ends at the run's own message rather than the newest page, so a run with fifty rows behind it opens on its history (`#3080`); `loadOlder` gates on ownership rather than idleness, so the `↑ load earlier messages` row pages there (`#3081`); and a turn parked on an approval reports its call as `waiting`, says so in this surface's words naming the `n waiting` press, and refuses a steer (`#3082`) — config shape does not move (**41**) |
| **0.42.3** | The last three roadmap enhancements, none needing a setting. A policy picks a turn's route through a seventh `LoopHook` event, `on_model_select` — a pin wins, the hop does not stick, and it is not a fallback (`#3000`); a chat lane is a `[[channel]]` plugin manifest answered by `channel::lane_turn` with no change to `eclipse-gateway` (`#3066`); and `#3017`'s last two halves are proved — a `memory add` fact reaches the next turn's prompt, and compaction never forks a session — config shape does not move (**41**) |
| **0.42.2** | The last two dashboard defects: the tools pane's NAME column gets a `24ch` floor and the shared name rule breaks with `break-word` instead of `anywhere`, so 54 px of column stops shredding every tool name (`#3073`); the approvals pill says `smart`, the one word every terminal surface says (`#3072`) — config shape does not move (**41**) |
| **0.42.1** | Three of the six issues the 0.41.21 sweep left open. `/compress` is per session and pins a frontier rather than re-forcing every later turn (`#3067`); the Tools view joins the dock and table rules its siblings have and colours its word-carrying state cell through `data-state` (`#3068`); the project chip is drawn only when two projects make it able to hide a row (`#3069`); the tool-log test pins `$ECLIPSE_HOME` too (`#3061`) — config shape does not move (**41**) |
| **0.42.0** | The 0.41.21 issue sweep — 59 of 63 fixed on one branch. `doctor --repair <area>` re-probes an area and writes nothing (`#3006`); one registry walker behind `eclipse tools list --json` and the dashboard's tools pane (`#2997`); a turn's own wall clock (`#3015`); the aux spend counted (`#3007`); a skill whose `requires:` cannot be met dropped (`#3012`); a script timeout and subdirectories (`#3013`); a cron job capping its own turns (`#3004`); a shortened tool result becomes its digest (`#3005`); dashboard exports, bulk actions and tags (`#3016`); the redactor on tool arguments and the prompt (`#3011`); a session's own project (`#2994`) — config shape goes to **41** |
| **0.41.21** | The 0.41.8 web audit lane — 17 fixes in the dashboard page (17 issues) and #2869 closed as falsified. A chip's accessible name is its measurement (`#2866`); the patch delta is printed once (`#2897`); the MCP empty cell spans the table (`#2900`); a diff copies as `copy diff` (`#2871`) and its marker draws the rest (`#2896`); search hits copy (`#2870`); a failed preview is not `loaded` (`#2872`); replay keeps file cards (`#2867`); `loadOlder` does not collapse (`#2868`); `/new` clears the stats (`#2884`); a blank rename is not sent (`#2892`); archiving the open session lets the pane go (`#2893`); a find hit is marked active (`#2894`); an orphan paste chip goes (`#2883`); `https://` is refused for its missing host (`#2885`); the gateway pill agrees with its card (`#2898`); a slow MCP save says `saving…` (`#2899`) — config shape does not move (**40**) |
| **0.41.20** | The 0.41.8 TUI lane finished — 27 issues in four PRs — plus ten batched audit fixes and the last CLI edges. `/help` is a page that pages (`#2925`); a drawn approval card takes the answer key at once (`#2923`); `/compress` on an empty session says there is nothing to compact (`#2927`); Ctrl+D mid-stream counts `1 turn (interrupted)` (`#2932`); a silent PTY exits 1 with a sentence (`#2933`); the `^T` summary promises the echo it gets (`#2910`); a streaming reply keeps every line (`#2909`) and a table split across a chunk stays whole (`#2905`); the legend names the row below the prompt (`#2928`) — config shape does not move (**40**) |
| **0.41.19** | Seventeen off the 0.41.8 minor pile across three merged batches, plus #2981. `md::code_spans` is public and `md::highlight_lines` wraps it per line, `Lang::from_path` names a language from a path, and shell text colours `--flag` and the operators — so the dashboard and the TUI draw one tool body from one core table (`#2981`). A folded dashboard card no longer opens itself and carries `+N`/`−M` in colour; the TUI row carries the same counts and tokenizes an unfolded body. `Yolo::apply` toggles with `fetch_xor` (`#2793`); `${NAME}` says "set but empty" (`#2778`); a `Failed` run holding a tool call is `Interrupted` and keeps its note (`#2801`, `#2802`); `merge_and_write` refuses a `setup.json` it cannot read instead of wiping it (`#2791`); `download()` redacts its URL and its reqwest error (`#2777`); `Report::conclude` ignores `bootstrap` (`#2837`); `edition_of` reads `edition.workspace = true` from the same manifest (`#2843`) — config shape does not move (**40**) |
| **0.41.18** | Four off the 0.41.8 minor pile: the test-guard quartet, one per file. `heading_issues` read only the first `(`#…)` group on a `### ` line, so a second group lost its issue from the duplicate check and the `shipped` set (`#2874`); `shape_steps` read one line at a time with `split_once`, dropping a second claim on that line and one wrapped across a break — a paragraph is unwrapped first and every occurrence read (`#2875`). `cancel_reach.rs`'s header claimed a `delegate` child it does not test; the proof is `tools_delegate::tests::a_cancelled_parent_stops_the_child_run`, so the header was corrected and pointed at it (`#2876`). The per-path lock test handshakes with a `Notify` permit instead of sleeping a fixed 20 ms that a delayed holder made vacuous (`#2877`) — config shape does not move (**40**) |
| **0.41.17** | Nine off the 0.41.8 minor pile, taken by file. `budget_summary` no longer propagates a describe failure as `Err` — it breaks with the failure named and the run answers with `budget_fallback`; its request is planned with the note for what its own compaction dropped and takes the re-encode/evict body-budget pass (`#2763`). A pick probe that comes back silent marks the key it asked (`#2881`). `set_last_verdict` keeps a newer stored verdict and refuses a missing session (`#2803`). `tool_changes` says JSON diff rows, `eclipse-operations` says 30 commands / the last recorded turn / a durable `session_effort` row, `TODO.md` relabels 0.40.0 as 0.39.0 and stops calling three shipped issues open (`#2806`, `#2863`, `#2864`, `#2865`, `#2860`, #2861) — config shape does not move (**40**) |
| **0.41.16** | Four off the 0.41.8 pile, and the last open major. In `runtime.rs`: `report_route` reads `active_model()` rather than the lane's override, so a pin naming another model is not reported under a model that is not answering (`#2760`); the `endpoint|model` key a probe files under is captured before the await, and a pinned probe no longer writes the process-wide atomic (`#2761`); a resumed tool result keeps its row `seq`, so a compaction can find it (`#2762`). In `stream.rs`: the three reasoning carriers — `reasoning_content`, `reasoning`, `reasoning_text` — are read in order, `reasoning_details` is flattened with `encrypted` skipped, and an inline `think` block is moved out of the answer by a state machine (`#2971`) — config shape does not move (**40**) |
| **0.41.15** | `develop` is deleted and `main` is the one long-lived branch: every topic branch lands on it, the `from-develop` required check and the develop ruleset are gone, `Track::Develop` / `DEVELOP_LATEST_URL` / `install.sh`'s checkout-switching block are removed, and `update.track` accepts `release` alone — config shape goes to **40** |
| **0.41.14** | The first runtime batch of the 0.41.8 minor pile, taken by file: six findings in `crates/eclipse-core/src/runtime.rs`. `reply_reservation` and `turn_sees` read the *starting* route's config rather than the route in force, so a run that hopped to a fallback route subtracted the wrong `max_tokens` from the answering route's window (`#2759`) and let the endpoint's `advertised_visions` overrule a `vision = false` the person had set on that route (`#2758`); `pin_is_default_route` answered `true` for any route-less pin, handing it `[context] window_tokens` and skipping the probe (`#2757`); the warm-cache gate computed `reclaimable` and `request` from the un-pruned history while slicing with the pruned plan's indices (`#2756`); the identical-call streak keyed on name and arguments alone, so a `shell` whose output moved every time was warned and stopped as a repeat, pre-empting the poll guard (`#2755`); and `resume_tool_calls` recorded the transcript's arguments instead of the approved row's, so a change record described a file nobody wrote (`#2754`) — config shape does not move (**39**) | | **0.41.13** | The second batch of the 0.41.8 minor pile, taken by file: three findings in the TOML and `.env` text editing of `crates/eclipse-core/src/config.rs`. `classify` sent `[ provider ]` and `[tools ]` — valid TOML 1.0 headers — to `Header::Other` because `name.trim() != name`, so `header_state` answered `None`, `toml_value` found nothing, `toml_comment_out` left the key active and `place_line` appended a duplicate header at EOF (`#2786`); `key_value`, documented as returning the value unquoted, neither dropped a trailing `#` comment nor unquoted a TOML literal string, so `model = "a" # "b"` came back as `a" # "b"` and `'gpt-4o'` kept its quotes (`#2787`); and `save_dotenv_var` matched only `KEY=`, leaving `export KEY=old` and `KEY = old` in `.env` while it appended a second line whose read-back proved itself by last-one-wins (`#2788`) — config shape does not move (**39**) | | **0.41.12** | The first batch of the 0.41.8 whole-tree audit's minor pile, taken by file: three findings in `crates/eclipse-core/src/config.rs`. `NamedRoute::new` stripped `route`, `fallback`, `aux` and `delegate` but not the three role keys `#799` added, so every route carried `[provider]`'s `approver`, `title` and `judge` — a route table belonging to no route, while role resolution reads `self.provider.approver` directly and never needed them on a route (`#2785`); the `context.handoff_chars` floor refusal quoted a default of 6000 where `#2594` raised it to 12_000, so the one sentence read while fixing the key named half the number the shipped config uses — it interpolates `Default` now (`#2789`); and `global_context_dir`'s doc claimed the config directory `--config` does not move, contradicting its body, which `#867` had already made follow the config in force (`#2790`) — config shape does not move (**39**) | | **0.41.11** | A repair release for the full-screen interface: the six remaining majors from the 0.41.8 TUI behaviour audit, each reproduced with real keystrokes in tmux before and after. Typing at the startup banner echoed onto it and lost the Enter, because the banner is drawn before the interface takes the terminal and crossterm reads the tty's canonical `\n` as `Ctrl+J` — `term::StartupQuiet` clears `ECHO | ICANON | ICRNL` before the banner and restores with `TCSANOW` (`#2901`); a resize wiped the visible transcript and left the composer and read-out floating with dead rows under them, since the inline viewport's origin is computed once from the cursor — `redock` clears the screen, reprints the header and the tail of the finished transcript and re-anchors the live region at the bottom (`#2907`, `#2929`); the approval card cut a long command to one line with an ellipsis, spending the same rows on a decision made from the command's first seventy characters — it now wraps as far as the frame allows and says how many lines it hid (`#2917`); `/clear` was a silent no-op because `terminal.clear()` on an inline viewport clears from its own origin down, which is nothing the reader was reading (`#2924`); and a stop pressed mid-stream dropped every token already on screen, because `reply.content` does not exist until the request finishes — the runtime now stores the assembled deltas on a cancel, and Ctrl+D cancels and waits for the flush instead of dying with the run (`#2931`) — config shape does not move (**39**) | | **0.41.10** | A repair release for the dashboard's markdown renderer and one question card. A nested list item drew as `md-li-NaN` because `LineKind::ListItem { depth }` is a struct variant and the page read the payload as a number, so all three levels sat at 0 px (`#2886`); a ragged table scrambled every following cell diagonally, since a `display:contents` row has no box to end at and the browser placed the next row's cells into the free columns (`#2887`); a wide table never scrolled and crushed 15 columns into 17 px vertical letter-strips under `min-width: 0` + `overflow-wrap: anywhere` (`#2889`); a markdown link was an underlined `<span>` with no `href`, so it said click me and did nothing — the validated target now rides on the link's spans and the page emits a real anchor (`#2891`); a second click on the attach `+` closed the menu and immediately reopened it, because `e.target !== plus` compared the button's own `<path>` (`#2895`); and a free-text answer typed at a question card without `e` first was swallowed until an `e` opened the box, so `custom_region_eu` reached the model as `gion_eu` (`#2920`) — config shape does not move (**39**) | The sharpest is `#2764`: `rewrite_sudo` decided at the leading word, so a command that starts with `sudo` and reaches a `$(` or `<` later took the secret flow and the plaintext password sat on the stdin of the whole `sh -c`, where the substitution printed it into the tool result. Also: a history shorter than `protect_last_n` protected *zero* turns (`#2847`); a disabled token rail acted as a zero budget (`#2849`); `bash -"c" 'rm -rf build'` returned `danger() == None` (`#2765`); a verify recipe could pull `OPENAI_API_KEY` out of Eclipse's own environment, unseen on the approval card (`#2835`); an index could name a local path — and an index-resolved `git:` install had never worked (`#2810`); `/stop@bot` was dropped in a multi-bot lane (`#2813`); a multiline string closed on the first three quotes of its closing run (`#2782`); and clearing a typed scalar on an overlay answered 200 while the base value came back (`#2818`) — config shape does not move (**39**) |
| **0.41.8** | A repair release: the stats row read `ctx 189K tokens · no budget` (no bar, no denominator) after a gateway restart, and pinned turns compacted against nothing. The window belief is per `endpoint|model` and in memory only, and every probe that filled it ran off the run path — startup for the lane's key, a `/model` pick, a dashboard pin — so a session pin, which is a store row that outlives the process, had no window until something else probed; `context_window() == 0` then makes `context_budget()` 0 as well. `run_pinned` now learns the window before the first turn with the pin in scope, once per key, and the startup and pick probes record the key they asked (`#2750`) — config shape does not move (**39**) |
| **0.41.7** | A repair release: a GFM pipe table was drawn as a block of text with pipes in it on every surface — one run of prose per row, the ` │ ` floating wherever that row's text ended, and the column alignment the delimiter row asked for parked in a `dataset` no CSS rule read. `md::table_cells_of` now splits a row back into its cells on the `Bar` span kind (never on the glyph, so a cell containing `│` is one cell) and every surface draws columns: one `.md-table` grid per table in the dashboard with `display:contents` rows and `text-align` per cell, padded columns at the pane's width in the interface, and the same at stdout's terminal width in the printer — a table wider than the width it has stays as the parse wrote it, and a table's rows are buffered until the table ends because a column width belongs to the whole table (`#2746`) — config shape does not move (**39**) |
| **0.41.6** | A one-line repair: `#2717` moved the model and effort pills back to the controls row, which sits above the composer, but their menus stayed anchored to `top:calc(100% + 6px)` and dropped down over the box being typed into. They now hang from the pill's own bottom edge (`bottom:calc(100% + 6px)`), the rule `#cmdmenu` and `#attachmenu` already use — config shape does not move (**39**) |
| **0.41.5** | A feature release: the markdown parser four surfaces draw from gained GFM pipe tables (a row is held one line until the `|---|` under it settles it; `LineKind::Table { align, head }`), nested list depth (`LineKind::ListItem { depth }`), backslash escapes, and a real CommonMark emphasis pass with emphasis as a `Style` flag on the span rather than a `Kind` — so a link's label can be bold and the target beside it stays plain (`#2718`–`#2725`); the dashboard's notice button opens its session again (`link.target` on the wire) and the model and effort pills are back on the controls row (`#2716`, `#2717`); an upgrade runs `doctor --offline` through the new binary after the swap and raises an `upgrade:<version>:doctor` notice (`#2715`); `eclipse tools list` reports each schema's byte cost and `docs/TECHNICAL.md` carries the measured `defer-heavy` sets (`#2714`); and a plugin index — one JSON file at a URL — adds `plugins index add\|list\|remove`, `plugins search` and `plugins install <name>[@<pin>]` (`#2713`) — config shape does not move (**39**) |
| **0.41.4** | A repair release: a session that had written files took seconds to open, from the dashboard and the Android app alike. Each stored `write_file` row re-derived its diff on every read through `Checkpoints::before_write`, which ran a `git diff` over the whole snapshot through an index created per call and deleted after it — 4.7 s per row on a 31,801-file project; and it diffed the file *as it is now*, so one later write to the same path rewrote every earlier row's diff for that path (29 of 102 sessions in the live store write a path more than once). A `tool_changes` table now keeps each call's rows beside the verdict, written by the runtime on the live and the resumed path, and `Checkpoints::diff` seeds its index with the one path asked about instead of the whole tree (`#2709`) — config shape does not move (**39**) |
| **0.41.3** | A repair release with one addition: the notices feed — what this install has to tell you without being asked. `eclipse_core::notice` is the rule, free of the store: a `Notice` is a severity, a source (`cron`, `turn`, a plugin), a title, a body and a link to where it points, deduplicated by id — a job failing every five minutes is one row with `×N`, not N rows — with the read state on the row so a finished job counts as unread like a failed one and the badge can reach zero; producers write at the turn settle point and the cron tick, `/api/notices` is the feed and `POST /api/notices/ack` the one write, the dashboard's Notices dock button carries the count, `eclipse notices` prints it and the terminal's read-out carries `· ⚠ N notices` (`#2705`) — config shape does not move (**39**) |
| **0.41.2** | A repair release: how a turn ended is recorded with the session rather than re-derived per front. `eclipse_core::verdict` turns the run's own ending plus the transcript's newest row into one word — `answered`, `budget`, `stopped`, `interrupted` or `failed` — so a Stop pressed between steps and a turn that died holding an unanswered tool call are told apart; `sessions` gains a `last_verdict` column with its own migration, `/api/sessions` carries `verdict`, and the dashboard row, `eclipse sessions list` and the Android app all draw the same word, with an answered turn drawing nothing (`#2701`) — config shape does not move (**39**) |
| **0.41.1** | A repair release: every session row in the dashboard names the model and effort its last turn actually used, from the newest `turn_routes` row rather than from the pin, so a row can no longer claim a model that never answered it and a row with no pin no longer says nothing (`#2697`); `turn_routes` gains an `effort` column recorded from the dial that built the request, a `session_effort` table makes the level per-session and durable, and `resolve_session_target` resolves pin > last recorded turn > lane pick > chain head so opening a session continues on what its row showed — config shape does not move (**39**) |
| **0.41.0** | The last two of the six context-hygiene issues. A warm server prefix cache defers a compaction and the deferral is printed, naming the cache share and the reading's age — not a veto: a large reclaim or a request far past its rail still compacts, a provider that reports no cache activity is unchanged, and `/compress` is never gated (`#2684`); and a picture's price is learned per `endpoint|model` from the server's own prompt counts, smoothed and clamped, persisted so a fresh session starts calibrated, cold start still 900 (`#2686`) — config shape goes to **39** (`context.cache_window_secs`, `context.picture_tokens`) |
| **0.40.0** | The second rail (`#2688`): `context.max_messages` caps the message count of a request beside the token rails — over it the plan drops whole turns, the tail rules intact, and the trim note says which rail fired — config shape goes to **38** (`context.max_messages`) |
| **0.39.0** | Three of the six context-hygiene issues. A tool answer past `tools.max_output_bytes` is written whole to `<state_dir>/tool-output/<session>/<fingerprint>.txt` and the cut text names the file (`#2685`); an over-budget picture is re-encoded smaller — 1536/1024/768 px, cached by content fingerprint, mime read off the new bytes — before eviction retires it to its description (`#2687`); and a deterministic prune shortens old tool results before the planner compiles the middle away, every stub naming its spill file and its `[#N]` row (`#2683`) — config shape goes to **37** (`context.prune`) |
| **0.38.20** | The whole-tree `audit-0.38.19` batch: 64 findings fixed and closed plus the two filed while the batch ran. A shell command before `sudo` no longer receives the password (`#2621`); route health is read-modify-written under one lock so two concurrent runs cannot skip a ladder rung (`#2637`); an off-chain pinned route records its failures (`#2614`) and a fallback hop's readings describe the route that answered (`#2615`); the TUI readout and the dashboard's model picker follow the session's pin (`#2655`, `#2656`, `#2669`); the dashboard gains a copy verb on its file cards, tool rows and pane preview behind one clipboard helper (`#2678`); the gateway settles without waiting out `PROGRESS_SETTLE` (`#2641`), honours `/stop` over a queued steer (`#2642`) and refuses an upgrade interval past the clock (`#2646`); the docs stop recommending `git` and `find` as allowlist entries (`#2665`, `#2676`) — config shape does not move (**36**) |
| **0.38.19** | A repair release in three parts: `context show -s` prints the tool-spec, history and system-prompt estimates it was already summing, with a share each (`#2610`); `shell_allowlist` refuses to load when it names an interpreter or any other program whose flags are a command (`#2609`); and a route that failed stays benched across runs, with a cooling-off ladder, a per-reason TTL, a terminal state apart from a temporary one and a billing taxonomy that makes a 402 hop (`#2608`) |
| **0.38.18** | A file a reply handed over on its `MEDIA:` line is servable wherever its lane wrote it: the store records the delivered paths beside `sessions.db` and the dashboard's fs read routes accept them, so a rendered clip streams and downloads instead of drawing a dead card (`#2602`); the download route's 64 MiB refusal names `/api/fs/stream`, which the Android app now fetches a delivered clip from in `Range` chunks (`#2603`) |
| **0.38.17** | Compaction repairs: a stored handoff is reused by its recorded `seq` range and keeps the reason a judgement section is missing (`#2591`, `#2593`); a multi-turn session cuts an oversized newest turn at steps (`#2592`); defaults move to 45 s / 12 000 chars and `doctor` reports a rail that cannot fire (`#2594`); shell exit code decides `## Blocked` (`#2595`); a read-only run gets a stall line and stops at 120 calls (`#2596`); one scrollbar everywhere and the stray `.pr-body.md` removed (`#2597`, `#2598`) |
| **0.38.16** | A delivered clip in the dashboard is capped on both axes and centred in a slot of its own: `max-height:min(52vh, 460px)`, `max-width:100%`, ratio kept, so a portrait render no longer fills the column and pushes the transcript off the page (`#2586`) |
| **0.38.15** | One-prompt sessions compact at step boundaries and `/compress` shrinks them; a provider context-overflow refusal is re-planned once and retried (or ends with the cause, estimate and next move), a quoted limit lowers the planning window, and `provider.max_tokens` is reserved before `compact_at` takes its share (`#2582`) |
| **0.38.14** | The model pill names the route that actually answered the newest turn: `GET /api/sessions` rows carry `served` from `turn_routes`, and a hop away from the session's target paints the pill amber with the answering route and model, the target in its tooltip (`#2425`) |
| **0.38.13** | The dashboard redrawn in one glass material: the session rail (ember gutter, accent row, glyph dock, switch for `Archived`), a full-width transcript with right-aligned bubbles, call cards naming the tool and the one argument it touched with a state light, the crescent mark and `⌘N`/`/` keys, the views that replace the column sharing one page shape, and header pills that follow the process without a reload |
| **0.38.12** | The terminal's `folded` is one summary row for reasoning and the phrase row for a tool call, with the command block and arguments under `full`/`^T` (`#2569`); a pick before the first turn pins its session (`#2567`) and repaints on Enter (`#2568`); tracing records go to `<state>/log/tui.log` while the frame owns the terminal (`#2566`); a block insert scrolls instead of clearing the live region (`#2570`) |
| **0.38.11** | The cache field's glyph is `↺` on every surface (`#2559`); the context bar is one continuous line again (`#2560`); the chat column's header carries the rail's toggle, the gateway's dot and the workspace toggle like the phone client, with the run's line on the controls row and `expand all thinking` disabled rather than gone (`#2561`, `#2563`) |
| **0.38.10** | The run's own line (`thinking…`, the approval wait, the steer count, ⚑ notices) moves out from under the stats strip to a reserved accent row right above the message box — the composer never moves when a turn starts or ends (`#2552`) |
| **0.38.9** | A run in flight no longer locks the dashboard's sidebar: `+ New session` and any session row answer while a reply streams, the run keeps going on the gateway and opening its session reattaches to the same log (`#2551`) |
| **0.38.8** | The transcript keeps following the run after the first long answer and on every turn after it: a scroll the page made itself (the status line appearing below the pane) no longer reads as the reader scrolling up (`#2547`) |
| **0.38.7** | One composer card with `+`, the mic and `Send` inside it, the controls row back above it with `effort` as its own picker and stats as a chip strip under the card (`#2544`), plus the voice mode fixes — one voice per turn, `blob:` media, the audio worklet (`#2543`) |
| **0.38.6** | The dashboard gets a voice mode: hold the mic to talk (16 kHz WAV captured in the page) or click for hands-free (VAD, 600 ms silence), replies spoken sentence by sentence via `POST /api/speak` (`#2538`) |
| **0.38.5** | Voice mode's first core piece: `POST /api/speak` voices any text through the `[audio] speak` route (route read from `config.toml` per request, audio bytes + the route's `Content-Type`, CSRF-guarded, 400/503/502 refusals) |
| **0.38.4** | Older tool pictures go out as their description once a request body passes 24 MB, and a 413 costs one retry planned against the cap the endpoint declared (`#2530`) |
| **0.38.3** | A big session opens at its last page (`?limit=&before=` transcript paging, scroll-up and `↑ load earlier messages`), and the flares/background sidebar buttons are styled like the other views (`#2525`, `#2526`) |
| **0.38.2** | The live context bar and effort read-out follow the session's target (`#2517`); the composer draft and its attachments belong to the session on screen (`#2519`); a message carrying attachments queues for the next turn like Hermes Desktop (`#2521`) |
| **0.38.1** | The dashboard's model read-outs name the session's target, not the configured chain: `GET /api/sessions` rows carry `target`, the stats pill paints it, and the provider/model steps take `?session=` (`#2513`) |
| **0.38.0** | The Telegram progress block gets a dial of its own — `[gateway] progress_display` is `full`, `quiet` (call rows only) or `off` (no block; the answer alone) (`#2508`) — and a block that fills rolls into a continuation message instead of dropping its oldest rows mid-run (`#2509`) |
| **0.37.19** | A dropped run stream reconnects to the same turn by its frame seq — a frozen phone tab, a network hand-off, a failed send (`#2503`) — and the model pill follows the open session's own pin across a reload (`#2504`) |
| **0.37.18** | The dashboard's live clock survives a stalled fetch — bounded requests, a dated busy guard and concurrent reads (`#2500`) — and `config set`/`unset`/`explain` reach a named route's own settings as `provider.route.<name>.<key>` (`#2499`) |
| **0.37.17** | The gateway's reachability probe sends `autoload=false` on both `/props` URLs, so it no longer makes llama-swap load the default model and evict the lane that was resident (`#2495`) |
| **0.37.16** | All 43 findings of the 0.37.15 whole-tree audit, repaired across core, gateway, web and cli (`#2448`–`#2491`) |
| **0.37.15** | `tool_search` ranks a deferred tool by the words that mean something — whole-word matching, stop words dropped unless a tool name uses them, and inverse-document-frequency weighting — instead of by how many query words its description happens to contain (`#2444`) |
| **0.37.14** | A window stated for one route no longer answers for every model (`provider.window_tokens`), the probe learns Ollama's native `POST /api/show` for the window and the `capabilities` that say a model can see, and a cache share of `99.58%` is no longer printed as `100%` (`#2438`, `#2439`) |
| **0.37.13** | A turn that spends its iteration budget answers with a summary of the work done, where it stopped and what is left instead of a bare count (`#2431`), with its own exit reason, a partial result for a delegated child, and a Continue button on the Telegram lane |
| **0.37.12** | The audit of `0.37.11`'s fixes, landed: a `/model` pick belongs to the session and survives a restart (`#2426`), a pick, a hop and a served route each leave a record (`#2425`), a reply-language prompt block for every model (`#2424`), and a shipped `eclipse-operations` skill (`#2428`) |
| **0.37.11** | Four audit findings on the core, repaired: netguard refuses the RFC 2765 IPv4-translated prefix, a CR-only `.env` parses every key, a symlinked config is written through instead of replaced, and a cgroup teardown that cannot complete re-issues the kill and says so (`#2417`–`#2420`) |
| **0.37.10** | The Telegram approval gate is drawn as an HTML card: a bold title, the arguments in a `<pre>` block with the client's copy bar, and a quote panel carrying only the summary lines neither already says (`#2413`) |
| **0.37.9** | Masked password prompts for `shell` sudo commands, stale session lock sweep on start, and restart/upgrade back lines naming version change, timing, turns affected, sessions intact, config shape, stale locks cleared and gateway pid (`#2407`–`#2409`) |
| **0.37.8** | All 22 findings of the audit-0377 delta sweep, repaired: background-job cgroup containment, bounded process table, escaped triple quotes in config walkers, redaction of JSON-escaped breaks, cassette `tool_choice`, dashboard cards/roles, tool byte caps, cron monitor netguard, verify teardown, setup profile names and plugin overrides (`#2382`–`#2403`) |
| **0.37.7** | Per-call `shell`/`script`/`execute_code` timeouts capped by `shell_timeout_secs`, `shell` background jobs with a `process` tool, and a steered message interrupting a running shell command (`#2378`) |
| **0.37.6** | A Telegram message sent mid-turn steers the run in flight instead of queueing behind it, and the dashboard's steer reaches a Telegram run (`#2374`) |
| **0.37.5** | All 57 findings of the audit-0373 whole-tree sweep, repaired, plus a per-bot Telegram Bot API root (`api_base`) and a `/model` pick that survives an agent rebuild (`#2311`–`#2369`) |
| **0.37.4** | `eclipse plugins test <tool> [args]` runs one plugin command tool outside a run with the exact stdin envelope a real call sends, so a driver that rejects it fails a one-second check instead of a live turn (`#2307`) |
| **0.37.3** | The 57 findings of the audit-0372 whole-tree audit, repaired, plus the Telegram `/model` picker marking the provider and model in force (`#2246`): runtime guards and resumed writes, config walkers, risk wrappers and redaction, compaction, tools, Telegram cards, CLI and dashboard, web shutdown, and docs/tests |
| **0.37.2** | All 78 findings of the 0.37.1 whole-tree audit, repaired, plus the default compaction rail at 70% of the window (`#2164`): runtime guard and retrim accounting, config walkers, tool redaction and wrappers, dashboard script, Telegram cards, CLI/TUI, skill installs, verification gate and docs |
| **0.37.1** | All 112 findings of the 0.37.0 whole-tree audit, repaired: runtime cycle guard and rail accounting, dashboard run lifecycle and page script, Telegram card and turn paths, config redaction/interpolation, tool caps and confinement, the verification gate, the CLI/TUI and the docs that describe them |
| **0.37.0** | The whole-tree audit's 133 findings, repaired: credentials no longer print in error sentences, the risk walk closes its wrapper gaps, tool images and memory edits go through the taint/sight checks, the config family, runtime resume path, Telegram gateway, dashboard, TUI, tools and verification gate all follow their own promises — and the docs that describe them are checked against the tree |
| **0.36.0** | The two reference modes the generation epic was missing: `generate_image` edits a picture on the source's own canvas, `generate_video` keeps a subject's identity from a `ref_image`, and `eclipse generation templates` says which graph each lane runs and exports the shipped ones |
| **0.35.17** | The generation epic: Eclipse draws pictures, renders clips and writes songs on a local ComfyUI — four lanes, the graphs as editable template files, the GPU hand-off pair — and two Telegram ordering bugs on top |
| **0.35.12** | The last seven findings of the `0.35.2` delta audit: a Telegram card whose side effects ran before its answer was on screen, a formatter that left its wrapper's children running, a trash slot two removals could choose at once, a redaction exemption a full stop could switch off, and a browser that was a second, ungated way out |
| **0.35.11** | Sixteen small repairs from the same delta audit, one commit each, a test per fix watched failing first — a guard that names the signal instead of the reason, a redactor that misses a clause, a walk with no bound |
| **0.35.10** | Six repairs to one rule: a tool answer's byte ceiling includes the sentence that explains the cut, so a capped page no longer comes back over its own cap |
Everything older is in [CHANGELOG.md](../CHANGELOG.md).

## What is next

**0.42.15 is released**: `skill_view` deduplicates identical active-window skill/linked-file loads and spills oversized outputs via `Spill` (`#3253`), and `flares` / `delegate` gain workspace-confined `files` preloading, ledger-backed edit/file telemetry, zero-edit budget nudges, and worktree-scoped LSP + `diagnostics` in `WRITE_TOOLS` (`#3240`). No shape step: this build ships **42**.

**0.42.14 is released**: 90 issues closed across seven merged PRs (`#3260`–`#3266`), completing the entire audit-0.42.9 sweep across `eclipse-core`, `eclipse-gateway`, `eclipse-web`, `eclipse-cli`, docs, skills, and test guards plus the two live dashboard steer fixes (`#3111`, `#3112`). No shape step: this build ships **42**.

**0.42.13 is released**: seven token-efficiency and output-handling fixes (`#3251`, `#3252`, `#3254`, `#3255`, `#3256`, `#3257`, `#3204`) — complete `shell` spill files without premature `SIGPIPE`, head+tail truncation with ANSI/`\r` sanitization, incremental background `process` polling, token-bounded `prune` tail protection with text-only Pass 3 gating, `html::to_text` landmark chrome stripping, and `__pycache__`-free `script` discovery. No shape step: this build ships **42**.

**0.42.12 is released**: `patch` supports atomic multi-hunk `edits: [{old_string, new_string, replace_all?}, ...]` in a single tool call (`#3242`), with all-or-nothing pre-validation, overlap and `MAX_BYTES` guards, one format pass, and one LSP sync. No shape step: this build ships **42**.

**0.42.11 is released**: an audit sweep and a cache repair, and no config key moved — three merged
batches close **29** audit findings (`#3113`, `#3114`, `#3115`, `#3116`, `#3117`, `#3118`, `#3119`,
`#3120`, `#3121`, `#3122`, `#3123`, `#3125`, `#3126`, `#3134`, `#3135`, `#3136`, `#3145`, `#3151`,
`#3152`, `#3153`, `#3162`, `#3163`, `#3195`, `#3197`, `#3202`, `#3206`, `#3207`, `#3208`, `#3216`),
and `#3245` stops the budget note and the cap summary from throwing the whole KV prefix cache away on
a run's last three turns. No shape step: this build ships **42**.

**0.42.10 is released**: a route's flare lane count comes from the profile that serves the backend (`#3238`), and six `[provider.roles]` defects go with it (`#3137`, `#3138`, `#3139`, `#3140`, `#3141`, `#3142`). The config shape goes to **42**.

**0.42.9 is released**: `#3087` adds a per-call registry (`CallCancels`, keyed by the model's
`call_id`) on the run so a `×` on one card drops that call and the rest of the batch runs on
(`Outcome::Cancelled`, `■` warn, stored in `tool_outcomes.cancelled`, with `POST /api/runs/:id/calls/:call_id/cancel`
and `Ctrl-X` as the two doors, and a delegate's `×` stopping only the child); and `#3107` turns the
rail's selection into a `Set` of ids that survives `refreshSessions`, adds a tri-state select-all
on every date heading, and separates active (weight) from selected (accent fill).

What is open is one issue, and it is filed: **yield-not-kill** (`#3109`). The `×` that 0.42.9 put
on every card and on `Ctrl-X` **kills** the call — a stopped 20-minute build is gone, not parked —
and the 0.42.9 per-call cancel design deliberately left the other operation out so `×` would not
mean two things. The background registry it would hand a running command to already exists
(`background: true` and the `process` tool, `tools_process.rs`), so the work is a transfer, not a
subsystem. Two asks wait without an issue because no reason has arrived: a config-driven
`[[provider.policy]]` table (out of scope for the `on_model_select` hook by decision — a policy
that needs configuration belongs in a plugin hook) and retiring Telegram's native adapter in favour
of its `[[channel]]` manifest, which waits for a channel plugin proven against the adapter's own
suite.

**0.42.8 is released**: a repair to 0.42.7, which shipped `#3099` and `#3103` wired but not drawn
— `drawCallLabel` appended the muted verb, the coloured target and the tail and then rewrote
`host.textContent = phrase` whenever `phrase !== verb + target + tail`, which is the normal case for
a `shell` call whose phrase is only its verb, so the folded card went back to a bare `Ran` with one
flat colour. The guard is gone and the row names its command again. No config key moves, so the
config shape does not move and this build ships **41**.

**0.42.7 is released**: five defects in one seam — the sentence a tool call reads as, and who
re-words it. Core records the phrase's argument as `present::Target`, so a folded card names its
command again (`#3099`) and the dashboard styles a muted verb beside a coloured target with no
prefix table of its own (`#3103`); a call that has returned reads in the past tense on the page, in
the chat and in the card (`#3102`); reasoning is counted in characters by one function in core,
with `thinking` and `thought` as the verb (`#3101`); and `process`, `web_search` and the three
`generate_*` tools have a phrase instead of their bare id (`#3100`). No config key moves, so the
config shape does not move and this build ships **41**.

**0.42.5 is released**: the dashboard's tool card is the phone's card — a phrase line over the tool
name, the verdict beside it, the copy glyph on the header row — and the glyph copies the raw
arguments the row was built from rather than the summary the header drew (`#3085`, `#3088`); the
risk classifier reads `-delete`/`--delete` as their own token, so `gh pr merge … --delete-branch`
no longer parks a turn on the approval card (`#3089`). No config key moves, so the config shape
does not move and this build ships **41**.

**0.42.4 is released**: three dashboard defects on the pane that opens when the browser reattaches
to a turn in flight, and no config key moves, so the config shape does not move and this build ships
**41**. A reattached pane reads the page that ends at the run's own message instead of the newest
page, so a run with fifty rows behind it opens on its history rather than on an empty screen
(`#3080`); the `↑ load earlier messages` row pages there because the guard gates on ownership rather
than on idleness (`#3081`); and a turn parked on an approval stops its spinner, says so in this
surface's words naming the `n waiting` press, and refuses a steer instead of queueing it for a step
that is not coming (`#3082`).

**0.42.3 is released**: the last three enhancements the roadmap had open, and none of them needed
a setting, so the config shape does not move and this build ships **41**. A policy can pick a
turn's route (`#3000`) — a seventh `LoopHook` event, `on_model_select`, asked once per turn before
the request is planned, with a pin winning, the hop not sticking, and `turn_routes.hop_kind`
saying `policy` rather than `fallback`. A chat lane is a plugin manifest (`#3066`) — a
`[[channel]]` entry names a process, `channel::lane_turn` runs the turn in the lane's own
conversation, and `eclipse-gateway` is untouched with its 203 tests passing. `#3017`'s last two
halves are proved rather than built: a `memory add` fact reaches the next turn's prompt end to
end, and compaction never forks a session, so there is no lineage to dedup.

**0.42.2 is released**: the last two dashboard defects the 0.42.1 sweep left open, and neither
needed a setting, so the config shape does not move and this build ships **41**. The tools pane's
NAME column stops collapsing — the shared name rule breaks with `break-word` instead of `anywhere`,
which was making the cell's min-content one character and letting `table-layout:auto` shrink the
column to 54 px and hand the width to the description, so all 146 registered names wrapped into
vertical stacks (`#3073`); and the approvals pill says `smart`, the one word every terminal surface
says, in place of the `judged` that survived `#3045` because the web crate was not in that commit
(`#3072`).

**0.42.1 is released**: three of the six issues the 0.41.21 sweep left open, and the gate defect they surfaced — no new setting in any of them, so the config shape does not move and this build ships **41**. `/compress` is per session: the process-wide `AtomicBool` became a per-session map, `eclipse-web` refuses it with no session open, and the TUI and REPL arm their own session so `/new` and `/resume` start disarmed (`#3067`); the forced flag also stopped being permanent — `Forced::Armed` is spent once and `context::plan_pinned` keeps that frontier from then on, so the drop is a fixed point and the prefix cache stays hot. The Tools view joins every dock and per-table selector list its siblings were in, gets a masked-SVG wrench, and colours its word-carrying state cell through a `data-state` attribute `renderTools()` stamps beside the word (`#3068`). The rail's project chip is drawn only when two distinct non-NULL workspaces make it able to hide a row, clears its own filter when it goes, and names the count in its tooltip (`#3069`). And `tui::toollog`'s offload test pins `$ECLIPSE_HOME` as well as `$HOME`, because the documented PC1 gate recipe sets it and `home_root` prefers it (`#3061`).

**0.42.0 is released**: the 0.41.21 issue sweep — 63 open audit issues worked in waves on one branch, 59 fixed here and three left half built with what is left named on the issue. The config shape goes to **41**, carrying the five settings the fixes needed: `[tools] always_allow` (`#2996`), `[provider.roles]` (`#3007`), `[tools] script_allow` (`#3013`), `[skills] dirs` (`#3012`) and `[agent] turn_timeout_secs` (`#3015`). `doctor --repair <area>` re-probes an area and writes nothing (`#3006`); `eclipse_core::tools_view` is one registry walker behind both the CLI and the dashboard's tools pane (`#2997`); a script takes a timeout and lives in a subdirectory (`#3013`); a skill whose `requires:` cannot be met is dropped from the index (`#3012`); a cron job caps its own turns (`#3004`); a shortened tool result is replaced by its digest (`#3005`); the dashboard exports, bulk-acts and tags sessions (`#3016`); the redactor reaches tool arguments and the prompt as well as the result (`#3011`); a session records the project it ran in (`#2994`).

**0.41.20 is released**: the 0.41.8 TUI behaviour lane is finished — 27 issues across four PRs — with ten batched audit fixes and the last CLI edges beside it. `/help` opens a bordered page that pages rather than printing thirty-three rows off the top (`#2925`); an approval card is settled by the frame that draws it, so the answer key stops leaking into the composer (`#2923`); a turn cut off by Ctrl+D reads `1 turn (interrupted)` instead of `no turns` (`#2932`); a terminal that never answers the cursor-position query gets a sentence and exit 1 instead of a panic (`#2933`); a streaming reply stops dropping a line out of its own window (`#2909`) and a table split across a chunk is handed over whole (`#2905`); the summary row promises the echo `^T` will actually give it (`#2910`); `/compress` on an empty session says there is nothing to compact (`#2927`); and the transcript-scrolling finding closed on its documented answer — the interface never enters the alternate screen, so the terminal's own scrollback is the scrollback (`#2906`). Config shape does not move (**40**).

**0.41.19 is released**: seventeen issues off the 0.41.8 minor pile in three merged batches, and #2981 — the calmer tool transcript. `md::code_spans` is public, `highlight_lines` wraps it per line and `Lang::from_path` names a language from a path, so the dashboard and the TUI colour one tool body from one core table; under `tool_display = folded` a dashboard card no longer opens itself and carries `+N`/`−M` in the palette's own two colours, and the TUI row carries the same counts with its unfolded body tokenized. The rest of the pile: an atomic `/yolo` toggle (`#2793`), a set-but-empty variable (`#2778`), a mid-tool failure recorded as an interruption (`#2801`, `#2802`), a `setup.json` this build cannot read refused rather than wiped (`#2791`), a redacted download error (`#2777`), a `bootstrap` that no longer moves the verdict (`#2837`), and `edition.workspace = true` read from its own manifest (`#2843`). Config shape does not move (**40**).

**0.41.18 is released**: four issues off the 0.41.8 minor pile — the test-guard quartet, one per file. `heading_issues` now reads every issue group on a `### ` heading line (`#2874`) and `shape_steps` every shape claim in a section, wrapped or not (`#2875`), so the `docs_claims` gate sees a duplicate it used to drop. `cancel_reach.rs`'s header no longer claims a `delegate` child it does not test — that proof is `tools_delegate::tests::a_cancelled_parent_stops_the_child_run` (`#2876`) — and the per-path lock test handshakes on a `Notify` permit instead of a fixed 20 ms sleep (`#2877`). Config shape does not move (**40**).

**0.41.17 is released**: nine issues off the 0.41.8 minor pile, taken by file. `budget_summary` now handles a describe route that cannot answer — a failed summary call, not a dead turn — and plans its own request with the note for what it dropped and the body-budget pass (`#2763`); a pick probe that came back silent marks the key it asked (`#2881`); `set_last_verdict` will not walk a stored verdict backwards and refuses a session that is not there (`#2803`); and the prose the audit caught out of step — the `tool_changes` column, the command count, the precedence rule, `/reasoning` durability and two `TODO.md` entries — is fixed (`#2806`, `#2863`, `#2864`, `#2865`, `#2860`, `#2861`). Config shape does not move (**40**). `budget_summary` now handles a describe route that cannot answer — a failed summary call, not a dead turn — and plans its own request with the note for what it dropped and the body-budget pass (`#2763`); a pick probe that came back silent marks the key it asked (`#2881`); `set_last_verdict` will not walk a stored verdict backwards and refuses a session that is not there (`#2803`); and the prose the audit caught out of step — the `tool_changes` column, the command count, the precedence rule, `/reasoning` durability and two `TODO.md` entries — is fixed (`#2806`, `#2863`, `#2864`, `#2865`, `#2860`, `#2861`). Config shape does not move (**40**).

**0.41.16 is released**: four issues off the 0.41.8 minor pile and the one major that was still open. `report_route` now reports the model that is answering (`#2760`), the window probe files under the key it asked and a pinned probe leaves the process-wide atomic alone (`#2761`), and a resumed tool result carries its row `seq` (`#2762`). Stream ingestion reads every reasoning carrier a backend uses — `reasoning_content`, `reasoning`, `reasoning_text` and `reasoning_details` — and moves an inline `think` block out of the answer into reasoning (`#2971`). Config shape does not move (**40**).

**0.41.15 is released**: `develop` is deleted and the tree runs on one long-lived branch. Every topic branch lands on `main` by a pull request, the `from-develop` check and the develop ruleset are gone with the branch, `Track::Develop` / `DEVELOP_LATEST_URL` / `install.sh`'s checkout-switching block are removed, and `update.track` accepts `release` alone — a file still carrying `track = "develop"` fails to load rather than falling back to the release track in silence. Config shape goes to **40**, with the starter key set unchanged. The stable path is the release tarball or crates.io; `main` is bleeding edge.

**0.41.14 is released**: the first runtime batch of the 0.41.8 minor pile — six findings in `crates/eclipse-core/src/runtime.rs`. A hopped run now reserves its reply and decides its vision from the route that answers (`#2759`, `#2758`), a model-only pin on a named route is no longer called the default route (`#2757`), the warm-cache gate weighs the planned request (`#2756`), a call whose answer moves is not a repeat of itself (`#2755`), and a resumed call records the change of the row that ran rather than the transcript's (`#2754`). Config shape does not move (**39**).

**0.41.13 is released**: the second batch of the 0.41.8 minor pile, taken by file — three findings in the TOML and `.env` text editing of `crates/eclipse-core/src/config.rs`. A padded TOML header is its section again (`#2786`), a value drops its trailing comment and reads a literal string (`#2787`), and a `.env` save replaces the line the parser actually reads (`#2788`). Config shape does not move (**39**).

**0.41.12 is released**: the first batch of the 0.41.8 minor pile, taken by file — three findings in `crates/eclipse-core/src/config.rs`. A named route carried the `[provider]` table's `approver`, `title` and `judge`, which no route has any use for (`#2785`); the `context.handoff_chars` floor refusal quoted a default of 6000 while the build ships 12_000 (`#2789`); and `global_context_dir`'s doc contradicted its body (`#2790`). Config shape does not move (**39**).

**0.41.11 is released**: a repair release for the full-screen interface — the six remaining majors from the 0.41.8 TUI behaviour audit, each reproduced with real keystrokes in tmux before and after. Typing at the startup banner echoed onto it and lost the Enter, because the banner is drawn before the interface takes the terminal and crossterm reads the tty's canonical `\n` as `Ctrl+J` (`#2901`); a resize wiped the visible transcript and left the composer and read-out floating above dead rows, since the inline viewport's origin is computed once from the cursor (`#2907`, `#2929`); the approval card cut a long command to one line, hiding the trailing flags and the path the decision is made on (`#2917`); `/clear` was a silent no-op because `terminal.clear()` on an inline viewport clears from its own origin down (`#2924`); and a stop pressed mid-stream dropped every token already on screen, because `reply.content` does not exist until the request finishes (`#2931`). Config shape does not move (**39**).

**0.41.10 is released**: a repair release — six issues from the 0.41.8 behaviour audits, four of them in the dashboard's markdown renderer. A nested list item drew as `md-li-NaN` because a `LineKind::ListItem { depth }` is a struct variant and the page read its payload as a number, so every level sat at 0 px and a wrapped line snapped back to the margin (`#2886`); a ragged table scrambled every following cell diagonally, because a `display:contents` row has no box to end at and the browser placed the next row's cells in the free columns (`#2887`); a wide table never scrolled and crushed fifteen columns into 17 px vertical letter-strips (`#2889`); and a markdown link was an underlined span with no `href` — the validated target now rides on the label's spans and the page emits a real anchor (`#2891`). Also: a second click on the attach `+` closed the menu and immediately reopened it, because `e.target !== plus` compared the button's own `<path>` (`#2895`), and a free-text answer typed at a question card without `e` first was swallowed until an `e` opened the box, so `custom_region_eu` reached the model as `gion_eu` (`#2920`). Config shape does not move (**39**).

**0.41.9 is released**: a repair release — sixteen issues from the 0.41.8 whole-tree audit and the `plugins --json` index warning that was closed but had never shipped. The password leak (`#2764`) is the one that mattered: a compound command starting with `sudo` still took the secret flow, so the plaintext password reached the stdin of the shell that ran the substitution. Alongside it: the protected tail of a short history (`#2847`), a disabled token rail that acted as a zero budget (`#2849`), a quoted `-c` flag that hid a destructive command from the approval gate (`#2765`), a verify recipe that could inherit a credential-shaped variable (`#2835`), an index that could name a local path — which uncovered that an index-resolved `git:` install had never worked at all (`#2810`), a targeted `/stop@bot` dropped in a multi-bot lane (`#2813`), a multiline string closed on the first three quotes of its closing run (`#2782`), and an overlay clear that answered 200 while the base value came back (`#2818`). Config shape does not move (**39**).

**0.41.8 is released**: a repair release — a pinned session's run now learns its own route's
context window before its first turn, so the stats row no longer reads `no budget` after a gateway
restart and compaction has a window to take its share of (`#2750`). Config shape does not move
(**39**).

**0.41.7 is released**: a repair release — a GFM pipe table was drawn as a block of text with pipes
in it on every surface, and is now columns: a grid in the dashboard, padded columns in the interface
and the printer (`#2746`). Config shape does not move (**39**).

**0.41.6 is released**: a one-line repair — the model and effort pickers dropped their menus down
over the composer, because `#2717` put the two pills back on the controls row but their menus were
still anchored to the pill's top edge; they now hang from its bottom edge, the rule `#cmdmenu` and
`#attachmenu` already use. Config shape does not move (**39**).

**0.41.5 is released**: the markdown parser four surfaces draw from learned GFM tables, nested
list depth, backslash escapes and a real emphasis pass (`#2718`–`#2725`); the dashboard's notice
button opens its session again and the model and effort pills are back on the controls row
(`#2716`, `#2717`); an upgrade asks `doctor` about the install it just produced and raises a notice
when it finds something (`#2715`); `eclipse tools list` says what each schema costs in bytes and
`docs/TECHNICAL.md` documents the measured `defer-heavy` sets (`#2714`); and a plugin index lets a
plugin be found, searched and installed by name (`#2713`). Config shape does not move (**39**).

One thing remains open and it is not started: nothing checks that the four crates on crates.io
match the newest tag. 0.41.5 was published by hand (`cargo publish` for `eclipse-core`,
`eclipse-web`, `eclipse-gateway` and `eclipse-cli` from a checkout at the tag) and proved with
`cargo install eclipse-cli --version 0.41.5`; the gap that let five releases slip
(0.37.11–0.37.15) is still a gap — no check compares `max_version` on the registry with the tag.

The Android twin caught up with the same release (eclipse-android PR #149): pipe tables, nested
list depth and emphasis as flags on the span, matching `md.rs`.

**0.41.4 is released**: a session that had written files opened in seconds instead of instantly —
each stored `write_file` row re-ran a `git diff` over the whole snapshot to draw its diff, and drew
it from the file as it is now rather than as the call left it. A `tool_changes` table keeps the rows
beside the verdict, and `Checkpoints::diff` seeds its index with one path instead of the whole tree
(`#2709`). Config shape does not move (**39**).

**0.41.3 is released**: the notices feed — a failed cron job and a turn that died mid-tool are
now said without being asked, through `eclipse_core::notice`, a `notices` table, `/api/notices`
and `POST /api/notices/ack`, the dashboard's Notices pane, `eclipse notices` and the terminal's
read-out (`#2705`). Config shape does not move (**39**).

**0.41.2 is released**: how a turn ended is recorded with the session instead of being re-derived
per front — `eclipse_core::verdict` turns the run's own ending plus the transcript's newest row
into one word, `sessions` gains a `last_verdict` column, `/api/sessions` carries it, and the
dashboard row, `eclipse sessions list` and the Android app all draw the same word (`#2701`).
Config shape does not move (**39**).

**0.41.1 is released**: every session row in the dashboard named the model and effort its last
turn actually used, and opening the session continues on exactly that — `turn_routes` gains an
`effort` column recorded from the dial that built the request, `session_effort` makes the level
per-session and durable, and `resolve_session_target` resolves `pin > last recorded turn > lane pick
> chain head` (`#2697`). Config shape does not move (**39**).

**0.41.0** was released: the last two of the context-hygiene batch — a warm prefix cache defers a
compaction and says so (`#2684`), and a picture's price is learned per `endpoint|model` (`#2686`).
Config shape **39**. That closes the six-issue batch; nothing from it is left open.

**0.40.0** was released: the second rail — `context.max_messages` is a ceiling on how many messages
one request may carry, beside the token rails (`#2688`). Config shape **38**.

**0.39.0** was released: three of the six context-hygiene issues — a tool answer past
`tools.max_output_bytes` is spilled to a file the cut text names (`#2685`); an over-budget picture
is re-encoded smaller before its pixels are given up (`#2687`); and a deterministic prune shortens
old tool results before the planner compiles the middle away (`#2683`) — config shape **37**
(`context.prune`). The other three of that batch shipped later: the message-count rail in 0.40.0
(`#2688`), the warm-cache gate on compaction and the learned price per picture in 0.41.0
(`#2684`, `#2686`).

**0.38.20** was released: the whole-tree `audit-0.38.19` batch — 64 findings fixed and closed, plus
the two filed while the batch ran. A shell command before `sudo` no longer receives the password;
route health is read-modify-written under one lock; the TUI readout and the dashboard's model
picker follow the session's pin; the dashboard gains one clipboard helper and a copy verb on every
text surface; and the docs stop recommending `git` and `find` as allowlist entries. No feature and
no new key — the config shape does not move (**36**).

**0.38.19** was the repair release in three parts: `context show -s` prints what fills the window
(tool specs, history, system prompt, with shares) rather than only how full it is;
`shell_allowlist` refuses to load when it names an interpreter or any other program whose flags are
a command; and a route that failed stays benched across runs, in a new `route_health` table — config
shape **36** (`provider.soft_trip_after`, `provider.cooldown_secs`).

**0.38.18** was the delivery release: a file a reply handed over on its `MEDIA:` line is served
wherever its lane wrote it, and the download route's 64 MiB refusal names the streaming route the
Android app now fetches a delivered clip from — config shape unchanged at **35**.

**0.38.17** was the compaction and release-hygiene release (`#2591`–`#2598`), **0.38.16** the
dashboard clip fix (`#2586`), **0.38.15** the one-prompt compaction fix (`#2582`), and **0.38.14** the
model-pill fix for fallback hops (`#2425`).

0.38.13 remains the dashboard's design release: the dashboard wears one material from the rail to the composer — the
session rail redrawn (glass header, one accented `New session`, `⌘N` and `/` as real keys, an
`Archived` switch, an ember gutter for a running session, a glyph dock), the chat column edge to
edge with right-aligned user bubbles, a call card that names the tool and the one argument it
touched with a state light and the tool's own count, reasoning folds as the same glass card, the
views that replace the column (`flares`, bots, scheduled jobs, MCP servers, problems, background
runs) and the settings dialog sharing one page shape, the mark redrawn as a crescent in the SVG
masters and `build_logo.py`, and the header pills (gateway dot, version, effort, model) live
read-outs the dashboard's own tick refreshes — config shape unchanged at **35**.

What is left is the open queue on GitHub — `gh issue list -R mmhorda/eclipse --state open` — plus the
tails each milestone in [HISTORY.md](HISTORY.md) records; nothing in this file is a plan for work
already shipped.

### Later — asked for, not scheduled

Nothing here has a design yet; each is a request kept so it is not lost in a chat log.

The browser was the last entry here and is no longer: it landed for 0.35.0 as five `browser_*`
tools over a container's DevTools port (decision 23). What is left is the open issues on GitHub —
`#3109` (yield-not-kill) is the only one.

### The tails

Each milestone's `state` section in [HISTORY.md](HISTORY.md) lists what it deliberately did not
deliver, and every gap it named has since closed — the 0.42.0 sweep took sixteen and 0.42.3 the last
three. Read the section that matches the subsystem before deciding a tail is done; the table at the
top of that file says, row by row, which issue closed it and in which release.

Three roadmap asks were filed and never scheduled at the time — write-capable flares,
`shell_isolate` cgroups and a chat-bot adapter — and all three have since shipped; what each left
open is in [HISTORY.md](HISTORY.md) with the rest of the sweep.

## How a round is done

One branch, one topic, one pull request. `main` is the one long-lived branch and takes no direct
push; a change is a short-lived branch (`feat/…`, `fix/…`, `docs/…`, `chore/…`) and a pull request
into `main`, merged once `verify` is green. There is no integration branch under `main` — a topic
lands there and that is what the next release is cut from.

1. Read the issue, then the code at the line it names. An issue that quotes a line is a claim to
   check, not a fact.
2. `cargo fmt --all` before every push — it is part of the gate, and `cargo test` alone hides it.
3. `./verify.sh` — fmt, clippy `-D warnings`, build, tests. CI runs the same file.
4. A behaviour change ships with its docs and a test named as a sentence, in one commit:
   `USER.md` for behaviour, `TECHNICAL.md` for internals, this file for plan.
5. Close the issue by hand with the commit hash. A push does not close it.
6. Report once, at the end, naming the issues.

**A config key is a shape change.** Bump `CONFIG_VERSION`, write the next
`crates/eclipse-core/tests/fixtures/starter-v<N>.keys` (a *sorted* list), and update every env-var
list and piped `setup` answer in the same commit — `tests/config_shape.rs` fails otherwise. Without
the bump the file's stamp says the new shape is the old one, so `config migrate` prints `N -> N` and
`doctor`'s "written for shape vN" warning cannot fire; 0.16.0 shipped `[search]` that way (`#702`).

**Batching is a cost decision, not a style.** One issue per pull request costs ~3 minutes of CI plus
an update-branch. Group by the file an issue names — but run the workspace suite, not `-p
eclipse-core`, if the change touches `choices()`, `about()` or anything the dashboard test reads.

## Cutting a release

A version that skips a step is a version that lies. **Two numbers on this page are re-read off the
tree, never edited:** `grep -n '^version' Cargo.toml` and
`grep -n 'CONFIG_VERSION' crates/eclipse-core/src/config.rs`. The workspace version and the
`CONFIG_VERSION` line in *Where we are* move in the same commit as the release — editing the previous
number in a document instead of re-reading it is how this page came to describe 0.30.0 while the tree
was at 0.31.5.

In this order:

1. `chore(release): X.Y.Z` on a branch off `main` — the workspace version in `Cargo.toml` with the
   four internal pins (the CLI and the web crate on `eclipse-core`, the gateway on both), `Cargo.lock`,
   and the dated `CHANGELOG.md` section. Merge into `main`.
2. Tag that merge commit `vX.Y.Z` and push the tag. `release.yml` refuses a tag that is not an
   ancestor of `origin/main`, or one whose version disagrees with `Cargo.toml`.
3. Wait for the workflow to attach the tarball and `SHA256SUMS`.
4. `cargo publish` in dependency order — `eclipse-core`, `eclipse-web`, `eclipse-gateway`,
   `eclipse-cli` — and read the four versions back off crates.io.

`eclipse upgrade` follows `origin/main`, so a tag anywhere else is artefacts without an upgrade,
which is what the workflow's ancestor check exists to refuse.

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
13. **Compaction defaults are 0.70 / 6 turns / 12 000 chars, judge 45 s.** (Amended in 0.37.2 from 0.85:
    `context.compact_at` moved to 0.70 because the estimate rail ran above the real token budget; amended
    in 0.38.17 (`#2594`): `handoff_chars` moved from 6 000 to 12 000 and `judge_timeout_secs` from 20
    to 45, because a 574-message drop already projected to ~5 750 characters before the judgement
    section and a local thinking judge needed more than 20 s to answer.) The 20-turn tail was Max's 2026-11-29
    decision, held open until 22d had numbers from Eclipse's own sessions. It has them (2026-12-09):
    session `1796819126949-1689556-0` reached 286K of a 328K window at 87% with nothing compacted,
    and after a manual `/compress` — 12 turns and 222 messages replaced by a 5 933-char handoff —
    it was still 234K, because the twenty newest turns were 175 519 estimated tokens on their own
    (turn 27 alone: 74 552, from twelve tool calls). That session's last six turns are 34 558. The
    rail and `handoff_chars` stay: 0.70 is where a person notices, and 6 000 chars of handoff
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

20. **A conversation's lineage is its `origin`, not a column.** Decided 2026-12-12 for `#1728`, after
    the fact was checked rather than assumed. Compaction describes a trimmed middle into the
    session's own `memory` row and never forks the transcript, so a session compressed twice is one
    `sessions` row already and the duplicate "lineage dedup" was written to catch cannot exist. The
    only lineage the store holds is the prefix on `origin`: `subagent:<parent>:<route>` for a
    delegate's child, `flare:<run>:<n>` for a flare worker. The archive listing therefore groups hits
    by that root — a child's rows spend the parent's three-row budget, a run's workers spend the
    run's — and no `parent` column, fork or second conversation id is added.

21. **The setup record is a state file, not a config key.** Decided for `#1726`: what each probe
    answered at setup time lives in `<state>/setup.json` — one entry per connection, merged on the
    connection name — because it is bookkeeping nobody would set by hand. A config key would have
    made "we remembered what the probe said" a shape change with a `CONFIG_VERSION` bump, a starter
    fixture and a migration step, for a value with no legitimate human author. The file records
    *setup time* and says which day it is from; it never claims to know a machine's present state,
    and neither `config check` nor `doctor` re-probes to find one.

22. **`docs` is a tool with a citation check, and no config key.** Decided for `#1729`. A tool, not a
    skill index, because the issue's own done-when asks for an answer *checked against the tree* and
    an index is prose nothing can check; the mechanism is `check`, which resolves a `path:line` and
    its quoted words and flags the citation the tree does not hold instead of serving it. No key,
    because it reads two fixed places — `<config>/docs` and the checkout `install.json` records —
    the same shape as `session_search` and `skill_view`: a `Policy` here would have an `ask` with no
    useful answer, so the config shape stays **26** and this release's one shape move belongs to the
    browser alone. What `check` does not do is judge the inference: a citation that holds is a
    sentence the tree does not contradict, not a proof of the mechanism it was cited for.

23. **The browser is a client for a container, and one `[tools] browser` key covers all five verbs.**
    Decided for `#1725`. The transport is Chrome's DevTools protocol over a websocket, because that
    is what a self-hoster's browser already speaks — nothing is bundled, nothing is installed, and an
    empty `[browser] url` is a build whose model is never told a browser exists. Four things this
    decision fixes that a later reader would otherwise re-open:

    - **One policy key for five tools.** The question being answered is whether an agent may drive
      the browser you are logged into, not whether "click" is safer than "type"; five keys would be
      five ways to half-enable one capability, and `type` without `click` is a browser that cannot
      log in. `ask` by default, like `fetch` and `search`.
    - **The configured host wins over the printed one.** `/json/version` answers a
      `webSocketDebuggerUrl` built from the `Host` header it was asked with, so a container names
      itself `localhost` or a container name — right about itself, wrong from anywhere else. The
      path comes from the browser, the scheme and host from `[browser] url`.
    - **One connection per call, nothing held.** No shared socket, no lock, no reconnect state: a
      navigate and a read are two handshakes, which a LAN makes cheap, and a cancelled run leaves
      nothing behind. The page persists because the browser keeps it.
    - **The probe is `config check`'s, not `doctor`'s.** `config check` dials `/json/version` and
      says whether it answers (a `warn`, and a `--strict` failure, when it does not); `doctor` names
      the address and stays instant. This is the one row in `config check` that asks a machine
      rather than comparing the file — recorded here because it looks like a contradiction of
      decision 21, and is not: the record is a fact about setup time that nothing re-checks, while a
      `[browser] url` is a setting whose whole value is that something answers now.

    `#1749` added a second transport without moving the decision: a Firefox build — camoufox, the
    anti-detection container — speaks Juggler and publishes no DevTools port, so the client also
    speaks that container's own HTTP API, and `/health` answering `engine: camoufox` is how the
    transport is **discovered**. Still no `backend` key, still one policy, still nothing held
    between calls. What changed is that "a browser container" is no longer a synonym for "a
    Chrome-family container", and an endpoint that speaks neither now answers with one sentence
    naming both instead of a raw 404.

## If this session is dead

The tree is `/mnt/sandbox/projects/eclipse` on the shared mount, and GitHub has everything that is
committed — a copy is a `git clone`. Check `git status -sb` and `git log -1 --oneline` first, then
`gh issue list -R mmhorda/eclipse --state open`. If nothing is open, the queue is *What is next*
above and nothing else.

Conventions to keep: `fmt` + `clippy -D warnings` clean, every new behaviour with a test named as a
sentence, docs updated in the same commit, conventional commit messages, and a push so nothing
lives only in a session.

## The archive

[HISTORY.md](HISTORY.md) — the milestone record, the audit sweep, and `eclipse verify`.
[docs/USER.md](USER.md) — how it behaves today. [docs/TECHNICAL.md](TECHNICAL.md) — how it is built,
and why it is shaped that way. [docs/RIG-STUDY.md](RIG-STUDY.md) — the gap analysis against rig.rs
that M9–M15 came from.
