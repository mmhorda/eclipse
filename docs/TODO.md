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

- **0.33.0**, dated **2026-12-12** — **beta**; tagged on `main`, with the crates published from the
  tag (crates.io is the record of what is published).
- **MSRV 1.95** (`rust-version` in `Cargo.toml`); `fmt` + `clippy -D warnings` clean, and CI green on
  both jobs — `verify` running `./verify.sh`, and MSRV compiling every target — for every push.
- **Config shape v26** (`CONFIG_VERSION` in `crates/eclipse-core/src/config.rs`), so `config migrate`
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
scripts, `execute_code`, deferred tools, structured output, scheduled jobs and flares; shell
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
| **0.30.0** | The front decides who answers: a Telegram lane holds a pointer per chat, `origin` becomes provenance rather than routing, and `-s` refuses an id the store does not hold |
| **0.29.2** | `/new`'s confirmation is one row rather than a card, and the read-out that replaces it is a message with no token to delete |
| **0.29.1** | The Telegram lane's `/new` confirmation and welcome card are drawn in the lane's own grammar, and the welcome stops offering a model step |
| **0.29.0** | The audit sweep: 82 fixes and one critical — an upload name that could traverse, `javascript:` in a link target, a password redaction refused to parse, the parent's whole environment reaching `/bin/sh -c`, and a `[[hook]]` that ran unasked |
| **0.28.5** | A file a turn was handed is one the agent can open; a drop is routed by kind; the store lives under the workspace; the pane previews and writes behind `[web] files_write`; a retain that times out no longer reads as an outage |
Everything older is in [CHANGELOG.md](../CHANGELOG.md).

## What is next

**0.31.5 is released.** What is next is the open list on GitHub — the backlog is the open issues, and
this file names neither a range nor a count of them — then the design notes below and the tails. The
next release is cut once that list is empty, and the number it carries is Max's call.

**A run knows what its own edit broke** (`#1620`): the project's declared `build` command, run by a
`diagnostics` tool the model can call and once more at the end of a run that wrote files, reporting
only the errors and warnings located in the files that run wrote, errors first and bounded, with a
20-second budget on the run-end rung so a turn never waits for a compiler. The findings come from
the bounded tail of the build's output. `[tools] diagnostics` is `allow` by default; `deny` turns
off both rungs, and the command still needs the consent `[tools] shell` already gives it. The shape
is v22 for the new key. What is left of the trio is the language server (`#1621`), which reuses this
sanitizer and is a second opinion on top of the CLI check, not a replacement for it.

**A language server's opinion, on the edit** (`#1621`, both halves): `crates/eclipse-core/src/lsp/`
speaks LSP by hand — `Content-Length` framing, the handshake with `initializationOptions` passed
through verbatim, full-text document sync, `publishDiagnostics` routed per URI, the server→client
requests answered (`workspace/configuration` with nulls, because `rust-analyzer` publishes nothing
until it gets one), sibling worktrees as separate roots, a multi-root server *attached* rather than
spawned twice, a broken set that names a failure once, and idle clients reaped on a timer. On the edit,
`write_file` and `patch` hand the pre- and post-write text to a hook **after** the edit lock is
dropped; it spawns the check and waits for the verdict for at most `wait_timeout` (80 ms), so a fast
server's answer rides in the edit's own result and anything slower is delivered on the next tool
result or the turn's closing note. Only the difference against the pre-write verdict is reported, a
second edit of one file inherits the first's baseline and replaces its note (reported once), and the
block is `diagnostics`'s own fence and sanitizer with a language server's header. `[lsp]` is shape
v23, `enabled = false` ships and is a complete no-op — the test asserts no process starts — and
`doctor` lists found / absent / broken with the timeout each cost. `wait_mode = "deferred"` is the
zero-cost mode; `inline` is the 80 ms one, and that is the whole trade.

