# Rig study — what rig.rs has that we do not

Read on 2026-11-28 from the published docs (`rig.rs/docs`). Read in full: every Core
Concepts page (agents, agentrunner, runs, hooks, memory, tools, streaming, observability,
recording, testing, error handling, chains, extractors, loaders), plus architecture, MCP,
model routing, multi-agent systems, the local-model and OpenAI provider pages, and the FAQ.
Not read: the tutorial guides (RAG, Discord bot, CLI chatbot, deployment), the vector-store
integration pages, and the provider-by-provider lists — none of them describe the loop,
which is what this study is about.

The docs are current for the rig 0.44–0.47 line; the reference examples pin
`rig = "0.44.0"`, and the GitHub README points at a 0.47.0 guide. Treat exact API names as
theirs and subject to change, and treat the *concepts* as stable.

This file is the comparison and the argument. The work it produced is recorded in
[HISTORY.md](HISTORY.md) as milestones **M9–M15**.

## Verdict in one paragraph

Rig is a **library**; Eclipse is a **product**. Rig does not know what a config file, a
profile, a session store, a dashboard or an install script is — Eclipse has all four and
they are its best parts. What rig has and we do not is a *finished agent loop*: a typed
event surface you can hook into, per-turn request patches, tool concurrency, a turn budget
you can set per run, a real provider error taxonomy, durable runs that pause across
processes, OTel-compatible spans, record/replay cassettes, model routes with fallback, and
typed structured output. Those are not features rig sells on top of the loop — they *are*
the loop, built properly.

**Decision: do not depend on `rig-core`. Steal the design, one milestone at a time.**
Reasons, in order of weight:

1. **Our provider story is a feature, not a hole.** One OpenAI-compatible wire plus
   pluggable *wire profiles* (`openai`, `llamacpp`, plugin-declared) is how Eclipse talks to
   llama.cpp, OVMS, vLLM and Ollama behind one config. Rig's 20-provider stack, embeddings,
   vector stores, RAG, Candle and WASM are a large dependency tree we would carry and not
   use. `rig-core` would also take over the loop, the tool registry and the request builder
   — i.e. exactly the code M2/M4 are about to extend.
2. **Our data model is different on purpose.** Sessions in SQLite with FTS5, plugins as
   `plugin.toml` + a process, profiles that shadow by name, `.env` + `${VAR}` precedence:
   none of that exists in rig, and adopting rig means re-implementing it inside rig's
   traits anyway.
3. **What we would actually import is small and well understood** — an event enum, a
   patch struct, a semaphore, a span, a JSON schema field. That is a week of work per
   milestone, not a framework migration.

**When to revisit:** if we ever want native Anthropic/Gemini APIs or embeddings-based
retrieval, check whether `rig-core` earns its place then. Not before.

## Side by side

| Capability | rig | Eclipse today | Verdict |
|---|---|---|---|
| Agent loop, tool calling, iteration cap | yes, `max_turns` per run + default | yes, `agent.max_iterations` config only | adopt per-run budget (**M11**) |
| Hooks / loop steering | 10 events, typed actions (patch, skip, rewrite, stop) | plugin `before_tool`/`after_tool` only (out-of-process) | adopt (**M9**) |
| Per-turn request patch | `RequestPatch` (preamble, tools, tool_choice, temperature, docs, history) | none | adopt (**M9**) |
| Invalid tool call recovery | fail / retry with feedback / repair name / skip | already tolerant: unknown tool and malformed args become tool errors the model reads | **ahead of rig** — keep; add repair + a consecutive-malformed cap (**M9**) |
| Tool concurrency | `tool_concurrency(n)`, deterministic commit order | serial `for` loop | adopt (**M11**) |
| Tool policy / approvals | hooks + `ToolChoice` | `deny`/`ask`/`allow` + `Approver` trait, guards before prompts | keep ours (cleaner) |
| Durable / pausable runs | `AgentRun` state machine, serialize mid-run, resume | none; approval is in-process only | adopt, scoped (**M13**) |
| Provider error taxonomy | typed variants, `is_retryable()`, status/body/request-id preserved | one `Provider(String)`; retries 429/5xx only | adopt (**M10**) |
| Request options | typed reasoning/cache/seed/top_p/stop/`parallel_tool_calls`/`tool_choice` | temperature, max_tokens, raw profile `body` escape hatch | adopt typed core (**M10**) |
| Model routing / fallback | named routes, per-run + per-call selection, cross-provider | one model per process | adopt (**M12**) — this is Max's actual runtime shape |
| Structured output | `prompt_typed::<T>`, JSON-schema response format, retries | none | adopt (**M15**) |
| Agents as tools / subagents | `into_tool()`, manager-worker | none | adopt after M12 (**M12b**) |
| Streaming | text + reasoning + tool-argument deltas, retried-turn signal | text deltas only | adopt deltas (**M14**) |
| Reasoning content | typed reasoning parts, round-tripped | dropped when parsing a reply | adopt (**M14**) |
| Context trimming | policies: sliding window, token window, compacting, demotion hook | turn-aligned trim + one model summary, per-session memory sidecar | **ahead in the parts that matter** — turn-aligned = tool pairs never split; add demotion-into-search (**M14b**) |
| Long-term memory | "do it yourself" (extractor + vector store) | per-session summary only; cross-session planned as `MEMORY.md` | M2 is the right home (already planned) |
| Observability | OTel GenAI spans (`invoke_agent`, `chat`, `execute_tool`), content off by default | none (its own TUI readout is richer than rig's counters) | adopt spans + keep the readout (**M14**) |
| Record / replay | `cassette` effect log; replay fails on divergence | `Scripted` provider inside `runtime` tests only | adopt a minimal cassette (**M14**) |
| MCP | `rmcp` integration | planned as a plugin kind | M7 already covers it — no change |
| RAG, embeddings, vector stores, chains, loaders, extractors, media, WASM | yes | none, and not wanted | skip, deliberately |

## The gaps, in the order I would close them

### Why M9 (hooks) is first

Almost everything below can be expressed as a hook once the surface exists: routing is
`on_model_select`, redaction is `on_outcome`, retry-on-truncation is
`on_model_turn_finished`, guardrails are `on_dispatch`, audit logs are `on_run_settled`.
Today the loop has two hardcoded extension points (plugin hooks around *tools* only) and
every new policy means editing `runtime.rs`. That is the bug behind the missing features,
not a gap of its own.

### Why M12 (routes) is second-highest value for us

Max's stack is literally a fallback chain: `mmnuc/inkling-2-mini` → `pc1/qwen-3.8-125b` →
`ollama-cloud inkling-2-small`. Eclipse can express *one* of those per config. Hermes's
behaviour that Max actually depends on — local first, degrade only when the box is off —
cannot be written down in Eclipse at all today. Routes + a fallback hook close that.

### Why M10 is not optional

`Error::Provider(String)` throws away the status, the body and the provider request id, and
`send()` retries only 429/5xx: a connection reset or a stream cut mid-reply fails the run
immediately, where rig classifies both as retryable. That is the difference between an agent
that survives a llama-server restart and one that loses the turn.

## Anti-goals (recorded so nobody proposes them again)

- **No `rig-core` dependency** (see verdict). Revisit only for native non-OpenAI providers.
- **No vector store, no embeddings, no RAG** inside Eclipse. Grep and FTS5 are our retrieval.
  If semantic recall is ever wanted, it is a plugin, not a crate feature.
- **No second agent framework in-tree.** If a concept from rig lands here it lands as an
  enum, a struct and a test — not as a re-export.
- **Hooks are policy, not a security boundary.** Rig says the same in bold; authorization
  belongs in the tool, the plugin process or the OS sandbox.
- **Do not copy rig's default `max_turns = 1`.** One model call as the default is a footgun
  for a tool-using assistant; ours is `max_iterations` defaulting higher and we keep it.