**Formatting is on the edit now** (`#1619`): `write_file` and `patch` run the project's own `format`
command from `.eclipse/environment.json` — or the built-in table, for a project whose files say it
wants one — under the edit lock, before the sentence, and the sentence says what moved. A formatter
never fails an edit. `[tools] format` (`auto`/`off`) turns it off, and the recipe's `format: []` opts
one project out; the shape is v21 for the new key. What the next round has to decide is whether the
built-in table grows (Ruby, PHP, Kotlin) or waits for a project to ask.

### Later — asked for, not scheduled

Nothing here has a design yet; each is a request kept so it is not lost in a chat log.

- **The browser.** The one auxiliary still missing: `[vision]`, `[search]` and the `[audio]` routes
  are in, and what is left means no clicking, no logging in and no reading a page that is not served
  as text. The shape is a client for something a self-hoster
  already runs (a browser container), so it is a tool plus a connection, not a new dependency.
- **The setup wizard.** `config init` as a walk-through that offers the local option first, probes
  each connection it is supposed to have, and records the result so `config check` can report drift
  later — not a file with commented keys and a hope. A connection that cannot be reached is said out
  loud at setup time, not discovered mid-task.
- **The rest of `session_search`, Hermes-shaped.** Lineage dedup (a session compressed twice is one
  conversation, not two), demotion so an automation source cannot starve the user's own sessions,
  adaptive hydration, and a browse-recents shape. Each is a ranking refinement on a mechanism that
  exists.
- **Eclipse knows how to use and extend Eclipse.** A `docs` tool, or an index over the docs tree,
  that answers "how does X work here" against the shipped tree — and checks the answer against the
  tree rather than trusting prose. Needs a shape decision (tool vs skill index) first.

### The tails

Each milestone's `state` section in [HISTORY.md](HISTORY.md) lists what it deliberately did not
deliver. Those lists are the real backlog: a milestone that left something
open still left it open when nothing later claimed it. Read the section that matches the subsystem
before deciding a tail is done.

Three roadmap asks were filed and never scheduled — write-capable flares, `shell_isolate` cgroups,
a chat-bot adapter. They are in [HISTORY.md](HISTORY.md) with the rest of the sweep.

## How a round is done

One branch, one topic, one pull request. `develop` is the integration branch and `main` is what is
released; neither takes a direct push. A change is a short-lived branch (`feat/…`, `fix/…`,
`docs/…`, `chore/…`), a pull request into `develop`, and a merge once `verify` is green; `main` moves
only by a pull request from `develop`.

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

1. `chore(release): X.Y.Z` on a branch off `develop` — the workspace version in `Cargo.toml` with the
   four internal pins (the CLI and the web crate on `eclipse-core`, the gateway on both), `Cargo.lock`,
   and the dated `CHANGELOG.md` section. Merge into `develop`.
2. A pull request `develop` → `main`, merged with a **merge commit** — the branch policy refuses
   anything but `develop` or `hotfix/*`, and a squash loses the shared history.
3. Tag that merge commit `vX.Y.Z` and push the tag. `release.yml` refuses a tag that is not an
   ancestor of `origin/main`, or one whose version disagrees with `Cargo.toml`.
4. Wait for the workflow to attach the tarball and `SHA256SUMS`.
5. `cargo publish` in dependency order — `eclipse-core`, `eclipse-web`, `eclipse-gateway`,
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
13. **Compaction defaults are 0.85 / 6 turns / 6000 chars.** The 20-turn tail was Max's 2026-11-29
    decision, held open until 22d had numbers from Eclipse's own sessions. It has them (2026-12-09):
    session `1796819126949-1689556-0` reached 286K of a 328K window at 87% with nothing compacted,
    and after a manual `/compress` — 12 turns and 222 messages replaced by a 5 933-char handoff —
    it was still 234K, because the twenty newest turns were 175 519 estimated tokens on their own
    (turn 27 alone: 74 552, from twelve tool calls). That session's last six turns are 34 558. The
    rail and `handoff_chars` stay: 0.85 is where a person notices, and 6 000 chars of handoff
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
