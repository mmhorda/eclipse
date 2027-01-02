//! OpenAI-compatible chat-completions client. The endpoint and key come only from config.

use crate::config::ProviderConfig;
use crate::error::{Error, HttpFailure, ProviderFailure, Result};
use crate::hooks::ToolChoice;
use crate::message::{Message, Role};
use crate::stream::{DeltaFn, SseParser, StreamAccumulator};
use crate::tools::ToolSpec;
use crate::usage::TurnUsage;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::fmt;
use std::time::Duration;

#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Send the conversation and return the assistant's reply (text and/or tool calls).
    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message>;

    /// Like [`chat`](Self::chat), but reports assistant text through `on_delta` as it is
    /// generated. The returned message is always the complete reply. Providers that
    /// cannot stream just answer normally and emit no deltas.
    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        let _ = on_delta;
        self.chat(messages, tools).await
    }

    /// One streaming turn with a request patch applied, and what it cost.
    ///
    /// The reply and its usage come back together (`#558`). They used to be two facts: the numbers
    /// were left in a slot on the provider and drained afterwards, so a turn read whatever the
    /// *last* caller of that provider had spent — the title upgrade shares the provider with the
    /// turn when no `[provider] aux` is declared, and two sessions on one agent share it too.
    ///
    /// The default refuses a non-empty patch instead of dropping it: a hook that set
    /// `tool_choice` and a provider that ignored it would make the model look irrational for a
    /// reason nothing in the transcript records. A provider that does not override this falls back
    /// to its own slot, which is as good as its answers get.
    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<(Message, Option<TurnUsage>)> {
        if !patch.is_empty() {
            return Err(Error::provider(format!(
                "this provider cannot apply a request patch ({} set); use an \
                 OpenAI-compatible provider, or a hook that only observes",
                patch.describe()
            )));
        }
        let reply = self.chat_stream(messages, tools, on_delta).await?;
        Ok((reply, self.take_usage()))
    }

    /// One call that also says what it cost (`#3007`).
    ///
    /// `chat` returns the reply alone, so a caller that is not the turn — a judgement pass, a
    /// session title, a smart approval — left the numbers in the provider's own slot and nothing
    /// read them: a session's totals could not see what its housekeeping spent. This is the same
    /// call with the usage handed back beside the reply.
    ///
    /// The default is `chat` plus [`take_usage`](Self::take_usage), which is exactly what a
    /// provider that already fills that slot does; a provider that measures nothing answers `None`
    /// and the readout says nothing rather than inventing a number.
    async fn chat_measured(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
    ) -> Result<(Message, Option<TurnUsage>)> {
        let reply = self.chat(messages, tools).await?;
        Ok((reply, self.take_usage()))
    }

    /// What the most recent call cost, if the server said. Taken rather than borrowed so a
    /// caller cannot show the same turn twice; providers that do not measure return `None`.
    fn take_usage(&self) -> Option<TurnUsage> {
        None
    }

    /// Whether this provider's manifest claims it can read a picture (`#346`).
    ///
    /// `false` by default, which is the honest answer for anything that is not an
    /// OpenAI-compatible client with a profile: a test double or an embedder cannot see, and
    /// `[vision] mode = "native"` against one refuses the attach instead of sending bytes into a
    /// void.
    fn can_see(&self) -> bool {
        false
    }

    /// Whether this provider honours `tool_choice: "none"` beside a non-empty tool list (`#3245`).
    ///
    /// A summary call at the iteration cap is tool-less by intent — the cap is on tool-calling
    /// iterations, so the way out is to say what happened. It used to send `&[]`, which strips the
    /// ~12.5K tokens of tool schemas off the *front* of an OpenAI-compatible prompt and throws the
    /// KV prefix cache away a third time in a row. A backend that understands `tool_choice: "none"`
    /// can keep the schemas on the wire — identical prefix, cache intact — and still be told to
    /// answer in prose; `cap_summary` asks this before choosing the shape.
    ///
    /// `false` by default, which is the honest answer for a test double or an embedder: the caller
    /// then sends the tool-less request it always did.
    fn supports_tool_choice_none(&self) -> bool {
        false
    }

    /// What this provider would send apart from the conversation: the model, the temperature, the
    /// reply cap, the profile's body (`#2334`).
    ///
    /// A cassette compares every recorded request with the live one, and `(messages, tools)` do not
    /// spell a request: the same conversation against another model or a different temperature is
    /// a different question, and a replay used to answer it with the old turn's reply and call it
    /// a match. Whatever this returns is stored with each recorded turn and compared at replay.
    ///
    /// `None` is honest for a provider with no settings of its own — a test double, an embedder —
    /// and a cassette written before the field existed stores none, so it keeps replaying on
    /// `(messages, tools)` alone.
    fn request_settings(&self) -> Option<Value> {
        None
    }
}

/// The optional knobs `[provider]` exposes: *what we want* sent. The wire profile is the
/// other half — *how this backend spells it*, and whether it understands the field at all.
///
/// Every field is optional and an unset one is never sent, so a backend that rejects unknown
/// fields is never handed one it did not ask for. `[provider] extra_body` is the escape hatch
/// for the rest.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestOptions {
    pub top_p: Option<f64>,
    pub seed: Option<i64>,
    pub stop: Option<Vec<String>>,
    pub parallel_tool_calls: Option<bool>,
    pub tool_choice: Option<ToolChoice>,
    /// Merged into the body after every standing field and before a per-turn patch.
    pub extra_body: Value,
}

impl RequestOptions {
    /// The keys this set of options will actually put on the wire. Used to explain a 400 that
    /// names one of them instead of leaving the operator with the server's sentence alone.
    fn applied_keys(&self) -> Vec<&'static str> {
        let mut keys = Vec::new();
        if self.top_p.is_some() {
            keys.push("top_p");
        }
        if self.seed.is_some() {
            keys.push("seed");
        }
        if self.stop.is_some() {
            keys.push("stop");
        }
        if self.parallel_tool_calls.is_some() {
            keys.push("parallel_tool_calls");
        }
        if self.tool_choice.is_some() {
            keys.push("tool_choice");
        }
        keys
    }
}

pub struct OpenAiProvider {
    client: reqwest::Client,
    url: String,
    api_key: Option<String>,
    model: String,
    temperature: Option<f64>,
    max_tokens: Option<u32>,
    options: RequestOptions,
    profile: ProviderProfile,
    /// Resolved vision capability: per-route `vision` takes precedence over the wire profile.
    can_see: bool,
    /// The effort this backend takes, resolved from the profile and its per-model entries.
    reasoning: Reasoning,
    /// Where the effort is read from on every request: the session's `/reasoning` override, else
    /// `[provider] reasoning_effort`. Shared, so setting it does not rebuild the client.
    dial: crate::reasoning::Shared,
    stream: bool,
    /// Where a tool's picture goes (`#1190`); see [`crate::config::ToolImages`].
    tool_images: crate::config::ToolImages,
    max_retries: u32,
    /// Repeat a request that failed after it went out. See `ProviderConfig::retry_after_send`.
    retry_after_send: bool,
    retry_base_delay: Duration,
    /// How long a *silent* connection is tolerated, not how long a reply may take. Measured
    /// between body reads, so a reply that keeps streaming can run for as long as the model
    /// needs — a long reasoning block on a local model is minutes, and a wall-clock cap on the
    /// whole request ends it mid-sentence with "the connection dropped mid-reply".
    idle: Duration,
    /// Filled by every call, drained by [`ChatProvider::take_usage`].
    last_usage: std::sync::Mutex<Option<TurnUsage>>,
}

/// How a request is shaped for one backend dialect. Everything here is wire detail: the
/// conversation, the tools and the prompt never depend on it.
///
/// Built in: `openai`, `llamacpp` and `ollama-cloud`. A plugin may declare more, and a plugin
/// profile with a built-in's name replaces it, so a backend quirk needs no code change.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderProfile {
    pub name: String,
    /// Send `tool_choice: "auto"` alongside `tools`.
    pub tool_choice: bool,
    /// Ask for `stream_options: {include_usage: true}` (OpenAI reports token usage that way;
    /// some local servers reject the field).
    pub stream_usage: bool,
    /// Field name for [`ProviderConfig::max_tokens`]: `max_tokens` or
    /// `max_completion_tokens`.
    pub max_tokens_field: Option<String>,
    /// Advertise tools at all. `false` for backends that break on the `tools` array.
    pub supports_tools: bool,
    /// Round-trip the assistant's reasoning into the next request's message body.
    pub send_reasoning: bool,
    /// Merged into every request body last, so it wins over the fields above. This is the
    /// escape hatch for `chat_template_kwargs`, `reasoning_effort` and friends.
    pub body: serde_json::Value,
    /// How this backend takes a reasoning effort, when a manifest declares it. Absent = nobody said,
    /// and then a configured level is sent as `reasoning_effort` verbatim and an unset one is not
    /// sent at all — the behaviour from before this existed.
    pub reasoning: Option<crate::reasoning::Policy>,
    /// Per-model overrides, keyed by the model id this profile serves. A model that reasons on/off
    /// only, or not at all, is one entry in a manifest — not a code change.
    pub models: std::collections::BTreeMap<String, ModelReasoning>,
    /// Standing request policy: context size, output cap, temperature mode, formats this route
    /// rejects, and the cheap model it publishes. Declared, never compiled in.
    pub request: RequestPolicy,
    /// What this route can do that the request body does not say. Reported by `config check` and
    /// `tools schema`, so "can this backend see an image" is answerable without reading a manifest.
    pub vision: Option<bool>,
    /// `#3014`: what this backend's *models* can and cannot be asked for, keyed by the model id it
    /// serves. A row that marks a feature `false` refuses that option before the request is sent,
    /// naming the model and the feature; a model with no row here is not described at all and
    /// behaves exactly as it did before this table existed.
    ///
    /// It lives beside [`vision`](Self::vision) and not in a file of its own because it is the same
    /// fact in a bigger shape: what this route's model can do, declared by the manifest that serves
    /// it. A missing feature is absent from the row, never `true` by default — an empty table must
    /// not become a claim that every model refuses everything.
    pub capabilities: std::collections::BTreeMap<String, ModelCapabilities>,
    /// `#3238`: how many flares this backend may serve at once, declared by the profile that serves
    /// it. `None` means nobody said, and the route falls back to the profile's name.
    ///
    /// The number is a fact about the **account**, not the wire: Ollama Cloud's Pay-as-you-go and
    /// Pro plans allow three concurrent requests and Max/Team ten, and a local server one model at
    /// a time. A manifest that knows its backend can state it, and `[[provider.route]]
    /// max_parallel` stays the operator's per-account override on top.
    pub max_parallel: Option<usize>,
}

/// `#3014`: one model's declared capabilities, as a manifest writes them.
///
/// Both fields are `Option` so that "the manifest said nothing" is distinguishable from "the
/// manifest said no": only an explicit `false` refuses an option, and a model whose row names
/// neither field is refused nothing. That distinction is the whole reason this is not two `bool`s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCapabilities {
    /// Whether `tool_choice` may be sent to this model. `Some(false)` refuses a configured choice
    /// (and `/tools`'s per-turn one) with a sentence naming the model and the feature.
    pub tool_choice: Option<bool>,
    /// Whether `response_format` may be sent — the typed lane's schema, and `[agent]
    /// output_schema`. `Some(false)` refuses the request instead of letting the server drop it.
    pub response_format: Option<bool>,
}

impl ModelCapabilities {
    /// Why `feature` may not be asked of this model, or `None` when it may. The sentence names both,
    /// because "this backend does not support that" is not something a person can act on.
    pub fn refusal(&self, model: &str, feature: Feature) -> Option<String> {
        let allowed = match feature {
            Feature::ToolChoice => self.tool_choice,
            Feature::ResponseFormat => self.response_format,
        };
        // `None` is "not described", which is not a refusal: the table exists to add refusals, not
        // to take away everything it was not told about.
        if allowed != Some(false) {
            return None;
        }
        Some(format!(
            "`{model}` cannot be asked for {}: the profile that serves it declares that it does \
             not support it, so the request was refused before it was sent rather than answered \
             with a 400 that names nothing",
            feature.what()
        ))
    }
}

/// `#3014`: an option a model may or may not support. Named here so a refusal and the table speak
/// about the same thing, and so a new one is a compile error at every match rather than a string
/// nobody greps for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// `tool_choice`: `auto`, `none`, `required`, or a tool's name.
    ToolChoice,
    /// `response_format`: the schema a typed run or `[agent] output_schema` sends.
    ResponseFormat,
}

impl Feature {
    pub fn as_str(self) -> &'static str {
        match self {
            Feature::ToolChoice => "tool_choice",
            Feature::ResponseFormat => "response_format",
        }
    }

    /// The words the refusal uses, which are the words a person reads.
    fn what(self) -> &'static str {
        match self {
            Feature::ToolChoice => "`tool_choice` (a forced or withheld tool call)",
            Feature::ResponseFormat => "`response_format` (a reply shaped by a schema)",
        }
    }
}

/// The standing request policy a profile declares: the knobs that depend on the model and the
/// endpoint rather than on one turn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestPolicy {
    /// Context window to ask for, at `num_ctx_field`.
    pub num_ctx: Option<u32>,
    /// Where `num_ctx` goes: `options.num_ctx` for Ollama's native shape, `n_ctx` for llama.cpp's.
    pub num_ctx_field: Option<String>,
    /// Hard ceiling on reply tokens, applied to whatever the config asked for.
    pub max_output: Option<u32>,
    pub temperature: Option<Temperature>,
    /// `response_format` types this route rejects outright; one is dropped rather than sent to be
    /// refused.
    pub reject_response_formats: Vec<String>,
    /// The cheap model this provider publishes for titles, compaction and judging.
    pub aux_model: Option<String>,
    /// Per-model limits, keyed by the model id.
    pub models: std::collections::BTreeMap<String, ModelLimits>,
}

impl RequestPolicy {
    /// The limits in force for `model`: its own entry where there is one, the profile's otherwise.
    pub fn limits_for(&self, model: &str) -> ModelLimits {
        let own = self.models.get(model);
        ModelLimits {
            num_ctx: own.and_then(|m| m.num_ctx).or(self.num_ctx),
            max_output: own.and_then(|m| m.max_output).or(self.max_output),
        }
    }

    /// Does this route refuse this `response_format` type?
    pub fn rejects_format(&self, kind: &str) -> bool {
        self.reject_response_formats
            .iter()
            .any(|rejected| rejected == kind)
    }
}

/// Per-model limits only: a model with its own context size or reply cap.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelLimits {
    pub num_ctx: Option<u32>,
    pub max_output: Option<u32>,
}

/// What a profile says to do with `temperature`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Temperature {
    /// Send what the config asks for (the default, and what every backend does).
    #[allow(dead_code)]
    Default,
    /// Never send it: some routes reject the field outright.
    Omit,
    /// Always send this value, whatever the config says.
    Fixed(f32),
}

/// What a model says about its own reasoning, in a manifest.
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub enum ModelReasoning {
    /// `reasoning = false`: this model does not reason, so no field is ever sent; `true` inherits the
    /// profile's policy.
    Toggle(bool),
    /// A policy of its own: the shape when the model has an off switch but no graded levels.
    Policy(crate::reasoning::Policy),
}

impl Default for ProviderProfile {
    fn default() -> Self {
        Self::builtin("openai").expect("openai is a built-in profile")
    }
}

impl ProviderProfile {
    fn make(name: &str, tool_choice: bool, stream_usage: bool, body: serde_json::Value) -> Self {
        Self {
            name: name.into(),
            tool_choice,
            stream_usage,
            max_tokens_field: Some("max_tokens".into()),
            supports_tools: true,
            send_reasoning: false,
            body,
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        }
    }

    /// One of the profiles compiled in, or `None` if there is no such built-in.
    pub fn builtin(name: &str) -> Option<Self> {
        match name {
            "openai" | "" => {
                let mut p = Self::make("openai", true, true, json!({}));
                p.send_reasoning = true;
                p.reasoning = Some(crate::reasoning::Policy::openai());
                // `#3238`: an API's limit is rate and spend, not hardware — the four lanes this
                // profile was already assumed to have, now stated where a manifest can correct it.
                p.max_parallel = Some(4);
                Some(p)
            }
            // The conservative dialect every local OpenAI-compatible server speaks — llama.cpp,
            // llama-swap, vLLM, LM Studio, KoboldCpp. `llamacpp` was the old name for this same
            // wire; it still loads as an alias, and `config check` names the new word (#641).
            "custom" | "llamacpp" => {
                let mut p = Self::make("custom", false, false, json!({}));
                // Measured on the local builds (see the shipped manifest): a graded dial on some
                // models, `none` as the off switch, and `minimal` mapping to nothing at all.
                p.reasoning = Some(crate::reasoning::Policy::custom());
                // `#3238`: one box, one model at a time — llama-swap swaps rather than multiplying.
                p.max_parallel = Some(1);
                Some(p)
            }
            // Ollama Cloud: the cloud's OpenAI-compatible wire. `xhigh` is `max`, `minimal` is
            // `low`, thinking defaults on, the only off switch is a top-level
            // `reasoning_effort: "none"`, and the native `think: false` rides along only on an
            // Ollama-looking host — the host matcher, not the manifest, decides.
            "ollama-cloud" => {
                let mut p = Self::make("ollama-cloud", true, true, json!({}));
                p.reasoning = Some(crate::reasoning::Policy::ollama_cloud());
                // `#3238`: Pay-as-you-go and Pro allow three concurrent requests, Max and Team ten
                // (`ollama.com/pricing`, read 2026-12-31). Three is the honest default for an
                // account nobody described, and `[[provider.route]] max_parallel` overrides it.
                p.max_parallel = Some(3);
                Some(p)
            }
            _ => None,
        }
    }

    /// Resolve `name` against the built-ins and the profiles plugins declared, plugins
    /// winning on a name collision.
    pub fn resolve(name: &str, from_plugins: &[ProviderProfile]) -> crate::Result<Self> {
        if let Some(p) = from_plugins.iter().find(|p| p.name == name) {
            return Ok(p.clone());
        }
        // `llamacpp` is the pre-0.19.0 spelling of `custom` (`#641`), and the name a plugin carries
        // is whatever its manifest says. Matching the canonical word as a second pass means a
        // config written against the old name still finds a profile someone ships under the new
        // one (and the other way round), while an exact match — the plugin's own name, spelled the
        // way its manifest spells it — always wins, so a tuned manifest is never shadowed by its
        // differently-named twin.
        let wanted = Self::canonical(name);
        if let Some(p) = from_plugins
            .iter()
            .find(|p| Self::canonical(&p.name) == wanted)
        {
            return Ok(p.clone());
        }
        Self::builtin(name).ok_or_else(|| {
            crate::Error::Config(format!(
                "unknown provider profile {name:?}; built in: openai, custom (or its alias \
                 llamacpp), ollama-cloud, or one a plugin declares"
            ))
        })
    }

    /// The name a profile is the same wire under: two spellings, one profile (`#641`).
    fn canonical(name: &str) -> &str {
        match name {
            "" => "openai",
            "llamacpp" => "custom",
            other => other,
        }
    }
}

/// What a model's reasoning control is, once the profile and its per-model entries are consulted.
///
/// Three cases, because "nobody declared it" and "it has none" have to behave differently: the
/// first keeps the old behaviour (a configured level goes out verbatim), the second sends nothing at
/// all no matter what is asked.
#[derive(Debug, Clone, PartialEq)]
pub enum Reasoning {
    /// A declared policy: the manifest says what this backend takes.
    Policy(crate::reasoning::Policy),
    /// The model does not reason: no field, ever.
    Off,
    /// Nobody said. A configured or asked-for level is sent as `reasoning_effort` verbatim.
    Undeclared,
}

impl Reasoning {
    /// The level this route sends when neither the file nor the session asked for one: the
    /// policy's own declared `default` (`#276`), and `None` where there is nothing to send —
    /// an undeclared backend, a model that does not reason, or a policy with no dial.
    ///
    /// One method rather than a `match` per read-out: the dashboard strip, the TUI, `/reasoning`
    /// and `/status` all have to answer this the same way, or one of them will describe a default
    /// the request does not carry.
    pub fn declared_default(&self) -> Option<&str> {
        match self {
            Reasoning::Policy(policy) if policy.has_dial() => policy.default_effort(),
            Reasoning::Policy(_) | Reasoning::Off | Reasoning::Undeclared => None,
        }
    }
}

impl ProviderProfile {
    /// The reasoning control for `model`: its own manifest entry, else the profile's.
    pub fn reasoning_for(&self, model: &str) -> Reasoning {
        match self.models.get(model) {
            Some(ModelReasoning::Toggle(false)) => Reasoning::Off,
            Some(ModelReasoning::Toggle(true)) => match &self.reasoning {
                Some(policy) => Reasoning::Policy(policy.clone()),
                None => Reasoning::Undeclared,
            },
            Some(ModelReasoning::Policy(policy)) => Reasoning::Policy(policy.clone()),
            None => match &self.reasoning {
                Some(policy) => Reasoning::Policy(policy.clone()),
                None => Reasoning::Undeclared,
            },
        }
    }
}

/// Longest wait honoured from a `Retry-After` header; a server asking for more is
/// treated as a final failure rather than stalling the agent.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// The least time a non-streamed reply is allowed to take.
///
/// `timeout_secs` is a *silence* budget, sized for streaming: a stream says its first word in
/// milliseconds and then keeps talking. A non-streamed endpoint says nothing at all until the
/// whole generation is ready, so the same budget became an accidental cap on the generation
/// itself — every judge, compaction and vision call against a slow local model died at 120 s
/// having been billed for a reply it never received (`#747`). This is the floor for that case;
/// the wait for headers is still `timeout_secs`.
const NON_STREAMED_REPLY_BUDGET: Duration = Duration::from_secs(900);

/// Wait before retry number `retry` (1-based): base, 2x base, 4x base, ...
fn backoff_delay(base: Duration, retry: u32) -> Duration {
    base.saturating_mul(1u32 << (retry - 1).min(16))
}

/// The id to quote at support, under any of the names servers use for it.
fn request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    ["x-request-id", "request-id", "x-amzn-requestid", "cf-ray"]
        .iter()
        .find_map(|name| {
            let value = headers.get(*name)?.to_str().ok()?.trim();
            (!value.is_empty()).then(|| value.to_string())
        })
}

/// Does `haystack` name `field` as a word? Guards short keys like `stop` against matching
/// the middle of `stop_reason` or of prose.
fn mentions_field(haystack: &str, field: &str) -> bool {
    let bytes = haystack.as_bytes();
    haystack.match_indices(field).any(|(i, _)| {
        let before_ok = i == 0 || !is_word_byte(bytes[i - 1]);
        let after = i + field.len();
        let after_ok = after >= bytes.len() || !is_word_byte(bytes[after]);
        before_ok && after_ok
    })
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A URL as a failure message may print it.
///
/// A configured base URL can carry a credential in its userinfo (`https://user:pw@gw.internal/v1`)
/// or in a secret-named query parameter, and every one of these messages is read in a terminal, a
/// dashboard pane, or a bug report pasted from either (`#539`, `#1560`). The shape — scheme, host,
/// path and the *names* of the parameters — is kept, because that is what makes the message useful.
fn printable_url(url: &str) -> String {
    crate::config::redact_url(url).unwrap_or_else(|| url.to_string())
}

/// Why a request got no answer, in words an operator can act on. The deepest cause is the
/// useful part: reqwest's own message is `error sending request for url (<url>)`, and the
/// url is already in the failure.
fn describe_transport(e: &reqwest::Error) -> String {
    let detail = deepest_cause(e);
    if e.is_timeout() {
        return format!("the request timed out: {detail}");
    }
    if e.is_connect() {
        return format!("the connection could not be established: {detail} — is the server up?");
    }
    if e.is_body() || e.is_decode() {
        return format!("the connection broke while sending or decoding: {detail}");
    }
    detail
}

fn deepest_cause(e: &dyn std::error::Error) -> String {
    let mut source = e.source();
    let mut text = e.to_string();
    while let Some(inner) = source {
        text = inner.to_string();
        source = inner.source();
    }
    // `#1700`: when nothing replaced it, `text` is reqwest's own `error sending request for url
    // (<url>)` — the raw URL, userinfo and query secret included. That is the one field in the
    // failure that was *not* passed through `printable_url`, so `Transport.message` printed the
    // credential its sibling `url` had just hidden. The redactor takes a string, not a URL: it
    // looks for the two shapes and leaves the sentence alone when there is nothing in it.
    crate::config::redact_url(&text).unwrap_or(text)
}

/// Say how many attempts were spent, so "it failed" never hides "it retried four times".
fn with_attempts(failure: ProviderFailure, attempts: u32) -> ProviderFailure {
    if attempts <= 1 {
        return failure;
    }
    let note = format!("{attempts} attempts, with backoff");
    match failure {
        ProviderFailure::Transport { url, message, sent } => ProviderFailure::Transport {
            url,
            message: format!("{message} ({note})"),
            sent,
        },
        ProviderFailure::Unauthorized(mut h) => {
            h.hint = Some(join_hint(h.hint.take(), &note));
            ProviderFailure::Unauthorized(h)
        }
        ProviderFailure::InvalidRequest(mut h) => {
            h.hint = Some(join_hint(h.hint.take(), &note));
            ProviderFailure::InvalidRequest(h)
        }
        ProviderFailure::Http(mut h) => {
            h.hint = Some(join_hint(h.hint.take(), &note));
            ProviderFailure::Http(h)
        }
        other => other,
    }
}

fn join_hint(hint: Option<String>, note: &str) -> String {
    match hint {
        Some(h) => format!("{h}; {note}"),
        None => note.to_string(),
    }
}

/// A `Retry-After` given in seconds (the HTTP-date form is ignored).
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(Duration::from_secs)
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            // `#1789`: a `Debug` line is printed to a person and pasted into a bug report, so the
            // address it names goes through the same redactor every failure message uses.
            .field("url", &printable_url(&self.url))
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    pub fn new(cfg: &ProviderConfig) -> Result<Self> {
        Self::with_dial(cfg, &[], None)
    }

    /// The constructor every caller that can be told `/reasoning` uses: the dial is where the
    /// effort is read from on each request, so it has to outlive the client.
    pub fn with_dial(
        cfg: &ProviderConfig,
        from_plugins: &[ProviderProfile],
        dial: Option<crate::reasoning::Shared>,
    ) -> Result<Self> {
        Self::build(cfg, from_plugins, dial)
    }

    /// Build the provider, resolving `provider.profile` against the built-in profiles and
    /// the ones plugins declared.
    pub fn with_profiles(cfg: &ProviderConfig, from_plugins: &[ProviderProfile]) -> Result<Self> {
        Self::build(cfg, from_plugins, None)
    }

    fn build(
        cfg: &ProviderConfig,
        from_plugins: &[ProviderProfile],
        dial: Option<crate::reasoning::Shared>,
    ) -> Result<Self> {
        let base = cfg.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(Error::Config("provider.base_url is not set".into()));
        }
        let idle = Duration::from_secs(cfg.timeout_secs.max(1));
        // No `.timeout()` here: reqwest's timeout bounds the *whole* request, body included, so
        // it is a deadline on the reply rather than on the connection. `connect_timeout` covers
        // the one wait that genuinely has a ceiling; every read is bounded by `idle` below.
        //
        // `Policy::none()`: reqwest follows up to ten redirects by default, and a `307`/`308`
        // re-sends the same POST — prompt included — to whatever host `Location` names, while a
        // same-host hop keeps the bearer token. `netguard` vets the host once, before the first
        // request; it cannot vet where a redirect points. A redirect is therefore a failure the
        // error taxonomy classifies (`#1069`), not a hop we take.
        let client = reqwest::Client::builder()
            .connect_timeout(idle)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::provider(format!("could not build an HTTP client: {e}")))?;
        let profile =
            ProviderProfile::resolve(cfg.profile.as_deref().unwrap_or("openai"), from_plugins)?;
        let can_see = cfg.vision.unwrap_or(profile.vision == Some(true));
        let options = RequestOptions {
            top_p: cfg.top_p,
            seed: cfg.seed,
            stop: cfg
                .stop
                .as_ref()
                .map(|s| {
                    s.iter()
                        .filter(|one| !one.is_empty())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .filter(|s: &Vec<String>| !s.is_empty()),
            parallel_tool_calls: cfg.parallel_tool_calls,
            tool_choice: cfg.tool_choice.clone(),
            extra_body: cfg.extra_body.clone().unwrap_or(serde_json::Value::Null),
        };
        // A range check here beats a 400 from every backend in turn, each explaining it
        // differently.
        if let Some(top_p) = options.top_p {
            if !(0.0..=1.0).contains(&top_p) {
                return Err(Error::Config(format!(
                    "provider.top_p must be between 0 and 1, got {top_p}"
                )));
            }
        }
        Ok(Self {
            client,
            url: format!("{base}/chat/completions"),
            api_key: cfg.api_key.clone().filter(|k| !k.is_empty()),
            model: cfg.model.clone(),
            temperature: cfg.temperature,
            max_tokens: cfg.max_tokens,
            options,
            reasoning: profile.reasoning_for(&cfg.model),
            dial: dial.unwrap_or_else(|| {
                std::sync::Arc::new(crate::reasoning::Dial::new(cfg.reasoning_effort.clone()))
            }),
            profile,
            can_see,
            stream: cfg.stream,
            tool_images: cfg.tool_images,
            max_retries: cfg.max_retries,
            retry_after_send: cfg.retry_after_send,
            retry_base_delay: Duration::from_millis(cfg.retry_base_delay_ms),
            idle,
            last_usage: std::sync::Mutex::new(None),
        })
    }

    /// The profile in force, for diagnostics.
    pub fn profile_name(&self) -> &str {
        &self.profile.name
    }

    /// What this request will ask for: the session's override, else `[provider] reasoning_effort`.
    pub fn reasoning_effort(&self) -> Option<String> {
        self.dial.effort()
    }

    /// The `user` message that carries a tool result's pictures in `followup` mode (`#1190`).
    ///
    /// The sentence says where the picture came from, because it is read out of order by a model that
    /// never saw the call's `tool` message as anything but text.
    fn followup_pictures(result: &Message) -> Value {
        let mut parts = Vec::with_capacity(result.images.len() + 1);
        parts.push(json!({
            "type": "text",
            "text": "the picture that call produced:",
        }));
        for image in &result.images {
            parts.push(json!({
                "type": "image_url",
                "image_url": {"url": image.url},
            }));
        }
        json!({"role": "user", "content": parts})
    }

    /// The control this backend offers, for a report that has to say whether the level will do
    /// anything.
    pub fn reasoning(&self) -> &Reasoning {
        &self.reasoning
    }

    pub fn request_body(&self, messages: &[Message], tools: &[ToolSpec]) -> Value {
        self.request_body_with(messages, tools, &crate::hooks::RequestPatch::default())
    }

    /// The request body with a turn's patch applied. Order matters: profile fields first, the
    /// turn's patch last, because a patch is a decision made for this turn and the profile is a
    /// standing one.
    pub fn request_body_with(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        patch: &crate::hooks::RequestPatch,
    ) -> Value {
        // Reasoning is echoed only as far as it can still do any work. Inside the turn that
        // produced it, a backend with interleaved thinking needs it to continue its own plan.
        // On a turn that has already finished, it is text the model spent and acted on: sending
        // it again is charged to the window every request, for the rest of the session, and a
        // long session ends up paying for every thought it ever had. `send_reasoning` decides
        // whether the current turn's thinking goes out at all; this decides how far back it
        // reaches, and it reaches no further than the newest user message.
        let live_from = messages
            .iter()
            .rposition(|m| m.role == Role::User)
            .unwrap_or(0);
        // `#1190`: a tool's picture is placed, not merely attached. `followup` keeps the `tool`
        // message text-only and puts the picture in a `user` message right after it, which is the
        // one shape every OpenAI-compatible wire accepts; `native` puts it inside the `tool`
        // message. The default is `followup` because a shape that works everywhere is worth one
        // extra message, and the failure it avoids is a 400 nobody can act on.
        let place = patch.tool_images.unwrap_or(self.tool_images);
        let mut wire_messages: Vec<Value> = Vec::with_capacity(messages.len());
        for (i, m) in messages.iter().enumerate() {
            let mut v = serde_json::to_value(m).expect("a message serializes");
            if let Some(obj) = v.as_object_mut() {
                // `#346`: a picture is a content part on the wire, never a key of its own.
                // A message without pictures takes no branch here and serialises to exactly
                // the bytes it did before this existed — the whole history passes through
                // this loop, so one changed byte throws away every warm prefix cache.
                if !m.images.is_empty() {
                    obj.remove("images");
                    let followup =
                        place == crate::config::ToolImages::Followup && m.role == Role::Tool;
                    if followup {
                        match m.content.as_ref().filter(|text| !text.is_empty()) {
                            Some(text) => {
                                obj.insert("content".to_string(), json!(text));
                            }
                            None => {
                                obj.remove("content");
                            }
                        }
                    } else {
                        match m.wire_content() {
                            Some(content) => {
                                obj.insert("content".to_string(), content);
                            }
                            None => {
                                obj.remove("content");
                            }
                        }
                    }
                }
                if !self.profile.send_reasoning || i < live_from {
                    obj.remove("reasoning_content");
                }
            }
            wire_messages.push(v);
            if place == crate::config::ToolImages::Followup
                && m.role == Role::Tool
                && !m.images.is_empty()
            {
                wire_messages.push(Self::followup_pictures(m));
            }
        }
        let mut body = json!({"model": self.model, "messages": wire_messages});
        if self.profile.supports_tools && !tools.is_empty() {
            body["tools"] = json!(tools);
            // The profile says whether this backend understands the field; the config says
            // what value we want. Left unset, the profile's own default applies (`auto` for
            // the profiles that have it), which is what the agent wants: call a tool when one
            // is worth calling.
            match &self.options.tool_choice {
                Some(choice) => body["tool_choice"] = choice.to_json(),
                None if self.profile.tool_choice => body["tool_choice"] = json!("auto"),
                None => {}
            }
        }
        if let Some(t) = self.temperature {
            body["temperature"] = json!(t);
        }
        if let (Some(max), Some(field)) = (self.max_tokens, &self.profile.max_tokens_field) {
            body[field] = json!(max);
        }
        // The optional knobs, each only when asked for.
        if let Some(p) = self.options.top_p {
            body["top_p"] = json!(p);
        }
        if let Some(seed) = self.options.seed {
            body["seed"] = json!(seed);
        }
        if let Some(stop) = &self.options.stop {
            body["stop"] = json!(stop);
        }
        // Reasoning is read **here**, per request, not out of the options the client was built
        // with: `/reasoning high` in a running session has to change the next body. The policy
        // (from a manifest) decides the field and the value; a backend nobody described gets the
        // level verbatim, which is what the config did before any of this existed.
        let asked = self.reasoning_effort();
        match &self.reasoning {
            Reasoning::Off => {}
            Reasoning::Policy(policy) => {
                let wire = policy.resolve_at(asked.as_deref(), Some(&self.url));
                // `Set` puts a value at the policy's field; `Body` is an off switch that is a whole
                // table (`chat_template_kwargs`). Both merge the same way, `Omit` merges nothing.
                if !matches!(wire, crate::reasoning::Wire::Omit(_)) {
                    merge_json(&mut body, wire.body(policy));
                }
            }
            Reasoning::Undeclared => {
                // `omit` is not a value an undeclared backend was asked to take — it is the
                // absence of the field, and sending the word would be the opposite (`#278`).
                //
                // `#872`: the raw dial string went out verbatim, so `off`, a capitalised level or a
                // word outside the ladder reached a backend that declared no vocabulary and came
                // back a 400. Only a rung goes out, and `off` sends nothing: an undeclared backend
                // has no off-switch this build knows how to name.
                if let Some(level) = asked.as_deref() {
                    let level = level.trim().to_ascii_lowercase();
                    if !crate::reasoning::is_omit(&level)
                        && level != "off"
                        && crate::reasoning::is_level(&level)
                    {
                        body["reasoning_effort"] = json!(level);
                    }
                }
            }
        }
        if let Some(parallel) = self.options.parallel_tool_calls {
            body["parallel_tool_calls"] = json!(parallel);
        }
        // Then the profile, so a dialect's explicit fields win over the defaults above.
        merge_json(&mut body, self.profile.body.clone());
        // ...then the escape hatch, which exists precisely for what the profile does not
        // model. A per-turn patch still lands after it: a decision made for this turn is more
        // specific than a standing one.
        if !self.options.extra_body.is_null() {
            merge_json(&mut body, self.options.extra_body.clone());
        }
        // After the profile: a per-turn patch is the more specific decision.
        if let Some(t) = patch.temperature {
            body["temperature"] = json!(t);
        }
        if let (Some(max), Some(field)) = (patch.max_tokens, &self.profile.max_tokens_field) {
            body[field] = json!(max);
        }
        if let Some(choice) = &patch.tool_choice {
            // `#2338`: a profile that declares `supports_tools = false` must not be handed tools by
            // a patch either. The standing path keeps the array off the wire (see above) because
            // such a backend 400s on it; re-adding `tools: []` here gave the patch a way around
            // that.
            if self.profile.supports_tools {
                // A choice needs tools to choose from; sending one without them is a 400 from most
                // servers, so say what happened instead of shipping an invalid request.
                if body.get("tools").is_none() {
                    body["tools"] = json!([]);
                }
                body["tool_choice"] = choice.to_json();
            }
        }
        for (key, value) in &patch.extra_params {
            body[key.as_str()] = value.clone();
        }
        // Last, because these are the backend's constraints rather than the turn's wishes: a route
        // that rejects `temperature` rejects it whatever the config says, and a cap is a ceiling on
        // every request, not a default one request may exceed.
        self.apply_request_policy(&mut body);
        body
    }

    /// The profile's standing request policy: context size, reply cap, temperature, refused formats.
    fn apply_request_policy(&self, body: &mut Value) {
        let limits = self.profile.request.limits_for(&self.model);
        if let Some(ctx) = limits.num_ctx {
            let field = self
                .profile
                .request
                .num_ctx_field
                .as_deref()
                .unwrap_or("options.num_ctx");
            merge_json(body, crate::reasoning::field_path(field, json!(ctx)));
        }
        // `#872`: a profile that sets `max_tokens_field = None` says the backend takes no such
        // field. Defaulting to `max_tokens` put one there anyway, and a backend that rejects
        // unknown fields answered 400 to every request — with no config the person could change to
        // make it stop. The normal path only writes a cap when the field is named; so does this.
        if let (Some(cap), Some(field)) = (limits.max_output, self.profile.max_tokens_field.clone())
        {
            // A ceiling, not a default: 4096 asked for with a 2048 cap is 2048, and an unset ask is
            // still capped — a profile that publishes 2048 does not want a runaway reply because
            // the config left the field out.
            let asked = body.get(&field).and_then(|v| v.as_u64());
            let send = match asked {
                Some(n) => n.min(u64::from(cap)),
                None => u64::from(cap),
            };
            body[field.as_str()] = json!(send);
        }
        match self.profile.request.temperature {
            Some(Temperature::Omit) => {
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("temperature");
                }
            }
            Some(Temperature::Fixed(value)) => body["temperature"] = json!(value),
            Some(Temperature::Default) | None => {}
        }
        if let Some(kind) = body
            .get("response_format")
            .and_then(|f| f.get("type"))
            .and_then(|t| t.as_str())
            .map(str::to_string)
        {
            if self.profile.request.rejects_format(&kind) {
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("response_format");
                }
            }
        }
    }
}

/// Merge `over` into `base`: objects merge key by key, anything else replaces.
fn merge_json(base: &mut Value, over: Value) {
    match (base, over) {
        // Nothing to merge is nothing to do: a profile or a patch that says `null` (a manifest with
        // no `[provider_profile.body]` table is exactly that) must not be able to replace the
        // request with it. This is how a profile with no body produced a fifteen-byte request
        // containing only `{"stream":true}` — the body had been nulled and the index-then-assign
        // rebuilt an object with that one key in it.
        (_, Value::Null) => {}
        (Value::Object(base), Value::Object(over)) => {
            for (key, value) in over {
                match base.get_mut(&key) {
                    Some(slot) => merge_json(slot, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (slot, over) => *slot = over,
    }
}

/// Extract the first choice's message from a chat-completions response body.
pub fn parse_response(body: &Value) -> Result<Message> {
    let msg = body.pointer("/choices/0/message").ok_or_else(|| {
        Error::Provider(ProviderFailure::Response {
            message: "the reply has no choices".into(),
            body: Some(clip(body)),
        })
    })?;
    let mut m: Message = serde_json::from_value(msg.clone()).map_err(|e| {
        Error::Provider(ProviderFailure::Response {
            message: format!("the message is not one we can read: {e}"),
            body: Some(clip(msg)),
        })
    })?;
    m.role = Role::Assistant;
    m.finish_reason = body
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    for (i, call) in m.tool_calls.iter_mut().enumerate() {
        if call.id.is_empty() {
            call.id = format!("call_{i}");
        }
    }
    Ok(m)
}

fn clip(v: &Value) -> String {
    let s = v.to_string();
    match s.char_indices().nth(300) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s,
    }
}

/// The refusal for a reply that went over [`crate::stream::MAX_STREAM_BYTES`].
///
/// One sentence in one place (`#1423`, `#1938`, `#2001`): the stream reader, the parser's truncation
/// check and the JSON body read all answer to the same ceiling, so `what` is the only thing that
/// differs — a line or an event of a stream, or the body of a reply that ignored `stream: true`.
fn over_the_ceiling(what: &str, streamed_chars: usize) -> Error {
    Error::Provider(ProviderFailure::Truncated {
        message: format!(
            "{what} went over the {} MiB ceiling and the reply was refused",
            crate::stream::MAX_STREAM_BYTES / (1024 * 1024)
        ),
        streamed_chars,
    })
}

impl OpenAiProvider {
    /// `#3014`: the first option this body carries that the model's declared capabilities refuse,
    /// as a sentence naming the model and the feature.
    ///
    /// Read off the finished body rather than off the config, because the body is what will be
    /// sent: a `tool_choice` can arrive from four places — the config, the profile's default, a
    /// hook's per-turn patch, and `#2999`'s `active_tools` collapse — and a check on the config
    /// would pass whichever of the other three asked. A model with no row, and a row that does not
    /// name the feature, both answer `None`: this table adds refusals, it does not take away what
    /// it was never told about.
    fn unsupported_option(&self, body: &Value) -> Option<String> {
        let caps = self.profile.capabilities.get(&self.model)?;
        // `tool_choice` only goes out with tools, so it is only a refusal when the body actually
        // carries the field.
        if body.get("tool_choice").is_some() {
            if let Some(sentence) = caps.refusal(&self.model, Feature::ToolChoice) {
                return Some(sentence);
            }
        }
        if body.get("response_format").is_some() {
            if let Some(sentence) = caps.refusal(&self.model, Feature::ResponseFormat) {
                return Some(sentence);
            }
        }
        None
    }

    /// POST the request, retrying while the failure is one the taxonomy calls retryable —
    /// which is `408`/`429`/`5xx` and anything that never got an answer (a refused, reset or
    /// timed-out connection), because those are the server's own transient trouble rather
    /// than a mistake in what we asked for.
    ///
    /// Waits `retry_base_delay_ms`, then double, then double again, unless the server sent a
    /// `Retry-After` (in seconds, honoured up to 30 s; a longer one ends the retries rather
    /// than stalling the agent). The error reports how many attempts were spent.
    ///
    /// Only the *request* is retried here. A stream that breaks after it started is dealt
    /// with in [`OpenAiProvider::stream_with`], which knows whether the reader has already
    /// been shown text.
    async fn send(&self, body: &Value) -> Result<reqwest::Response> {
        // `#3014`: the capability table is consulted here, on the body that is about to go out,
        // rather than where each option is written into it. That is the one place every path
        // passes through — the plain call, the patched call, the stream, and whatever gains a
        // request next — so an unsupported option cannot reach a server by a route nobody
        // remembered to guard. The refusal names the model and the feature, and it costs no
        // request: a server that would have answered 400 with a sentence about a field now gets
        // asked nothing at all.
        if let Some(sentence) = self.unsupported_option(body) {
            // `InvalidRequest`, not `Http`: this is a request we refused to make because we know
            // the model cannot take it. It carries no status because no server spoke, which keeps
            // the dashboard's `upstream_status` field off a failure that has no upstream status.
            return Err(Error::Provider(ProviderFailure::other(sentence)));
        }
        let wait = self.reply_wait(body);
        let mut retries = 0u32;
        loop {
            let mut req = self.client.post(&self.url).json(body);
            if let Some(k) = &self.api_key {
                req = req.bearer_auth(k);
            }
            let failure = match tokio::time::timeout(wait, req.send()).await {
                Ok(Ok(resp)) if resp.status().is_success() => return Ok(resp),
                Ok(Ok(resp)) => self.classify_http(resp, body).await,
                Ok(Err(e)) => ProviderFailure::Transport {
                    url: printable_url(&self.url),
                    message: describe_transport(&e),
                    sent: !e.is_connect(),
                },
                // The server accepted the connection and said nothing for a whole budget: silence
                // after the request went out, which is the same `Transport { sent: true }` a reset
                // mid-generation is. `#2002`: this used to return here, so `retry_after_send` never
                // saw it and `docs/TECHNICAL.md` promised a retry the code could not make.
                Err(_) => ProviderFailure::Transport {
                    url: printable_url(&self.url),
                    message: format!("the endpoint said nothing for {} s", wait.as_secs()),
                    sent: true,
                },
            };
            match self.wait_before_retry(retries, &failure) {
                Some(delay) => {
                    retries += 1;
                    tokio::time::sleep(delay).await;
                }
                None => return Err(Error::Provider(with_attempts(failure, retries + 1))),
            }
        }
    }

    /// How long one request may go without an answer.
    ///
    /// For a streamed reply this is the wait for the first byte and then the between-bytes
    /// budget. For a non-streamed one there are no between-bytes: the endpoint is silent until
    /// the whole generation is ready, so the same number would be a cap on the generation rather
    /// than on a silence (`#747`).
    fn reply_wait(&self, body: &Value) -> Duration {
        if body.get("stream").and_then(Value::as_bool).unwrap_or(false) {
            self.idle
        } else {
            self.idle.max(NON_STREAMED_REPLY_BUDGET)
        }
    }

    /// How long to wait before repeating a failed attempt, or `None` to stop trying.
    ///
    /// A failure that happened **after the request went out** is only repeated when the config says
    /// so: `/chat/completions` is billed and not idempotent, so repeating a dropped connection pays
    /// for the same generation twice, up to `max_retries + 1` times per turn. A connect-stage failure
    /// never reached the server and is always worth repeating.
    fn wait_before_retry(&self, retries: u32, failure: &ProviderFailure) -> Option<Duration> {
        let may_repeat = if failure.after_send() {
            self.retry_after_send
        } else {
            failure.is_retryable()
        };
        if !may_repeat || self.max_retries == 0 || retries >= self.max_retries {
            return None;
        }
        match failure.retry_after_secs().map(Duration::from_secs) {
            Some(asked) if asked > MAX_RETRY_AFTER => None,
            Some(asked) => Some(asked),
            None => Some(backoff_delay(self.retry_base_delay, retries + 1)),
        }
    }

    /// Turn a non-2xx answer into the failure that describes it, keeping what the server
    /// said. `sent` is the body we asked with, so a 400 naming a field we set can say which
    /// config line to look at instead of quoting the server and stopping there.
    async fn classify_http(&self, resp: reqwest::Response, sent: &Value) -> ProviderFailure {
        let status = resp.status().as_u16();
        let request_id = request_id(resp.headers());
        let retry_after_secs = retry_after(resp.headers()).map(|d| d.as_secs());
        // Where a redirect wanted to send us. Read before the body call consumes the response, so
        // the hint can name the host the operator should have configured (`#1069`).
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // The body must be read before the response is dropped; a body we cannot read is not
        // worth a different failure than a body that is empty. The read is bounded by `idle`
        // like every other one: an endpoint that answers `503` and then stalls the body — a
        // proxy mid-shutdown, a broken `base_url` — used to wedge the run here for ever, with
        // no retry, no error and no budget, because `send()`'s timeout ends at the headers.
        let text = match tokio::time::timeout(self.idle, resp.text()).await {
            Ok(Ok(text)) => text,
            Ok(Err(_)) | Err(_) => String::new(),
        };
        let mut failure = HttpFailure {
            status,
            body: text.chars().take(600).collect(),
            request_id,
            retry_after_secs,
            hint: None,
        };
        failure.hint = self.explain(status, &failure.body, sent, location.as_deref());
        match status {
            401 | 403 => ProviderFailure::Unauthorized(failure),
            400 | 404 | 405 | 422 => ProviderFailure::InvalidRequest(failure),
            _ => ProviderFailure::Http(failure),
        }
    }

    /// What to change, when the answer says enough to tell. Only ever adds advice: the
    /// status and the server's own words are always reported as they came.
    fn explain(
        &self,
        status: u16,
        body: &str,
        sent: &Value,
        location: Option<&str>,
    ) -> Option<String> {
        if (300..400).contains(&status) {
            // A redirect is refused rather than followed (`#1069`), so "HTTP 307" with an empty
            // body would read like a server fault. It is a `base_url` that names a hop.
            return Some(match location {
                // `#1701`: the header is the server's text, and a `Location` may carry the token
                // the request already sent (or a userinfo of its own). Same rule as every other
                // URL in this module: the shape stays, the credential does not.
                Some(to) => format!(
                    "this endpoint answers with a redirect to {}; redirects are not followed, \
                     because the request carries the prompt and the bearer token — point \
                     provider.base_url at the address the server names",
                    printable_url(to)
                ),
                None => "this endpoint answers with a redirect; redirects are not followed, \
                         because the request carries the prompt and the bearer token — point \
                         provider.base_url at the address the server names"
                    .to_string(),
            });
        }
        if status == 404 {
            return Some(format!(
                "check provider.base_url and provider.model: `{}` may not be served at this URL",
                self.model
            ));
        }
        if status == 413 {
            // `#2530`: the body was over what this endpoint takes. The size is ours to measure —
            // the answer rarely says it — and the cap is the server's to state, when it does.
            let sent = serde_json::to_vec(sent)
                .map(|b| crate::context::human_bytes(b.len()))
                .unwrap_or_else(|_| "an unknown size".to_string());
            return Some(match crate::context::declared_body_cap(body) {
                Some(cap) => format!(
                    "this endpoint refuses a request body over {} and this one was {sent} — \
                     pictures are the usual reason; older ones are sent as their description once \
                     the body passes the budget, so what is left is text: shorten the turn, or \
                     start a new session",
                    crate::context::human_bytes(cap)
                ),
                None => format!(
                    "this endpoint refuses this request body ({sent}) as too large — pictures \
                     are the usual reason; older ones are sent as their description once the body \
                     passes the budget, so what is left is text: shorten the turn, or start a new \
                     session"
                ),
            });
        }
        if !matches!(status, 400 | 422) {
            return None;
        }
        let lower = body.to_ascii_lowercase();
        // A field we sent, named by the server. Longer names first so `top_p` is not matched
        // by a stray `p`, and a bare `stop` only counts as a word.
        let mut candidates: Vec<String> = self
            .options
            .applied_keys()
            .into_iter()
            .map(str::to_string)
            .collect();
        if let Some(field) = &self.profile.max_tokens_field {
            if sent.get(field.as_str()).is_some() {
                candidates.push(field.clone());
            }
        }
        candidates.sort_by_key(|k| std::cmp::Reverse(k.len()));
        let named = candidates
            .iter()
            .find(|key| mentions_field(&lower, key))
            .cloned()?;
        // `#2000`: the wire spelling of the reply cap is `max_completion_tokens` on some backends
        // while the config key that sets it is `provider.max_tokens` — naming the wire spelling sent
        // the operator looking for a key that does not exist.
        let key = match &self.profile.max_tokens_field {
            Some(field) if *field == named => "max_tokens",
            _ => named.as_str(),
        };
        Some(format!(
            "`{named}` was sent for model `{}` and this server refused it — remove provider.{key} \
             from the config, or send it under `[provider] extra_body` if this backend spells it \
             another way",
            self.model
        ))
    }

    /// Read a reply body and what the server said it cost.
    ///
    /// `started` is when the request was made, not when the headers arrived: `TurnUsage::latency_ms`
    /// is documented as the whole call, so the body's transfer time is part of it (#2102). Taking
    /// the elapsed time before the read made a slowly-streamed body free, which inflated
    /// `tokens_per_sec()` on a backend that reports no `predicted_ms`.
    async fn read_json_reply_timed(
        mut resp: reqwest::Response,
        started: std::time::Instant,
        idle: Duration,
    ) -> Result<(Message, TurnUsage)> {
        // Read the body a chunk at a time, for the same reason the stream reads a chunk at a time:
        // the budget is silence, not elapsed. `resp.text()` under one `timeout` would put a
        // wall-clock cap back on the whole reply, which is the bug this function was fixed for.
        let mut raw = Vec::new();
        loop {
            match tokio::time::timeout(idle, resp.chunk()).await {
                // `#1938`: the SSE path refuses a reply at `MAX_STREAM_BYTES`, and a server that
                // ignores `stream: true` reaches this read instead — where the buffer was unbounded
                // and a fast body grew it until the process was OOM-killed mid-turn.
                Ok(Ok(Some(chunk))) => {
                    if raw.len() + chunk.len() > crate::stream::MAX_STREAM_BYTES {
                        return Err(over_the_ceiling("the reply body", raw.len()));
                    }
                    raw.extend_from_slice(&chunk);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    return Err(Error::Provider(ProviderFailure::Transport {
                        url: "the reply body".into(),
                        // `#1789`: reqwest's own sentence names the URL, userinfo and query secret
                        // included, and a body that drops mid-read is exactly where it surfaces.
                        message: format!(
                            "the connection dropped while reading it: {}",
                            deepest_cause(&e)
                        ),
                        sent: true,
                    }));
                }
                Err(_) => {
                    return Err(Error::Provider(ProviderFailure::Transport {
                        url: "the reply body".into(),
                        message: format!("the endpoint sent nothing for {} s", idle.as_secs()),
                        sent: true,
                    }))
                }
            }
        }
        let text = String::from_utf8_lossy(&raw).into_owned();
        let body: Value = serde_json::from_str(&text).map_err(|e| {
            Error::Provider(ProviderFailure::Response {
                message: format!("the reply is not JSON: {e}"),
                // `#2000`: `docs/TECHNICAL.md` promises 300 characters for an unreadable 2xx; this
                // kept 600, so the one sentence and the code disagreed.
                body: Some(text.chars().take(300).collect()),
            })
        })?;
        let msg = parse_response(&body)?;
        // Measured after the body is in hand, so the download is inside `latency_ms` (#2102).
        Ok((
            msg,
            TurnUsage::from_body(&body, started.elapsed().as_millis() as u64),
        ))
    }

    /// Remember what the last call cost. A poisoned lock is not worth failing a turn over:
    /// the numbers are diagnostics, so we drop them rather than the conversation.
    fn record_usage(&self, usage: TurnUsage) {
        if let Ok(mut slot) = self.last_usage.lock() {
            *slot = Some(usage);
        }
    }
}

#[async_trait]
impl ChatProvider for OpenAiProvider {
    fn can_see(&self) -> bool {
        self.can_see
    }

    /// `#3245`: `request_body` sends `tools` + `tool_choice: "none"` when the profile declares
    /// tools and `tool_choice` and the model's capability row does not refuse the feature — so
    /// that is exactly the condition under which a summary call can keep the schemas on the wire
    /// and leave the KV prefix cache intact.
    fn supports_tool_choice_none(&self) -> bool {
        self.profile.supports_tools
            && self.profile.tool_choice
            && self
                .profile
                .capabilities
                .get(&self.model)
                .and_then(|caps| caps.refusal(&self.model, Feature::ToolChoice))
                .is_none()
    }

    /// `#2334`: the body this provider would send with an empty conversation — `model`,
    /// `temperature`, the cap, the profile's body, the request policy — with `messages` dropped,
    /// because a cassette compares the conversation, stubbed, on its own.
    ///
    /// Built through `request_body` rather than copied out of the fields, so a knob added there is
    /// covered here without anyone remembering to.
    ///
    /// `#2398`: `request_body` writes `tools` and `tool_choice` only when the turn carries tools,
    /// and a settings body never does — so a recording made under `tool_choice = "auto"` compared
    /// equal to a replay under `"required"`, and `same_settings` (`cassette`) answered with the old
    /// reply instead of reporting a divergence. Whether this backend takes tools at all, and which
    /// choice it would send, are part of what makes a request the same request, so both are written
    /// here whatever the tool list is. A profile body or extra body that already names them is the
    /// later word on a real request too, so a key that exists is left alone.
    fn request_settings(&self) -> Option<Value> {
        let mut body = self.request_body(&[], &[]);
        if let Some(object) = body.as_object_mut() {
            object.remove("messages");
            object
                .entry("supports_tools")
                .or_insert_with(|| json!(self.profile.supports_tools));
            let choice = match &self.options.tool_choice {
                Some(choice) => Some(choice.to_json()),
                None if self.profile.tool_choice => Some(json!("auto")),
                None => None,
            };
            if let Some(choice) = choice {
                object.entry("tool_choice").or_insert(choice);
            }
            // `#2468`: `request_body(&[], &[])` cannot say any of these — `stream` is added by the
            // streaming path, `send_reasoning` only acts on assistant history and `tool_images`
            // only on a tool message with a picture — so a recording made under one setting
            // compared equal to a replay under another and the old reply came back.
            object.entry("stream").or_insert_with(|| json!(self.stream));
            if self.stream {
                object
                    .entry("stream_options")
                    .or_insert_with(|| json!({"include_usage": self.profile.stream_usage}));
            }
            object
                .entry("send_reasoning")
                .or_insert_with(|| json!(self.profile.send_reasoning));
            object
                .entry("tool_images")
                .or_insert_with(|| json!(self.tool_images));
        }
        Some(body)
    }

    async fn chat(&self, messages: &[Message], tools: &[ToolSpec]) -> Result<Message> {
        let started = std::time::Instant::now();
        let resp = self.send(&self.request_body(messages, tools)).await?;
        let (msg, usage) = Self::read_json_reply_timed(resp, started, self.idle).await?;
        self.record_usage(usage);
        Ok(msg)
    }

    fn take_usage(&self) -> Option<TurnUsage> {
        self.last_usage.lock().ok().and_then(|mut slot| slot.take())
    }

    async fn chat_stream_patched(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<(Message, Option<TurnUsage>)> {
        if !self.stream {
            let started = std::time::Instant::now();
            let resp = self
                .send(&self.request_body_with(messages, tools, patch))
                .await?;
            let (msg, usage) = Self::read_json_reply_timed(resp, started, self.idle).await?;
            return Ok((msg, Some(usage)));
        }
        self.stream_with(messages, tools, on_delta, patch).await
    }

    async fn chat_stream(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
    ) -> Result<Message> {
        if !self.stream {
            return self.chat(messages, tools).await;
        }
        let (reply, usage) = self
            .stream_with(
                messages,
                tools,
                on_delta,
                &crate::hooks::RequestPatch::default(),
            )
            .await?;
        // Not the turn's path (a turn reads the numbers off the reply, `#558`), so the slot is only
        // kept for whoever asks `take_usage` after a plain `chat_stream`.
        if let Some(usage) = usage {
            self.record_usage(usage);
        }
        Ok(reply)
    }
}

impl OpenAiProvider {
    /// The streaming turn with a patch applied, shared by both trait methods.
    ///
    /// A reply that breaks off before the model finished is retried exactly once, and only
    /// when nothing has reached the reader yet: repeating a request whose text is already on
    /// screen would print the beginning of the answer twice, which is worse than failing.
    /// One retry rather than `max_retries`, because each attempt is a whole model call.
    async fn stream_with(
        &self,
        messages: &[Message],
        tools: &[ToolSpec],
        on_delta: DeltaFn<'_>,
        patch: &crate::hooks::RequestPatch,
    ) -> Result<(Message, Option<TurnUsage>)> {
        let mut body = self.request_body_with(messages, tools, patch);
        body["stream"] = json!(true);
        if self.profile.stream_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        // Atomic rather than a Cell: `on_delta` is Send + Sync, so the counter has to be too.
        let shown = std::sync::atomic::AtomicUsize::new(0);
        let counting = |d: crate::stream::Delta| {
            shown.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            on_delta(d);
        };
        let mut attempts = 0u32;
        loop {
            match self.stream_once(&body, &counting).await {
                Ok((msg, usage)) => {
                    // The numbers travel with the reply (`#558`): the slot is a fallback for
                    // callers that ask afterwards, not the turn's source of truth.
                    self.note_usage(usage.clone());
                    return Ok((msg, Some(usage)));
                }
                Err(e) => {
                    // The same rule `wait_before_retry` applies to a single request, applied to
                    // the whole turn: a stream that was already sent and then went silent was
                    // billed, and repeating it pays twice. Nothing shown yet is not the same
                    // question as nothing sent (`#746`).
                    //
                    // `#1939`: only `Truncated` — a break *after* `send()` answered — is repeated
                    // here. Every other failure already ran `send()`'s own retry loop to the end, so
                    // repeating the turn ran it again from zero: `2 * (max_retries + 1)` requests
                    // for a report that still said `max_retries + 1` attempts.
                    // `#2187`: a `Truncated` stream is a failure *after* `send()` answered, so it is
                    // repeated only when the setting says a sent request may be repeated — the same
                    // rule `wait_before_retry` applies to one request. Without it a server that took
                    // the stream and then stalled was re-billed for a generation it had already run.
                    let retry = self.retry_after_send
                        && attempts == 0
                        && self.max_retries > 0
                        && shown.load(std::sync::atomic::Ordering::Relaxed) == 0
                        && e.provider_failure()
                            .is_some_and(|f| matches!(f, ProviderFailure::Truncated { .. }));
                    if !retry {
                        return Err(e);
                    }
                    attempts += 1;
                }
            }
        }
    }

    /// One streaming attempt: send, read the events, fold them into a message. No retries
    /// here — the caller owns the decision to repeat a whole turn.
    async fn stream_once(
        &self,
        body: &Value,
        on_delta: DeltaFn<'_>,
    ) -> Result<(Message, TurnUsage)> {
        // Timed from before the request, so time to first byte is part of the latency.
        let started = std::time::Instant::now();
        let mut resp = self.send(body).await?;
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"));
        if !is_sse {
            // The server ignored `stream: true` and sent an ordinary reply.
            return Self::read_json_reply_timed(resp, started, self.idle).await;
        }
        let mut parser = SseParser::default();
        let mut acc = StreamAccumulator::default();
        let mut received = 0usize;
        loop {
            let chunk = match tokio::time::timeout(self.idle, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => chunk,
                Ok(Ok(None)) => break,
                // Silence for a whole idle budget mid-stream: the server has stopped talking and
                // is not going to resume. This is a drop, not a slow reply.
                Err(_) => {
                    return Err(Error::Provider(ProviderFailure::Truncated {
                        message: format!(
                            "the endpoint sent nothing for {} s mid-reply",
                            self.idle.as_secs()
                        ),
                        streamed_chars: received,
                    }));
                }
                Ok(Err(e)) => {
                    // A connection that drops after the headers is a reply we were reading and
                    // did not finish — the same thing as a stream that stops early, and
                    // retryable on the same terms.
                    // `#1789`: the deepest cause, redacted — same reason as the body read above.
                    let message = if received == 0 {
                        format!(
                            "the connection dropped before the reply arrived: {}",
                            deepest_cause(&e)
                        )
                    } else {
                        format!("the connection dropped mid-reply: {}", deepest_cause(&e))
                    };
                    return Err(Error::Provider(ProviderFailure::Truncated {
                        message,
                        streamed_chars: received,
                    }));
                }
            };
            received += chunk.len();
            for event in parser.push(&chunk) {
                acc.push_event(&event, on_delta)?;
            }
            // `#2001`: refused the moment the parser says so, not at the end of the stream. A
            // reply already over the ceiling used to keep delivering deltas — which marked the turn
            // as "shown" and suppressed the one retry — and could fail on a later chunk with a
            // non-retryable error instead of this one.
            if parser.truncated() {
                return Err(over_the_ceiling("a line or event of the stream", received));
            }
        }
        for event in parser.finish() {
            acc.push_event(&event, on_delta)?;
        }
        // `#1423`: a line that went over the ceiling was refused, so what assembled is not the
        // reply the server sent. Refuse it as a truncated stream rather than hand back a short one.
        if parser.truncated() {
            return Err(over_the_ceiling("a line or event of the stream", received));
        }
        let usage_body = acc.usage_body();
        let msg = acc.finish()?;
        Ok((
            msg,
            TurnUsage::from_body(&usage_body, started.elapsed().as_millis() as u64),
        ))
    }

    /// Only remember usage when the server actually said something: the status line shows
    /// `--` rather than a zero it would read as "this turn was free".
    fn note_usage(&self, usage: TurnUsage) {
        if usage.is_empty() {
            self.record_usage(TurnUsage {
                latency_ms: usage.latency_ms,
                ..Default::default()
            });
        } else {
            self.record_usage(usage);
        }
    }
}

/// Which models an OpenAI-compatible server says it serves: `GET {base_url}/models`.
///
/// Written for `eclipse setup`, so it fails small and fast: the wizard wants "what can I
/// pick from?" and treats any failure as "ask the user to type a name". A server that
/// answers with something other than the OpenAI shape yields an empty list rather than an
/// error, because the endpoint exists but the answer is not usable either way.
pub async fn list_models(
    base_url: &str,
    api_key: Option<&str>,
    timeout: std::time::Duration,
) -> Result<Vec<String>> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    // Same rule as the chat client (`#1069`): no redirects, so the key is never carried to a host
    // `netguard` has not vetted. A 3xx here reads as "no list", which is what this helper wants.
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| Error::provider(format!("could not build an HTTP client: {e}")))?;
    let mut req = client.get(&url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let resp = req.send().await.map_err(|e| {
        Error::Provider(ProviderFailure::Transport {
            url: printable_url(&url),
            message: describe_transport(&e),
            sent: !e.is_connect(),
        })
    })?;
    let status = resp.status();
    let request_id = request_id(resp.headers());
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let failure = HttpFailure {
            status: status.as_u16(),
            // `#2000`: a non-2xx body keeps 600 characters, which is what `docs/TECHNICAL.md` says
            // for `HttpFailure`; this kept the 300 of an unreadable 2xx.
            body: text.chars().take(600).collect(),
            request_id,
            retry_after_secs: None,
            hint: None,
        };
        return Err(Error::Provider(
            if status.as_u16() == 401 || status.as_u16() == 403 {
                ProviderFailure::Unauthorized(failure)
            } else {
                ProviderFailure::Http(failure)
            },
        ));
    }
    let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        Error::Provider(ProviderFailure::Response {
            message: format!("{} did not answer with JSON: {e}", printable_url(&url)),
            body: Some(text.chars().take(300).collect()),
        })
    })?;
    let mut out: Vec<String> = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| r.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    out.dedup();
    Ok(out)
}

/// What an endpoint publishes about one model: its window, where it says one, and whether it says
/// the model can see pictures (`#2438`).
///
/// Two halves of one answer rather than two probes: `POST /api/show` on an Ollama host is the one
/// place a model's window *and* its `capabilities` are published, and asking twice about the same
/// model would be two round trips for one fact.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Advertised {
    /// The window the endpoint states for this model, or `None` where it states none.
    pub window: Option<usize>,
    /// `Some(true)`/`Some(false)` when the endpoint said, `None` when it said nothing — "can this
    /// model see a picture" is a claim from the config or the manifest for every other dialect.
    pub vision: Option<bool>,
}

/// Read the context window the endpoint advertises **for one model**, in one of the dialects
/// it may speak. Returns `None` on any failure and never fabricates a number: callers fall
/// back to their own budget, then to "no budget".
///
/// The model id is not optional. An endpoint may serve several models with different windows
/// (llama-swap does, namespaced as `provider/model`), and picking the first row that happens
/// to carry a figure would report someone else's window — the one bug this signature exists
/// to prevent.
///
/// Four dialects, tried in order:
/// 1. `/props?model=<id>` — routers that expose per-model props, which is the only props
///    answer that is about the model we asked for. A bare `/props` describes whichever model
///    the server happens to have loaded, so on a router that answers it `200` the bare dialect
///    reports someone else's window (`#3026`), which is why it is no longer asked first.
/// 2. `/props` at the root — llama.cpp's own `default_generation_settings.n_ctx`. A bare
///    `/props` describes the one model that server loaded, so when a single-model server
///    answers, its id is the one we asked about. Asked second, and not at all when the
///    per-model probe was refused with `409 Conflict`: that is a router saying the model is
///    not the one loaded, so the bare answer is the same wrong answer it just declined to give.
///
/// Both carry `autoload=false` (`#2495`). A router that swaps models on demand (llama-swap)
/// starts the model a `/props` names and stops whatever else was resident — so a probe that
/// asks without the guard is a swap trigger, not a question, and the gateway asks once a
/// minute. With the guard llama-swap answers `409 model X is not loaded; autoload=false
/// requests cannot start it` for a model it is not running (a `404` to the bare dialect,
/// `no model id could be identified`), the `!is_success` below skips it and dialect 3 answers
/// from `/models`, which already carries `context_length` for every lane. Measured on
/// llama-swap v284, 2026-12-22: unguarded, `GET /props?model=<other>` came back 404 after
/// 6.5 s with the resident lane evicted; guarded it came back 409 and left the lane alone,
/// and `GET /props?autoload=false` answered 404 without swapping — so the guard on both
/// URLs is safe.
/// 3. `/models` — an entry carrying `context_length`, `context_window`, `max_model_len`,
///    `n_ctx` or `meta.n_ctx`. Matched by id: exact first, then a tolerant match on the last
///    path segment (`x` configured, `mmnuc/x` served) so one endpoint's namespacing is not a
///    reason to show nothing. Only when the list holds exactly **one** row and nothing
///    matched is that row used — with one candidate the row cannot be the wrong model.
///    A multi-row list with no match yields `None` (shown as "no budget"), because a wrong
///    window is worse than a missing one: a too-small figure would trim real conversation if
///    this ever feeds the loop's budget, and mislead the reader even while it does not.
/// 4. Ollama's native `/api/show` (`#2438`) — `POST` with `{"model": "<id>"}` answers
///    `model_info.<arch>.context_length` and a `capabilities` array. It is the only place an
///    Ollama host publishes a window: on `https://ollama.com` measured 2026-12-20, `/props`,
///    `/props?model=` and `/v1/props` all answer 404 and `/v1/models` answers rows with no
///    figure at all. Tried last, because every other dialect's answer is cheaper and this one
///    sends a body.
pub async fn advertised_model(
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    timeout: std::time::Duration,
) -> Advertised {
    let base = base_url.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    // No redirects (`#1069`): this one carries the key to `/props`, `/models` and `/api/show`, and
    // a `Location` naming another host is not a place `netguard` agreed to talk to.
    //
    // `#2798`: `.ok().unwrap_or_default()` fell back to `reqwest::Client::default()`, which
    // follows up to 10 redirects and applies no timeout — the exact client `#1069` argued against,
    // carrying the route's bearer token. A build failure answers "the endpoint said nothing"
    // instead; there is no client to ask with.
    let Ok(client) = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return Advertised::default();
    };

    // 1 & 2: llama.cpp's props, per-model then bare. `autoload=false` on both (`#2495`):
    // llama-swap treats a props request without it as a dispatch and starts the model it names,
    // stopping whatever else was resident — a probe that swaps lanes is not a probe. llama.cpp
    // ignores the unknown query parameter and still answers its `n_ctx`.
    //
    // The per-model dialect goes first (`#3026`): it is the only props answer that is about the
    // model we asked for. A router that answers a **bare** `/props` with `200` reports whichever
    // model it happens to have loaded, so asking bare first returned that model's `n_ctx` — 328K
    // for the resident lane where the configured model's window is 512K.
    for (url, per_model) in [
        (
            format!("{root}/props?model={}&autoload=false", encode_query(model)),
            true,
        ),
        (format!("{root}/props?autoload=false"), false),
    ] {
        let mut req = client.get(url);
        if let Some(key) = api_key {
            req = req.bearer_auth(key);
        }
        let Ok(resp) = req.send().await else { continue };
        // `409 Conflict` is a router answering the per-model question with "that model is not the
        // one loaded, and `autoload=false` forbids starting it". The bare `/props` it would be
        // asked next describes exactly the model it just said is not ours, so there is nothing to
        // learn from it — skip to `/models`, then `/api/show` (`#3026`).
        if per_model && resp.status() == reqwest::StatusCode::CONFLICT {
            break;
        }
        if !resp.status().is_success() {
            continue;
        }
        let Ok(body) = resp.json::<serde_json::Value>().await else {
            continue;
        };
        if let Some(n) = body
            .pointer("/default_generation_settings/n_ctx")
            .and_then(serde_json::Value::as_u64)
            .filter(|n| *n > 0)
        {
            return Advertised {
                window: Some(n as usize),
                vision: None,
            };
        }
    }

    // 3: the model list, matched by id.
    if let Some(n) = window_from_model_list(&client, base, api_key, model).await {
        return Advertised {
            window: Some(n),
            vision: None,
        };
    }

    // 4: Ollama's native `/api/show` (`#2438`).
    ollama_show(&client, root, api_key, model).await
}

/// Dialect 3: the OpenAI-style `/models` list, matched by id.
async fn window_from_model_list(
    client: &reqwest::Client,
    base: &str,
    api_key: Option<&str>,
    model: &str,
) -> Option<usize> {
    let mut req = client.get(format!("{base}/models"));
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let Ok(resp) = req.send().await else {
        return None;
    };
    if !resp.status().is_success() {
        return None;
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        return None;
    };
    let rows = body
        .get("data")
        .and_then(serde_json::Value::as_array)?
        .as_slice();

    fn id_of(row: &serde_json::Value) -> &str {
        row.get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    }
    let figure_of = |row: &serde_json::Value| -> Option<usize> {
        for pointer in [
            "/context_length",
            "/context_window",
            "/max_model_len",
            "/n_ctx",
            "/meta/n_ctx",
        ] {
            if let Some(n) = row
                .pointer(pointer)
                .and_then(serde_json::Value::as_u64)
                .filter(|n| *n > 0)
            {
                return Some(n as usize);
            }
        }
        None
    };

    if let Some(row) = rows.iter().find(|r| id_of(r) == model) {
        return figure_of(row);
    }
    if let Some(row) = rows.iter().find(|r| id_matches_loosely(id_of(r), model)) {
        return figure_of(row);
    }
    // One row and nothing matched: it is the only model there is.
    match rows {
        [only] => figure_of(only),
        _ => None,
    }
}

/// Dialect 4: Ollama's native `POST /api/show` (`#2438`).
///
/// The one place an Ollama host publishes a model's window and its capabilities: the OpenAI-ish
/// `/props` and `/v1/models` dialects answer nothing for these models (`https://ollama.com`
/// measured 2026-12-20: `/props`, `/props?model=` and `/v1/props` all 404, `/v1/models` lists 29
/// rows with no context figure). The answer carries the window under `model_info.<arch>.context_length`
/// — the arch key is the model family (`deepseek_v41`, `llama`, …) and so is not known here, which
/// is why the walk looks for any key that ends in `context_length` — and a `capabilities` array
/// whose `vision` entry is the only place "can this model see a picture" is published rather than
/// guessed from a manifest.
///
/// Any failure — no such route, a 404, a body without the field, a host that is not an Ollama one
/// — is an empty [`Advertised`], never a guessed number.
async fn ollama_show(
    client: &reqwest::Client,
    root: &str,
    api_key: Option<&str>,
    model: &str,
) -> Advertised {
    let mut req = client
        .post(format!("{root}/api/show"))
        .json(&serde_json::json!({ "model": model }));
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    let Ok(resp) = req.send().await else {
        return Advertised::default();
    };
    if !resp.status().is_success() {
        return Advertised::default();
    }
    let Ok(body) = resp.json::<serde_json::Value>().await else {
        return Advertised::default();
    };
    Advertised {
        window: window_from_ollama_show(&body),
        vision: vision_from_ollama_show(&body),
    }
}

/// `model_info.<arch>.context_length` for whichever arch the answer names (`#2438`).
///
/// The arch key is the model family and is not ours to know, so every key is tried. Two shapes
/// reach us and both are read: a **dotted** key at one level (`"deepseek_v41.context_length":
/// 1048576`, which is what `ollama.com` answers — `/api/show`'s `model_info` is one flat map of
/// `"<arch>.<field>"` names) and a nested object (`{"deepseek_v41": {"context_length": …}}`,
/// which a proxy may hand back). `context_length` is the field Ollama publishes; `n_ctx_train` is
/// the same model's training context and is deliberately not accepted — it is not the window the
/// server will serve, and quoting it would overstate what fits.
pub fn window_from_ollama_show(body: &serde_json::Value) -> Option<usize> {
    let positive = |v: &serde_json::Value| v.as_u64().filter(|n| *n > 0).map(|n| n as usize);
    if let Some(info) = body
        .get("model_info")
        .and_then(serde_json::Value::as_object)
    {
        // `#2465`: `general.architecture` names the key that is this model's, and `model_info` is
        // a `BTreeMap` read in key order — so a multimodal payload's `clip.context_length` of 512
        // won over `llama.context_length` of 131072. The named arch is consulted first, both as a
        // dotted key and as a nested object, and only then does every key get tried.
        if let Some(arch) = info
            .get("general.architecture")
            .and_then(serde_json::Value::as_str)
        {
            if let Some(n) = info
                .get(&format!("{arch}.context_length"))
                .and_then(positive)
                .or_else(|| {
                    info.get(arch)
                        .and_then(|v| v.get("context_length"))
                        .and_then(positive)
                })
            {
                return Some(n);
            }
        }
        // Flat: `"<arch>.context_length"`.
        //
        // `#2797`: a payload with no `general.architecture` (or one spelled differently from the
        // key prefix) fell through to `find_map` over the map in *key* order, so `clip.` — the
        // vision encoder's 512 — won over `llama.`'s 131072 and the model was compacted at 512.
        // The largest positive figure is this model's window; the auxiliary projector prefixes
        // (`clip.`, `mmproj.`) are skipped outright, since they never carry it.
        if let Some(n) = info
            .iter()
            .filter(|(k, _)| {
                (k.ends_with(".context_length") || k.as_str() == "context_length")
                    && !k.starts_with("clip.")
                    && !k.starts_with("mmproj.")
            })
            .filter_map(|(_, v)| positive(v))
            .max()
        {
            return Some(n);
        }
        // Nested: `{"<arch>": {"context_length": …}}` — the same rule, and the same skip (`#3154`).
        if let Some(n) = info
            .iter()
            .filter(|(k, _)| {
                !matches!(k.as_str(), "clip" | "mmproj")
                    && !k.starts_with("clip.")
                    && !k.starts_with("mmproj.")
            })
            .filter_map(|(_, v)| v.get("context_length"))
            .filter_map(positive)
            .max()
        {
            return Some(n);
        }
    }
    // A flat `context_length` on the body itself is what a newer Ollama answers.
    body.get("context_length").and_then(positive)
}

/// Whether the endpoint says this model can see a picture (`#2438`).
///
/// `capabilities` is a list of words — `completion`, `thinking`, `tools`, `vision` — and only the
/// last of those answers this question. A body with no `capabilities` at all returns `None`: the
/// capability is then whatever the config or the manifest claims, which is every other dialect.
pub fn vision_from_ollama_show(body: &serde_json::Value) -> Option<bool> {
    let caps = body.get("capabilities")?.as_array()?;
    Some(
        caps.iter()
            .any(|c| c.as_str().is_some_and(|w| w.eq_ignore_ascii_case("vision"))),
    )
}

/// The window alone, for the callers that only ask about that (`#2438` keeps this signature: the
/// capability is a second question and its answer is a different field on a different struct).
pub async fn advertised_context_window(
    base_url: &str,
    api_key: Option<&str>,
    model: &str,
    timeout: std::time::Duration,
) -> Option<usize> {
    advertised_model(base_url, api_key, model, timeout)
        .await
        .window
}

/// `mmnuc/inkling-2-mini` against `inkling-2-mini` (and the reverse): the last path segment is
/// the model's own name, and a router's prefix is about which box serves it, not which model
/// it is. Nothing else is tolerated — a substring match would make `qwen-3.8-27b` answer for
/// `qwen-3.8-125b`.
fn id_matches_loosely(served: &str, configured: &str) -> bool {
    let tail = |s: &str| s.rsplit('/').next().unwrap_or(s).to_string();
    !served.is_empty() && !configured.is_empty() && tail(served) == tail(configured)
}

/// Percent-encode what a model id may not carry in a query string. Ids are usually plain
/// names, but llama-swap namespaces them with `/`, which is not.
fn encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolSpec, ToolSpecFunction};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Notify;

    fn cfg(base: &str) -> ProviderConfig {
        ProviderConfig {
            base_url: base.into(),
            model: "m".into(),
            api_key: Some("k".into()),
            retry_base_delay_ms: 20,
            ..ProviderConfig::default()
        }
    }

    /// A provider without patch support must refuse a non-empty patch: silently dropping it
    /// makes the model look irrational for a reason nothing records.
    #[tokio::test]
    async fn a_provider_that_cannot_patch_says_so_instead_of_dropping_it() {
        struct Plain;
        #[async_trait]
        impl ChatProvider for Plain {
            async fn chat(&self, _m: &[Message], _t: &[ToolSpec]) -> Result<Message> {
                Ok(Message::assistant("ok"))
            }
        }
        let patch = crate::hooks::RequestPatch {
            tool_choice: Some(crate::hooks::ToolChoice::Required),
            ..Default::default()
        };
        let err = Plain
            .chat_stream_patched(&[], &[], &|_| {}, &patch)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot apply a request patch"), "{err}");
        assert!(
            err.contains("tool_choice"),
            "the error names what was set: {err}"
        );

        // An empty patch is no patch: the plain path still works.
        let ok = Plain
            .chat_stream_patched(&[], &[], &|_| {}, &crate::hooks::RequestPatch::default())
            .await
            .unwrap();
        assert_eq!(ok.0.content.as_deref(), Some("ok"));
    }

    #[test]
    fn requires_base_url_and_trims_slash() {
        assert!(OpenAiProvider::new(&ProviderConfig::default()).is_err());
        let p = OpenAiProvider::new(&cfg("http://h/v1/")).unwrap();
        assert_eq!(p.url, "http://h/v1/chat/completions");
    }

    /// `#1069`: a redirect is a failure, not a hop. reqwest's default policy follows ten of them,
    /// re-sending the POST — prompt included — and the bearer token to whatever host `Location`
    /// names, which is a host `netguard` never vetted.
    #[tokio::test]
    async fn a_redirect_is_refused_rather_than_followed_with_the_prompt_and_the_key() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // The host a redirect would point at. Nothing may ever connect to it.
        let bait = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bait_url = format!("http://{}/v1/chat/completions", bait.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let watcher = tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_millis(500), bait.accept())
                .await
                .is_ok()
            {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {bait_url}\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n"
        );
        let redirector = tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let _ = read_request(&mut s).await;
                let _ = s.write_all(response.as_bytes()).await;
                let _ = s.flush().await;
            }
        });

        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat(&[Message::user("the prompt")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 307"), "{err}");
        assert!(
            err.contains("redirect"),
            "the failure has to say what happened: {err}"
        );
        assert!(
            err.contains(&bait_url),
            "and name the address the server pointed at: {err}"
        );
        redirector.await.ok();
        watcher.await.ok();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the redirect target received a request: the prompt and the key travelled"
        );
    }

    /// `#2798`: the probe client's `Policy::none()` is the point — but `.ok().unwrap_or_default()`
    /// meant a **build failure** silently handed back `reqwest::Client::default()`, which follows
    /// ten redirects and applies no timeout, carrying the route's bearer token to whatever host
    /// `Location` names.
    ///
    /// **What this test does not prove:** a `Client::builder().build()` failure is not inducible
    /// from a test, so the old `.unwrap_or_default()` and the new `let Ok(..) else { return }`
    /// answer identically here. What it *does* pin is the invariant the old fallback broke — that
    /// a redirect answering the probe is a refusal, not a hop — so the redirect target is never
    /// asked and no window is invented.
    #[tokio::test]
    async fn a_redirect_answer_to_the_probe_is_not_followed() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let bait = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bait_url = format!("http://{}/props", bait.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let watcher = tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_millis(500), bait.accept())
                .await
                .is_ok()
            {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nlocation: {bait_url}\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n"
        );
        let redirector = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok(Ok((mut s, _))) =
                    tokio::time::timeout(Duration::from_millis(400), listener.accept()).await
                else {
                    break;
                };
                let _ = read_request(&mut s).await;
                let _ = s.write_all(response.as_bytes()).await;
                let _ = s.flush().await;
            }
        });

        let seen =
            advertised_model(&base, Some("sk-secret"), "m", Duration::from_millis(500)).await;
        assert_eq!(seen.window, None, "a redirect is not a window");
        assert_eq!(seen.vision, None);
        redirector.await.ok();
        watcher.await.ok();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "the redirect target received a request: the probe followed a Location with the key"
        );
    }

    /// `#1700`: reqwest's own sentence carries the raw URL, and when the error has no inner source
    /// that sentence *is* the whole message. The `url` field beside it is passed through
    /// `printable_url`; this field was not, so the credential the failure hid appeared one line
    /// below it in the same message.
    #[test]
    fn a_transport_message_does_not_print_the_credential_the_url_field_hides() {
        #[derive(Debug)]
        struct Plain(String);
        impl std::fmt::Display for Plain {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl std::error::Error for Plain {}

        let said = deepest_cause(&Plain(
            "error sending request for url (https://alice:hunter2@gw.internal/v1/chat?token=sk-live-42)"
                .to_string(),
        ));
        assert!(!said.contains("hunter2"), "the userinfo is printed: {said}");
        assert!(
            !said.contains("sk-live-42"),
            "the query secret is printed: {said}"
        );
        assert!(
            said.contains("gw.internal"),
            "the host is what makes the sentence useful: {said}"
        );
    }

    /// `#1789`: a `Debug` line is read by a person and pasted into a bug report, and the address it
    /// names carries the credential. The failure messages beside it were redacted; this one was not.
    #[test]
    fn the_provider_debug_line_names_the_address_without_its_credential() {
        let p = OpenAiProvider::new(&cfg("https://alice:hunter2@gw.internal/v1?token=sk-live-9"))
            .unwrap();
        let said = format!("{p:?}");
        assert!(!said.contains("hunter2"), "the userinfo is printed: {said}");
        assert!(
            !said.contains("sk-live-9"),
            "the query secret is printed: {said}"
        );
        assert!(
            said.contains("gw.internal"),
            "the host is what makes the line useful: {said}"
        );
    }

    /// `#1701`: the `Location` of a 3xx is the server's text, and it can carry the token the request
    /// just sent. The hint named it verbatim.
    #[test]
    fn a_redirect_hint_does_not_print_the_token_in_the_location_header() {
        let p = OpenAiProvider::new(&cfg("http://127.0.0.1:9/v1")).unwrap();
        let said = p
            .explain(
                307,
                "",
                &json!({}),
                Some("https://alice:hunter2@elsewhere.internal/v1?token=sk-live-7"),
            )
            .expect("a redirect is explained rather than reported as a bare status");
        assert!(!said.contains("hunter2"), "{said}");
        assert!(!said.contains("sk-live-7"), "{said}");
        assert!(
            said.contains("elsewhere.internal"),
            "the address the server named is the point of the hint: {said}"
        );
    }

    #[test]
    fn reasoning_is_round_tripped_only_when_the_profile_wants_it() {
        let mut m = Message::assistant("done");
        m.reasoning = Some("thinking".into());
        let openai = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        assert_eq!(
            openai.request_body(&[m.clone()], &[])["messages"][0]["reasoning_content"],
            json!("thinking")
        );
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        let local = OpenAiProvider::new(&c).unwrap();
        let body = local.request_body(&[m], &[]);
        assert!(
            body["messages"][0].get("reasoning_content").is_none(),
            "a backend that did not ask for it must not see it: {body}"
        );
    }

    /// Reasoning belongs to the turn that produced it. Once the user has spoken again, that
    /// thinking is text the model already spent and acted on — re-sending it charges every later
    /// request for a decision that has been made, and a long session pays for all of them.
    #[test]
    fn reasoning_stops_at_the_end_of_its_turn() {
        let p = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();

        let mut first = Message::assistant("worked on the old thing");
        first.reasoning = Some("old thinking".into());
        let mut second = Message::assistant("tool call in the live turn");
        second.reasoning = Some("live thinking".into());

        let history = [
            Message::user("do the old thing"),
            first,
            Message::tool_result("c1", "ok"),
            Message::user("now do the new thing"),
            second,
        ];
        let body = p.request_body(&history, &[]);
        let msgs = body["messages"].as_array().unwrap();

        assert!(
            msgs[1].get("reasoning_content").is_none(),
            "the finished turn's thinking is not sent again: {body}"
        );
        assert_eq!(
            msgs[4]["reasoning_content"],
            json!("live thinking"),
            "the turn in progress still carries its own plan: {body}"
        );
    }

    #[test]
    fn request_body_shape() {
        let p = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        let b = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(b["model"], "m");
        assert_eq!(b["messages"][0]["role"], "user");
        assert!(b.get("tools").is_none());
    }

    #[test]
    fn temperature_is_sent_without_float_noise() {
        let mut c = cfg("http://h/v1");
        c.temperature = Some(0.7);
        let p = OpenAiProvider::new(&c).unwrap();
        let b = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(b["temperature"].to_string(), "0.7");
    }

    /// `#2334`: a cassette stores what a request asks with, apart from the conversation, so a replay
    /// can tell another model or temperature from the one recorded. `messages` is left out because
    /// the cassette compares it on its own.
    #[test]
    fn the_settings_a_cassette_stores_are_the_body_without_its_messages() {
        let mut c = cfg("http://h/v1");
        c.temperature = Some(0.2);
        let p = OpenAiProvider::new(&c).unwrap();
        let settings = p
            .request_settings()
            .expect("an OpenAI-compatible provider knows what it would send");
        assert_eq!(settings["model"], "m");
        assert_eq!(settings["temperature"].to_string(), "0.2");
        assert!(
            settings.get("messages").is_none(),
            "the conversation is compared on its own: {settings}"
        );

        let mut other = cfg("http://h/v1");
        other.model = "other".into();
        let other = OpenAiProvider::new(&other).unwrap();
        assert_ne!(
            other.request_settings().unwrap(),
            settings,
            "another model is another request"
        );
    }

    /// `#2398`: the settings a cassette compares left the tool half of the request out, because
    /// `request_body` writes `tools`/`tool_choice` only when the turn carries tools — and this body
    /// never does. A recording made under `auto` then matched a replay under `required`, and the
    /// old reply came back instead of the divergence.
    #[test]
    fn a_cassettes_settings_name_the_tool_choice_and_whether_tools_are_taken() {
        let mut auto = cfg("http://h/v1");
        auto.tool_choice = Some(crate::hooks::ToolChoice::Auto);
        let auto = OpenAiProvider::new(&auto).unwrap();
        let settings = auto.request_settings().unwrap();
        assert_eq!(settings["tool_choice"], json!("auto"));

        let mut required = cfg("http://h/v1");
        required.tool_choice = Some(crate::hooks::ToolChoice::Required);
        let required = OpenAiProvider::new(&required).unwrap();
        assert_ne!(
            settings,
            required.request_settings().unwrap(),
            "another tool_choice is another request"
        );

        // A backend that takes no `tools` array at all is a different request with the same choice.
        let mut plain = ProviderProfile::builtin("openai").unwrap();
        plain.supports_tools = false;
        let plain = OpenAiProvider::with_profiles(&cfg("http://h/v1"), &[plain]).unwrap();
        let plain = plain.request_settings().unwrap();
        assert_eq!(plain["supports_tools"], json!(false));
        assert_ne!(
            plain, settings,
            "whether the backend takes tools is part of the request"
        );
    }

    /// `#2468`: `request_settings` built from `request_body(&[], &[])`, where `stream`,
    /// `stream_usage`, `send_reasoning` and `tool_images` change nothing — so a recording made
    /// under one setting compared equal to a replay under another and the old reply came back.
    #[test]
    fn a_cassettes_settings_name_stream_reasoning_and_tool_images() {
        // `stream` defaults to true, so the non-streaming case is the one spelled out.
        let mut non_streaming = cfg("http://h/v1");
        non_streaming.stream = false;
        let plain = OpenAiProvider::new(&non_streaming).unwrap();
        let settings = plain.request_settings().unwrap();
        assert_eq!(settings["stream"], json!(false));
        assert!(
            settings.get("stream_options").is_none(),
            "a non-streaming request asks for no stream options: {settings}"
        );
        // The default profile is `openai`, whose `send_reasoning` is on.
        assert_eq!(settings["send_reasoning"], json!(true));
        assert_eq!(settings["tool_images"], json!("followup"));

        let streamed = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        assert_ne!(
            streamed.request_settings().unwrap(),
            settings,
            "a streamed request is not the same request"
        );
        assert_eq!(streamed.request_settings().unwrap()["stream"], json!(true));
        assert_eq!(
            streamed.request_settings().unwrap()["stream_options"],
            json!({"include_usage": true})
        );

        // Round-tripping the assistant's reasoning is a different body on the wire: the same
        // base config, so `send_reasoning` is the one key that moved.
        let mut reasoning = ProviderProfile::builtin("openai").unwrap();
        reasoning.send_reasoning = false;
        let reasoning = OpenAiProvider::with_profiles(&non_streaming, &[reasoning]).unwrap();
        assert_ne!(
            reasoning.request_settings().unwrap(),
            settings,
            "whether reasoning is echoed back is part of the request"
        );

        // Where a tool's picture rides is a different message shape — again the only key moved.
        let mut native = cfg("http://h/v1");
        native.stream = false;
        native.tool_images = crate::config::ToolImages::Native;
        let native = OpenAiProvider::new(&native).unwrap();
        assert_ne!(
            native.request_settings().unwrap(),
            settings,
            "where a tool's picture goes is part of the request"
        );
    }

    #[test]
    fn parses_text_and_tool_call_replies() {
        let m =
            parse_response(&json!({"choices":[{"message":{"role":"assistant","content":"yo"}}]}))
                .unwrap();
        assert_eq!(m.content.as_deref(), Some("yo"));
        let m = parse_response(&json!({"choices":[{"message":{"role":"assistant","content":null,
            "tool_calls":[{"id":"","type":"function","function":{"name":"shell","arguments":"{}"}}]}}]}))
        .unwrap();
        assert_eq!(m.tool_calls[0].function.name, "shell");
        assert_eq!(m.tool_calls[0].id, "call_0");
        assert!(parse_response(&json!({"error":"x"})).is_err());
    }

    /// Reads one HTTP request (headers plus any content-length body) off `s`.
    async fn read_request(s: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            let n = s.read(&mut chunk).await.unwrap();
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).to_string();
            if let Some(idx) = text.find("\r\n\r\n") {
                let len = text[..idx]
                    .to_lowercase()
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("content-length: ")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if buf.len() >= idx + 4 + len {
                    break;
                }
            }
            if n == 0 {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    /// One-shot HTTP server: returns the raw request it received.
    async fn serve_once(status: &str, body: &str) -> (String, tokio::task::JoinHandle<String>) {
        serve_once_typed(status, "application/json", body).await
    }

    /// Answers with headers announcing a body, then never sends it: a proxy mid-shutdown, or a
    /// server whose backend died after the status line. The connection stays open on purpose.
    async fn serve_headers_then_stall(status: &str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: 4096\r\nconnection: close\r\n\r\n"
        );
        let h = tokio::spawn(async move {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let _ = read_request(&mut s).await;
            let _ = s.write_all(response.as_bytes()).await;
            let _ = s.flush().await;
            // Hold the socket open with no body: the read has nothing to time out on unless the
            // caller brought its own budget.
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        (base, h)
    }

    async fn serve_once_typed(
        status: &str,
        content_type: &str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            s.write_all(response.as_bytes()).await.unwrap();
            req
        });
        (base, h)
    }

    /// SSE server whose first connection carries `first` and closes (a cut stream), and whose
    /// second connection answers normally. Counts the connections it served.
    async fn serve_sse_cut_then_ok(
        first: &'static str,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut seen = 0;
            for attempt in 0..2 {
                let Ok(Ok((mut s, _))) =
                    tokio::time::timeout(Duration::from_millis(700), listener.accept()).await
                else {
                    break;
                };
                let _ = read_request(&mut s).await;
                seen += 1;
                let body = if attempt == 0 {
                    first.to_string()
                } else {
                    "data: {\"choices\":[{\"delta\":{\"content\":\"whole\"},\"finish_reason\":\"stop\"}]}\n\n\
                     data: [DONE]\n\n"
                        .to_string()
                };
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
                    .await;
                let _ = s.write_all(body.as_bytes()).await;
                let _ = s.flush().await;
                drop(s);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            seen
        });
        (base, h)
    }

    /// Streaming server that keeps talking: `n` token events, `gap_ms` apart, then `[DONE]`.
    /// A reply that takes far longer than the idle budget, one short wait at a time.
    async fn serve_sse_trickle(n: usize, gap_ms: u64) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut s).await;
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            for i in 0..n {
                let ev = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"t{i} \"}} ,\"index\":0}}]}}\n\n"
                );
                s.write_all(ev.as_bytes()).await.unwrap();
                s.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(gap_ms)).await;
            }
            let _ = s.write_all(b"data: [DONE]\n\n").await;
            let _ = s.flush().await;
        });
        (base, h)
    }

    /// Streaming server that says one thing and then goes quiet without closing: exactly what a
    /// wedged endpoint looks like from the client's side.
    async fn serve_sse_then_silence(silence: Duration) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut s).await;
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            s.write_all(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"},\"index\":0}]}\n\n",
            )
            .await
            .unwrap();
            s.flush().await.unwrap();
            tokio::time::sleep(silence).await;
        });
        (base, h)
    }

    /// The bug a 120 s total timeout on the client caused: a local model that thinks for two
    /// minutes at ~100 tokens/s produces 12 000 tokens and was guillotined one token from the
    /// end, with an error that blamed the server ("the connection dropped mid-reply"). A reply
    /// that keeps arriving is not a reply that has hung: the budget is *silence*, not elapsed.
    #[tokio::test]
    async fn a_reply_that_keeps_arriving_outlives_the_timeout_it_started_under() {
        // One second of budget; four seconds of reply, 200 ms at a time, through the streaming
        // path the TUI and the dashboard both use.
        let (base, h) = serve_sse_trickle(20, 200).await;
        let mut c = cfg(&base);
        c.timeout_secs = 1;
        let p = OpenAiProvider::new(&c).unwrap();
        let reply = p
            .chat_stream_patched(
                &[Message::user("think for a while")],
                &[],
                &|_: crate::stream::Delta| {},
                &crate::hooks::RequestPatch::default(),
            )
            .await
            .unwrap();
        let text = reply.0.content.unwrap_or_default();
        assert!(text.contains("t19"), "the last token arrived: {text:?}");
        assert_eq!(text.matches('t').count(), 20);
        assert!(
            reply.1.is_some(),
            "the reply carries what it cost: {:?}",
            reply.1
        );
        h.await.ok();
    }

    /// The reported latency must include the wait for the response: for a local reasoning
    /// model that wait is most of the turn, and a status line built on a latency that
    /// excluded it reports a speed the model never had.
    #[tokio::test]
    async fn streaming_latency_includes_the_wait_for_the_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut s).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            s.write_all(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
            .await
            .unwrap();
            let _ = s.flush().await;
        });
        let c = cfg(&base);
        let p = OpenAiProvider::new(&c).unwrap();
        let reply = p
            .chat_stream_patched(
                &[Message::user("hi")],
                &[],
                &|_: crate::stream::Delta| {},
                &crate::hooks::RequestPatch::default(),
            )
            .await
            .unwrap();
        let latency = reply.1.as_ref().map(|u| u.latency_ms).unwrap_or(0);
        assert!(
            latency >= 200,
            "the wait for the response is part of the latency: {latency} ms"
        );
        h.await.ok();
    }

    /// The same rule at the other door: a server that ignores `stream: true` answers with one
    /// ordinary body, and that body is read in chunks under the same idle budget. Reading it with
    /// one `timeout` over `resp.text()` would cap the reply's length in seconds again.
    #[tokio::test]
    async fn a_whole_body_that_keeps_arriving_is_read_past_the_budget_too() {
        let (base, h) = serve_sse_trickle(20, 200).await;
        let mut c = cfg(&base);
        c.timeout_secs = 1;
        let p = OpenAiProvider::new(&c).unwrap();
        // `chat` is the non-streaming entry point: it reads the body as JSON, and the trickle
        // server's body is not JSON — so the assertion is on *which* error comes back. A budget
        // applied to elapsed time would say "sent nothing for 1 s"; a body read correctly gets to
        // parse it and complains about the content instead.
        let err = p
            .chat(&[Message::user("hi")], &[])
            .await
            .expect_err("trickled SSE is not JSON");
        let text = err.to_string();
        assert!(!text.contains("sent nothing"), "read to the end: {text}");
        h.await.ok();
    }

    /// The failing half of the same door. An endpoint that answers `503` and then stalls the body
    /// used to wedge the run here for ever: `send()`'s budget ends at the headers, and the error
    /// body was read with no ceiling. It is now bounded by the same `idle` budget, and an
    /// unreadable body is an empty one — the status is the finding either way.
    #[tokio::test]
    async fn a_failed_attempt_whose_body_stalls_is_bounded_by_the_idle_budget() {
        let (base, h) = serve_headers_then_stall("503 Service Unavailable").await;
        let mut c = cfg(&base);
        c.timeout_secs = 1;
        c.max_retries = 0;
        let p = OpenAiProvider::new(&c).unwrap();
        let err =
            tokio::time::timeout(Duration::from_secs(15), p.chat(&[Message::user("hi")], &[]))
                .await
                .expect("the body read is bounded: without the fix this never returns")
                .expect_err("503 is a failure");
        let text = err.to_string();
        assert!(
            text.contains("503"),
            "the status survives an unreadable body: {text}"
        );
        h.abort();
    }

    /// The other half of the rule: silence past the budget is a real drop, and the message has to
    /// say which rule was broken — an idle budget, not a dropped socket.
    #[tokio::test]
    async fn a_stream_that_goes_silent_mid_reply_names_the_silence() {
        let (base, h) = serve_sse_then_silence(Duration::from_secs(3)).await;
        let mut c = cfg(&base);
        c.timeout_secs = 1;
        c.max_retries = 0;
        let p = OpenAiProvider::new(&c).unwrap();
        let err = p
            .chat(&[Message::user("go quiet")], &[])
            .await
            .expect_err("silence must not be reported as a finished reply");
        let text = err.to_string();
        assert!(text.contains("sent nothing for 1 s"), "{text}");
        h.abort();
    }

    /// Streaming server: sends `first`, holds `rest` back until `gate` is notified, then
    /// closes the connection (body delimited by close, like many SSE servers).
    async fn serve_sse(
        first: &'static str,
        gate: Arc<Notify>,
        rest: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_request(&mut s).await;
            s.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            s.write_all(first.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            gate.notified().await;
            s.write_all(rest.as_bytes()).await.unwrap();
            req
        });
        (base, h)
    }

    #[tokio::test]
    async fn chat_posts_to_configured_endpoint_with_bearer_key() {
        let (base, h) = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"pong"}}]}"#,
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p.chat(&[Message::user("ping")], &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("pong"));
        let req = h.await.unwrap().to_lowercase();
        assert!(req.starts_with("post /v1/chat/completions"), "{req}");
        assert!(req.contains("authorization: bearer k"));
        assert!(req.contains("\"ping\""));
    }

    #[tokio::test]
    async fn chat_surfaces_http_errors() {
        let (base, _h) = serve_once("401 Unauthorized", r#"{"error":"bad key"}"#).await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("401") && err.contains("bad key"), "{err}");
    }

    #[tokio::test]
    async fn stream_delivers_deltas_before_the_reply_is_complete() {
        let gate = Arc::new(Notify::new());
        let (base, h) = serve_sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\nda",
            gate.clone(),
            "ta: {\"choices\":[{\"delta\":{\"content\":\"!\"},\"finish_reason\":\"stop\"}]}\n\n\
             data: [DONE]\n\n",
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let seen = Mutex::new(Vec::<String>::new());
        // Releases the rest of the body only once two deltas have been observed, so a
        // provider that buffered the whole response would hang until the timeout.
        let sink = |d: crate::stream::Delta| {
            if let crate::stream::Delta::Text(t) = d {
                let mut seen = seen.lock().unwrap();
                seen.push(t);
                if seen.len() == 2 {
                    gate.notify_one();
                }
            }
        };
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            p.chat_stream(&[Message::user("hi")], &[], &sink),
        )
        .await
        .expect("stream was not delivered incrementally")
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["Hel", "lo", "!"]);
        assert_eq!(reply.content.as_deref(), Some("Hello!"));
        let req = h.await.unwrap();
        assert!(req.contains("\"stream\":true"), "{req}");
    }

    #[tokio::test]
    async fn stream_assembles_tool_calls() {
        let gate = Arc::new(Notify::new());
        gate.notify_one();
        let (base, _h) = serve_sse(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"command\\\"\"}}]}}]}\n\n",
            gate,
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":\\\"ls\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(reply.tool_calls[0].id, "c1");
        assert_eq!(
            reply.tool_calls[0].function.arguments,
            r#"{"command":"ls"}"#
        );
    }

    #[tokio::test]
    async fn stream_cut_short_is_an_error_not_a_reply() {
        let gate = Arc::new(Notify::new());
        gate.notify_one();
        let (base, _h) = serve_sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n",
            gate,
            "",
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("before the model finished"), "{err}");
    }

    #[tokio::test]
    async fn stream_falls_back_to_plain_json_replies() {
        let (base, h) = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"whole"}}]}"#,
        )
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let deltas = Mutex::new(0);
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {
                *deltas.lock().unwrap() += 1
            })
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("whole"));
        assert_eq!(*deltas.lock().unwrap(), 0);
        assert!(h.await.unwrap().contains("\"stream\":true"));
    }

    #[tokio::test]
    async fn streaming_can_be_disabled_and_errors_still_surface() {
        let mut c = cfg("http://unused/v1");
        c.stream = false;
        let (base, h) = serve_once(
            "200 OK",
            r#"{"choices":[{"message":{"role":"assistant","content":"plain"}}]}"#,
        )
        .await;
        c.base_url = base;
        let p = OpenAiProvider::new(&c).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("plain"));
        assert!(!h.await.unwrap().contains("\"stream\""));

        let (base, _h) = serve_once("500 Internal Server Error", "boom").await;
        let mut c = cfg(&base);
        c.max_retries = 0;
        let p = OpenAiProvider::new(&c).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("500") && err.contains("boom"), "{err}");
    }

    /// Serves one canned `(status, extra headers, body)` per connection, in order, and
    /// returns how many requests it saw.
    async fn serve_script(
        script: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut seen = 0;
            for (status, headers, body) in script {
                let accepted = tokio::time::timeout(Duration::from_millis(500), listener.accept());
                let Ok(Ok((mut s, _))) = accepted.await else {
                    break;
                };
                read_request(&mut s).await;
                seen += 1;
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (base, h)
    }

    /// `serve_script`, but it also keeps the **request line** of every request it answered.
    ///
    /// `serve_script` only counts, so none of the window-probe tests could say which URL was
    /// asked — which is how the probe came to send a bare `/props` that makes llama-swap swap
    /// models (`#2495`). This is the same script, and the caller reads the URLs back.
    async fn serve_script_recording(
        script: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, headers, body) in script {
                let accepted = tokio::time::timeout(Duration::from_millis(500), listener.accept());
                let Ok(Ok((mut s, _))) = accepted.await else {
                    break;
                };
                let req = read_request(&mut s).await;
                seen.push(req.lines().next().unwrap_or_default().to_string());
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        (base, h)
    }

    const OK_BODY: &str = r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#;

    /// A server that accepts the connection, reads the request, and says nothing at all —
    /// not even headers — while counting how many times it was asked. This is the state the
    /// request-level idle timeout exists for; a mid-reply silence is a different failure.
    async fn serve_silent_counting(silence: Duration) -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut held = Vec::new();
            let mut seen = 0usize;
            let deadline = tokio::time::Instant::now() + silence;
            while tokio::time::Instant::now() < deadline {
                if let Ok(Ok((mut s, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                {
                    read_request(&mut s).await;
                    seen += 1;
                    held.push(s);
                }
            }
            seen
        });
        (base, h)
    }

    /// A non-streamed endpoint that answers nothing until the whole reply is ready.
    async fn serve_json_after(delay: Duration) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            read_request(&mut s).await;
            tokio::time::sleep(delay).await;
            let body =
                r#"{"choices":[{"message":{"role":"assistant","content":"late but whole"}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
        (base, h)
    }

    /// `#746`: the stream retry looked only at "nothing was shown yet", so a stream that was sent
    /// and then went silent — the one case `send()` refuses to repeat because it is billed — was
    /// re-sent by this path anyway, up to `max_retries + 1` times per turn.
    #[tokio::test]
    async fn a_stream_that_goes_silent_after_it_was_sent_is_not_repeated_by_default() {
        let (base, server) = serve_silent_counting(Duration::from_secs(4)).await;
        let mut c = cfg(&base);
        c.timeout_secs = 1;
        c.retry_after_send = false;
        let p = OpenAiProvider::new(&c).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("said nothing"),
            "expected the silence failure, got: {err}"
        );
        assert_eq!(
            server.await.unwrap(),
            1,
            "a request that had already gone out was paid for twice"
        );
    }

    /// `#747`: `timeout_secs` bounds a *silence*, which a streaming reply produces constantly and
    /// a non-streamed one never does — it is silent until the last token. The same number was
    /// therefore a cap on the generation, and every judge, compaction and vision call against a
    /// slow local model died having been billed for the whole reply.
    #[tokio::test]
    async fn a_non_streamed_reply_that_takes_longer_than_the_silence_budget_still_arrives() {
        let (base, h) = serve_json_after(Duration::from_secs(3)).await;
        let mut c = cfg(&base);
        c.timeout_secs = 1;
        let p = OpenAiProvider::new(&c).unwrap();
        let reply = p
            .chat(&[Message::user("think about it")], &[])
            .await
            .expect("3 s of generation under a 1 s silence budget");
        assert_eq!(reply.content.as_deref(), Some("late but whole"));
        h.await.unwrap();
    }

    /// Headers at once, then the body one piece at a time (`#2102`): a reply whose download is
    /// real time the call spends, unlike `serve_json_after` where the whole body lands at once.
    async fn serve_json_body_trickled(
        gap: Duration,
        pieces: usize,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            read_request(&mut s).await;
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"slow body"}}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(head.as_bytes()).await;
            let step = body.len().div_ceil(pieces.max(1)).max(1);
            for piece in body.as_bytes().chunks(step) {
                tokio::time::sleep(gap).await;
                let _ = s.write_all(piece).await;
            }
        });
        (base, h)
    }

    /// `#2102`: `latency_ms` is "wall time of the whole call", so pulling the body is inside it.
    /// It was read before the body arrived, which made a slow non-SSE reply look faster than it
    /// was and inflated `tokens_per_sec()` on a backend that reports no `predicted_ms`.
    #[tokio::test]
    async fn a_slow_body_is_inside_the_latency_of_a_non_streamed_reply() {
        let (base, h) = serve_json_body_trickled(Duration::from_millis(120), 3).await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p
            .chat(&[Message::user("x")], &[])
            .await
            .expect("a body that trickles in is still a whole reply");
        assert_eq!(reply.content.as_deref(), Some("slow body"));
        let usage = p
            .take_usage()
            .expect("a non-streamed call records its usage");
        assert!(
            usage.latency_ms >= 240,
            "three 120 ms pieces took at least 240 ms to arrive and latency_ms said {} ms",
            usage.latency_ms
        );
        h.await.unwrap();
    }

    #[test]
    fn a_non_streamed_request_gets_a_generation_budget_and_a_streamed_one_the_silence_budget() {
        let mut c = cfg("http://127.0.0.1:9/v1");
        c.timeout_secs = 120;
        let p = OpenAiProvider::new(&c).unwrap();
        assert_eq!(
            p.reply_wait(&json!({"stream": true})),
            Duration::from_secs(120)
        );
        assert_eq!(
            p.reply_wait(&json!({"messages": []})),
            NON_STREAMED_REPLY_BUDGET
        );
        assert!(NON_STREAMED_REPLY_BUDGET > Duration::from_secs(120));
    }

    /// `#1190`: a tool result with a picture is two messages by default, and the picture is in the
    /// second one — the `tool` message keeps its text and its `tool_call_id`, so the history still
    /// answers the call.
    #[test]
    fn a_tool_picture_rides_in_a_user_message_after_the_call() {
        let p = OpenAiProvider::new(&cfg("http://127.0.0.1:9/v1")).unwrap();
        let png = crate::message::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        let image = crate::message::ImagePart::from_bytes("shot.png", "image/png", &png).unwrap();
        let tool = Message::tool_result_with("c1", "here it is", vec![image]);
        let body = p.request_body(&[Message::user("look"), tool], &[]);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "{body}");
        assert_eq!(msgs[1]["role"], "tool");
        assert_eq!(msgs[1]["tool_call_id"], "c1");
        assert_eq!(msgs[1]["content"], "here it is");
        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(msgs[2]["content"][0]["type"], "text");
        assert_eq!(msgs[2]["content"][1]["type"], "image_url");
    }

    /// `native` is the shape some backends want: the picture inside the `tool` message itself.
    #[test]
    fn native_puts_the_picture_inside_the_tool_message() {
        let mut c = cfg("http://127.0.0.1:9/v1");
        c.tool_images = crate::config::ToolImages::Native;
        let p = OpenAiProvider::new(&c).unwrap();
        let png = crate::message::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        let image = crate::message::ImagePart::from_bytes("shot.png", "image/png", &png).unwrap();
        let tool = Message::tool_result_with("c1", "here it is", vec![image]);
        let body = p.request_body(&[Message::user("look"), tool], &[]);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2, "{body}");
        assert_eq!(msgs[1]["content"][0]["text"], "here it is");
        assert_eq!(msgs[1]["content"][1]["type"], "image_url");
    }

    /// A *user* picture is untouched by this key: `[vision]` decides what happens to it, and the
    /// default must not turn one attachment into two messages.
    #[test]
    fn a_users_picture_is_not_moved_by_the_tool_setting() {
        let p = OpenAiProvider::new(&cfg("http://127.0.0.1:9/v1")).unwrap();
        let png = crate::message::decode_base64(
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
        )
        .unwrap();
        let image = crate::message::ImagePart::from_bytes("cat.png", "image/png", &png).unwrap();
        let mut asked = Message::user("what is this");
        asked.images.push(image);
        let body = p.request_body(&[asked], &[]);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 1, "{body}");
        assert_eq!(msgs[0]["content"][1]["type"], "image_url");
    }

    #[test]
    fn backoff_doubles_from_the_base() {
        let base = Duration::from_secs(2);
        let waits: Vec<_> = (1..=3).map(|n| backoff_delay(base, n).as_secs()).collect();
        assert_eq!(waits, [2, 4, 8]);
        assert!(crate::error::is_retryable_status(429));
        assert!(crate::error::is_retryable_status(502));
        for s in [400, 401, 403, 404, 422] {
            assert!(!crate::error::is_retryable_status(s));
        }
        assert_eq!(ProviderConfig::default().max_retries, 3);
        assert_eq!(ProviderConfig::default().retry_base_delay_ms, 2000);
    }

    #[tokio::test]
    async fn retries_429_and_5xx_then_succeeds_with_backoff() {
        let (base, server) = serve_script(vec![
            ("429 Too Many Requests", "", "slow down"),
            ("503 Service Unavailable", "", "busy"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.retry_base_delay_ms = 60;
        let p = OpenAiProvider::new(&c).unwrap();
        let start = std::time::Instant::now();
        let reply = p.chat(&[Message::user("x")], &[]).await.unwrap();
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 3);
        assert!(
            start.elapsed() >= Duration::from_millis(60 + 120),
            "waited only {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn gives_up_after_max_retries_and_reports_it() {
        let (base, server) = serve_script(vec![
            ("500 Internal Server Error", "", "e1"),
            ("500 Internal Server Error", "", "e2"),
            ("500 Internal Server Error", "", "e3"),
            ("502 Bad Gateway", "", "last"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let err = p
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("502") && err.contains("last") && err.contains("4 attempts"),
            "{err}"
        );
        assert_eq!(server.await.unwrap(), 4, "1 try + 3 retries, no more");
    }

    #[tokio::test]
    async fn other_4xx_are_not_retried() {
        for status in ["400 Bad Request", "401 Unauthorized", "404 Not Found"] {
            let (base, server) =
                serve_script(vec![(status, "", "no"), ("200 OK", "", OK_BODY)]).await;
            let p = OpenAiProvider::new(&cfg(&base)).unwrap();
            let err = p
                .chat(&[Message::user("x")], &[])
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&status[..3]) && !err.contains("gave up"),
                "{err}"
            );
            assert_eq!(server.await.unwrap(), 1, "{status}");
        }
    }

    #[tokio::test]
    async fn retries_can_be_disabled_and_retry_after_is_honoured() {
        let (base, server) = serve_script(vec![
            ("503 Service Unavailable", "", "down"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.max_retries = 0;
        let err = OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("503") && !err.contains("gave up"), "{err}");
        assert_eq!(server.await.unwrap(), 1);

        // `Retry-After: 0` replaces the (here huge) computed backoff.
        let (base, server) = serve_script(vec![
            ("429 Too Many Requests", "retry-after: 0\r\n", "wait"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.retry_base_delay_ms = 600_000;
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            OpenAiProvider::new(&c)
                .unwrap()
                .chat(&[Message::user("x")], &[]),
        )
        .await
        .expect("Retry-After was ignored")
        .unwrap();
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 2);

        // A Retry-After beyond the cap is a final failure, not a long sleep.
        let (base, server) = serve_script(vec![(
            "429 Too Many Requests",
            "retry-after: 3600\r\n",
            "later",
        )])
        .await;
        let err = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("429") && err.contains("later"), "{err}");
        assert_eq!(server.await.unwrap(), 1, "a Retry-After of an hour is a no");
    }

    #[tokio::test]
    async fn streaming_requests_are_retried_before_the_stream_starts() {
        let (base, server) = serve_script(vec![
            ("503 Service Unavailable", "", "busy"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap();
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 2);
    }

    /// Accepts the first connection, reads the request and closes without answering — what a
    /// reset or a crashed proxy looks like — then serves one good reply.
    async fn serve_drop_then_ok() -> (String, tokio::task::JoinHandle<usize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut seen = 0;
            if let Ok(Ok((mut s, _))) =
                tokio::time::timeout(Duration::from_millis(500), listener.accept()).await
            {
                read_request(&mut s).await;
                seen += 1;
                drop(s); // nothing written: the client sees the connection go away
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if let Ok(Ok((mut s, _))) =
                tokio::time::timeout(Duration::from_millis(500), listener.accept()).await
            {
                read_request(&mut s).await;
                seen += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{OK_BODY}",
                    OK_BODY.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
            seen
        });
        (base, h)
    }

    /// The connection drops *after* the request body went out. `/chat/completions` is billed and not
    /// idempotent, so repeating it may pay for the same generation twice — off by default, and the
    /// failure says which knob turns it on rather than leaving the operator to guess.
    #[tokio::test]
    async fn a_drop_after_the_request_went_out_is_not_repeated_by_default() {
        let (base, server) = serve_drop_then_ok().await;
        let failed = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .expect_err("a drop after the send is not repeated unless the config says so");
        let failure = failed.provider_failure().expect("a provider failure");
        assert!(
            failure.after_send(),
            "the failure knows the request had gone out: {failure}"
        );
        assert_eq!(
            server.await.unwrap(),
            1,
            "exactly one request reached the server"
        );
    }

    /// The same drop, with the cost accepted on purpose: `retry_after_send = true` buys the retry.
    #[tokio::test]
    async fn a_drop_after_the_send_is_repeated_when_the_config_allows_it() {
        let (base, server) = serve_drop_then_ok().await;
        let mut c = cfg(&base);
        c.retry_after_send = true;
        let reply = OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .expect("the config allows repeating a request that was already sent");
        assert_eq!(reply.content.as_deref(), Some("ok"));
        assert_eq!(server.await.unwrap(), 2, "the drop was repeated as asked");
    }

    #[tokio::test]
    async fn a_server_that_is_never_there_gives_up_and_says_how_many_attempts_it_spent() {
        // Nothing listens here: every attempt fails to connect, and the retries are finite.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        drop(listener);
        let mut c = cfg(&base);
        c.max_retries = 1;
        c.retry_base_delay_ms = 1;
        let err = OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not reach"), "{err}");
        assert!(err.contains("connection could not be established"), "{err}");
        assert!(err.contains("2 attempts"), "it says what it spent: {err}");
    }

    #[tokio::test]
    async fn retries_can_be_turned_off_entirely() {
        let (base, server) = serve_script(vec![
            ("503 Service Unavailable", "", "busy"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let mut c = cfg(&base);
        c.max_retries = 0;
        let err = OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("503"), "{err}");
        assert_eq!(server.await.unwrap(), 1, "max_retries = 0 means one try");
    }

    #[test]
    fn the_default_profile_sends_tools_and_usage_the_openai_way() {
        let p = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        assert_eq!(p.profile_name(), "openai");
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert_eq!(body["tool_choice"], "auto");
        assert!(
            body.get("stream_options").is_none(),
            "only sent when streaming"
        );
        assert!(body.get("max_tokens").is_none(), "no cap unless configured");
    }

    #[test]
    fn the_llamacpp_profile_keeps_tools_but_drops_tool_choice() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        let p = OpenAiProvider::new(&c).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert!(body.get("tools").is_some());
        assert!(body.get("tool_choice").is_none());
    }

    /// The two shipped manifests, as files — not a copy of what they are believed to say. `#245`:
    /// a profile that ships has to be the thing the tests run against, or the manifest is untested
    /// prose.
    fn shipped(name: &str) -> ProviderProfile {
        // The profile was called `llamacpp` before 0.19.0 (#641). An install may still carry the
        // old directory; these tests are about the wire, so the old name resolves to the renamed
        // manifest when the old directory is gone.
        let dir = if name == "provider-profile-llamacpp"
            && !std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../plugins")
                .join(name)
                .exists()
        {
            "provider-profile-custom"
        } else {
            name
        };
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins")
            .join(dir)
            .join("plugin.toml");
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{} is not readable: {e}", path.display()));
        let manifest: crate::plugins::Manifest = toml::from_str(&text)
            .unwrap_or_else(|e| panic!("{} does not parse: {e}", path.display()));
        let def = manifest
            .provider_profiles
            .first()
            .unwrap_or_else(|| panic!("{} declares no profile", path.display()));
        crate::plugins::profile_from_def(def)
    }

    fn shipped_effort(name: &str, model: &str, asked: Option<&str>) -> serde_json::Value {
        let plugin = shipped(name);
        let profile_name = plugin.name.clone();
        let mut c = cfg("http://h/v1");
        c.profile = Some(profile_name);
        c.model = model.into();
        let dial = std::sync::Arc::new(crate::reasoning::Dial::new(asked.map(str::to_string)));
        let p = OpenAiProvider::with_dial(&c, &[plugin], Some(dial)).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        body.get("reasoning_effort").cloned().unwrap_or(json!(null))
    }

    /// `#245` done-when: the exact body for `xhigh`, `minimal`, `none` and nothing-set, on each of
    /// the two profiles that ship. Read from `plugins/`, so a manifest edit that breaks the mapping
    /// fails here instead of in somebody's session.
    #[test]
    fn the_shipped_profiles_send_exactly_what_they_promise() {
        // llamacpp: three rungs, `xhigh` mapped down to the top rung, `minimal` up to the bottom.
        assert_eq!(
            shipped_effort(
                "provider-profile-llamacpp",
                "mmnuc/inkling-2-mini",
                Some("xhigh")
            ),
            json!("high")
        );
        assert_eq!(
            shipped_effort(
                "provider-profile-llamacpp",
                "mmnuc/inkling-2-mini",
                Some("minimal")
            ),
            json!("low")
        );
        assert_eq!(
            shipped_effort(
                "provider-profile-llamacpp",
                "mmnuc/inkling-2-mini",
                Some("none")
            ),
            json!("none")
        );
        assert_eq!(
            shipped_effort("provider-profile-llamacpp", "mmnuc/inkling-2-mini", None),
            json!("medium"),
            "nothing asked resolves the profile's declared default (`#276`)"
        );

        // ollama-cloud: `xhigh` is `max` (its top rung), `minimal` is `low` because `minimal` 400s.
        assert_eq!(
            shipped_effort(
                "provider-profile-ollama-cloud",
                "gpt-oss:120b",
                Some("xhigh")
            ),
            json!("max")
        );
        assert_eq!(
            shipped_effort(
                "provider-profile-ollama-cloud",
                "gpt-oss:120b",
                Some("minimal")
            ),
            json!("low")
        );
        assert_eq!(
            shipped_effort(
                "provider-profile-ollama-cloud",
                "gpt-oss:120b",
                Some("none")
            ),
            json!("none")
        );
        assert_eq!(
            shipped_effort("provider-profile-ollama-cloud", "gpt-oss:120b", None),
            json!("medium"),
            "the cloud profile ships the same default"
        );

        // A model the profile knows is not a reasoning model gets no field at all — and its off
        // switch is a fragment, not `reasoning_effort: "none"`.
        assert_eq!(
            shipped_effort(
                "provider-profile-llamacpp",
                "mmnuc/gemma-4-12b-it-qat",
                Some("high")
            ),
            json!(null),
            "an off-only model refuses a graded level"
        );
        assert_eq!(
            shipped_effort(
                "provider-profile-llamacpp",
                "mmnuc/gemma-4-12b-it-qat",
                None
            ),
            json!(null),
            "and with nothing asked it still sends nothing: its entry declares no default, so \
             `not sent` is the truth about this model rather than the shipped `medium` (`#276`)"
        );
        let gemma = {
            let plugin = shipped("provider-profile-llamacpp");
            let mut c = cfg("http://h/v1");
            c.profile = Some(plugin.name.clone());
            c.model = "mmnuc/gemma-4-12b-it-qat".into();
            let dial = std::sync::Arc::new(crate::reasoning::Dial::new(Some("none".into())));
            OpenAiProvider::with_dial(&c, &[plugin], Some(dial))
                .unwrap()
                .request_body(&[Message::user("hi")], &[])
        };
        assert!(
            gemma.get("reasoning_effort").is_none(),
            "gemma's off switch is the template kwarg, and the other field is never sent: {gemma}"
        );
        assert_eq!(
            gemma["chat_template_kwargs"]["enable_thinking"],
            json!(false),
            "the fragment goes out as a nested object"
        );
    }

    /// `#245` done-when: `think = false` reaches an Ollama-looking base URL and nowhere else.
    #[test]
    fn the_ollama_off_switch_goes_to_ollama_and_nowhere_else() {
        use crate::reasoning::looks_like_ollama;
        // The matcher itself, which is the part that is easy to get backwards.
        for url in [
            "http://127.0.0.1:11434/v1",
            "http://192.168.1.50:11434",
            "http://ollama:11434/v1",
            "http://ollama/v1",
            "http://my-ollama.lan:8080/v1",
            "http://gpu.ollama.internal/v1",
            "http://OLLAMA.LOCAL/v1",
            // `#2104`: `.arpa` is the reserved tree for a home network, and the single-label
            // `PRIVATE` array could never see it — no label from `split('.')` contains a dot.
            "http://ollama.arpa/v1",
            "http://gpu.ollama.corp.arpa/v1",
            "http://ollama.home.arpa/v1",
        ] {
            assert!(
                looks_like_ollama(url),
                "{url} is Ollama on somebody's network"
            );
        }
        for url in [
            "https://ollama.com/v1",
            "https://api.ollama.ai/v1",
            "https://ollama-cloud.example/v1",
            "https://llama.mhnets.com/v1",
            "http://192.168.1.120:18011/v1",
            "",
        ] {
            assert!(!looks_like_ollama(url), "{url} is not Ollama native");
        }

        // And the switch follows the URL, through the shipped manifest.
        let plugin = shipped("provider-profile-ollama-cloud");
        let body_at = |url: &str| {
            let mut c = cfg(url);
            c.profile = Some(plugin.name.clone());
            let dial = std::sync::Arc::new(crate::reasoning::Dial::new(Some("none".into())));
            OpenAiProvider::with_dial(&c, std::slice::from_ref(&plugin), Some(dial))
                .unwrap()
                .request_body(&[Message::user("hi")], &[])
        };
        let cloud = body_at("https://ollama.com/v1");
        assert_eq!(
            cloud["reasoning_effort"],
            json!("none"),
            "the cloud's off switch"
        );
        assert!(
            cloud.get("think").is_none(),
            "and never the native flag: {cloud}"
        );

        let native = body_at("http://127.0.0.1:11434/v1");
        assert_eq!(native["think"], json!(false), "the native off switch");
        assert!(
            native.get("reasoning_effort").is_none(),
            "which is not the cloud's: {native}"
        );
    }

    /// `#642` done-when: the built-in `ollama-cloud`, reachable on a fresh install with no plugin
    /// directory at all, produces the same request body the shipped manifest describes. Asserted
    /// against a stub that records the body, not against a real endpoint.
    #[test]
    fn the_built_in_ollama_cloud_sends_the_manifests_rules() {
        let profile =
            ProviderProfile::builtin("ollama-cloud").expect("ollama-cloud is a built-in profile");
        // And it resolves with no plugin directory in hand, the fresh-install path.
        let resolved = ProviderProfile::resolve("ollama-cloud", &[]).unwrap();
        assert_eq!(resolved, profile);
        assert_eq!(resolved.name, "ollama-cloud");

        let mut c = cfg("https://ollama.com/v1");
        c.profile = Some("ollama-cloud".into());
        let body = |asked: Option<&str>| {
            let dial = std::sync::Arc::new(crate::reasoning::Dial::new(asked.map(str::to_string)));
            OpenAiProvider::with_dial(&c, &[], Some(dial))
                .unwrap()
                .request_body(&[Message::user("hi")], &[])
        };
        assert_eq!(
            body(Some("minimal"))["reasoning_effort"],
            json!("low"),
            "minimal is a 400 on this wire, so it arrives as low"
        );
        assert_eq!(
            body(Some("xhigh"))["reasoning_effort"],
            json!("max"),
            "xhigh is max, this wire's own top rung"
        );
        assert_eq!(
            body(Some("none"))["reasoning_effort"],
            json!("none"),
            "off is a top-level reasoning_effort: none"
        );
        assert_eq!(
            body(None)["reasoning_effort"],
            json!("medium"),
            "nothing asked resolves the profile's declared default (#276)"
        );
        assert!(
            body(None).get("think").is_none(),
            "the cloud never sees the native flag: {}",
            body(None)
        );
        // The headline shape: the cloud sends `tool_choice` with its tools and asks for
        // `stream_options` on the streaming path — the two things llamacpp refuses — while
        // `request_body` itself stays tool-only. Both halves are the profile's, not the
        // per-turn body's.
        let tools = vec![crate::tools::ToolSpec {
            kind: "function",
            function: crate::tools::ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let p = OpenAiProvider::new(&c).unwrap();
        assert_eq!(p.profile_name(), "ollama-cloud");
        assert_eq!(
            p.request_body(&[Message::user("hi")], &tools)["tool_choice"],
            json!("auto"),
            "the cloud sends tool_choice: {}",
            p.request_body(&[Message::user("hi")], &tools)
        );
        assert!(
            p.request_body(&[Message::user("hi")], &tools)
                .get("stream_options")
                .is_none(),
            "only sent when streaming, like every profile"
        );
        let built = ProviderProfile::builtin("ollama-cloud").unwrap();
        assert!(built.tool_choice, "tool_choice is on");
        assert!(built.stream_usage, "stream_options is on");
    }

    /// The same built-in on a native Ollama host: the off switch follows the URL, not the profile.
    #[test]
    fn the_built_in_ollama_cloud_sends_think_false_only_where_ollama_is() {
        let mut c = cfg("http://127.0.0.1:11434/v1");
        c.profile = Some("ollama-cloud".into());
        let dial = std::sync::Arc::new(crate::reasoning::Dial::new(Some("none".into())));
        let native = OpenAiProvider::with_dial(&c, &[], Some(dial))
            .unwrap()
            .request_body(&[Message::user("hi")], &[]);
        assert_eq!(
            native["think"],
            json!(false),
            "a local Ollama on the same profile sends the native flag: {native}"
        );
        assert!(
            native.get("reasoning_effort").is_none(),
            "the cloud's off switch is not sent here: {native}"
        );

        let mut c2 = cfg("https://ollama.com/v1");
        c2.profile = Some("ollama-cloud".into());
        let dial = std::sync::Arc::new(crate::reasoning::Dial::new(Some("none".into())));
        let cloud = OpenAiProvider::with_dial(&c2, &[], Some(dial))
            .unwrap()
            .request_body(&[Message::user("hi")], &[]);
        assert_eq!(cloud["reasoning_effort"], json!("none"));
        assert!(cloud.get("think").is_none(), "{cloud}");
    }

    /// The built-in and the shipped manifest are one pair: a drift between the two is the exact
    /// thing `doctor` exists to catch, so the pair must agree field by field.
    #[test]
    fn the_built_in_and_the_shipped_manifest_agree_on_ollama_cloud() {
        let shipped = shipped("provider-profile-ollama-cloud");
        let builtin = ProviderProfile::builtin("ollama-cloud").expect("built in");
        assert_eq!(builtin.tool_choice, shipped.tool_choice, "tool_choice");
        assert_eq!(builtin.stream_usage, shipped.stream_usage, "stream_usage");
        assert_eq!(
            builtin.max_tokens_field, shipped.max_tokens_field,
            "max_tokens_field"
        );
        assert_eq!(
            builtin.supports_tools, shipped.supports_tools,
            "supports_tools"
        );
        assert_eq!(
            builtin.send_reasoning, shipped.send_reasoning,
            "send_reasoning"
        );
        assert_eq!(builtin.vision, shipped.vision, "vision");
        assert_eq!(
            builtin.reasoning, shipped.reasoning,
            "the reasoning policy is the whole point of the pair"
        );
        assert_eq!(builtin.request, shipped.request, "request policy");
    }

    /// `#641`: `llamacpp` is the old spelling of `custom`, not a second dialect. Every field has to
    /// be the same one — an upgrade that silently changed how requests are shaped would be a
    /// rename nobody could trust.
    #[test]
    fn the_custom_profile_and_its_llamacpp_alias_are_the_same_profile_field_by_field() {
        let custom = ProviderProfile::builtin("custom").expect("custom is built in");
        let alias = ProviderProfile::builtin("llamacpp").expect("the alias still loads");
        assert_eq!(
            custom, alias,
            "the alias is the same profile, not a near-copy"
        );
        assert_eq!(custom.name, "custom", "both answer the new word");
        assert_eq!(
            ProviderProfile::resolve("llamacpp", &[]).unwrap().name,
            "custom",
            "a config written against the old name resolves to the new one"
        );
        // A plugin that ships `custom` still serves a config written against `llamacpp` — the
        // resolution matches the canonical word after an exact name, so an upgrade does not
        // silently abandon a manifest somebody tuned under the old name.
        let mut tuned = ProviderProfile::builtin("custom").unwrap();
        tuned.request.num_ctx = Some(1234);
        let found = ProviderProfile::resolve("llamacpp", &[tuned]).unwrap();
        assert_eq!(
            found.request.num_ctx,
            Some(1234),
            "the plugin's own profile, not a fresh built-in"
        );

        // The shipped manifest is the same wire, under its new name.
        let shipped = shipped("provider-profile-custom");
        assert_eq!(shipped.name, "custom");
        assert_eq!(shipped.reasoning, custom.reasoning);
        assert_eq!(shipped.tool_choice, custom.tool_choice);
    }

    /// `#3014`: the table is declared in the manifest — beside `vision`, in the profile that serves
    /// the model — and it survives the trip into the resolved profile. A shape nobody parses is a
    /// shape nobody can use, so this reads a manifest the way a plugin ships one.
    #[test]
    fn a_manifest_declares_a_models_capabilities_beside_vision() {
        let text = r#"
name = "provider-profile-capabilities-test"
version = "0.1.0"
api = 1

[[provider_profile]]
name = "custom"
vision = true

[provider_profile.capabilities."mmnuc/no-tools"]
tool_choice = false

[provider_profile.capabilities."mmnuc/plain"]
response_format = false
"#;
        let manifest: crate::plugins::Manifest = toml::from_str(text).expect("the manifest parses");
        let def = manifest
            .provider_profiles
            .first()
            .expect("one profile is declared");
        let profile = crate::plugins::profile_from_def(def);
        assert_eq!(profile.vision, Some(true), "vision is still where it was");
        let no_tools = profile
            .capabilities
            .get("mmnuc/no-tools")
            .expect("the row reached the profile");
        assert_eq!(no_tools.tool_choice, Some(false), "declared, and false");
        assert_eq!(
            no_tools.response_format, None,
            "a feature the row omits is not described — which is not the same as a refusal"
        );
        let plain = profile
            .capabilities
            .get("mmnuc/plain")
            .expect("the second row too");
        assert_eq!(plain.tool_choice, None);
        assert_eq!(plain.response_format, Some(false));
        // And a model nobody described is absent, not a row of defaults.
        assert!(!profile.capabilities.contains_key("mmnuc/undeclared"));
    }

    /// A `#3014` refusal names the model and the feature, and only an explicit `false` refuses:
    /// a row that names a feature must not become a refusal of the others.
    #[test]
    fn only_an_explicit_false_refuses_and_the_sentence_names_both() {
        let caps = ModelCapabilities {
            tool_choice: Some(false),
            response_format: Some(true),
        };
        let tool = caps
            .refusal("mmnuc/no-tools", Feature::ToolChoice)
            .expect("false is a refusal");
        assert!(tool.contains("mmnuc/no-tools"), "{tool}");
        assert!(tool.contains("tool_choice"), "{tool}");
        assert!(
            caps.refusal("mmnuc/no-tools", Feature::ResponseFormat)
                .is_none(),
            "a feature declared true refuses nothing"
        );
        // An undescribed feature, and an undescribed model, both say nothing at all.
        assert!(ModelCapabilities::default()
            .refusal("anything", Feature::ToolChoice)
            .is_none());
    }

    /// The standing request policy: a context size where the manifest says it goes, a reply cap that
    /// is a ceiling rather than a default, a temperature the route will not take, and a
    /// `response_format` it refuses.
    #[test]
    fn a_profile_can_constrain_every_request_it_makes() {
        let mut plugin = ProviderProfile::builtin("llamacpp").unwrap();
        plugin.request = RequestPolicy {
            num_ctx: Some(8192),
            num_ctx_field: Some("n_ctx".into()),
            max_output: Some(2048),
            temperature: Some(Temperature::Omit),
            reject_response_formats: vec!["json_object".into()],
            aux_model: Some("small".into()),
            models: [(
                "big-model".to_string(),
                ModelLimits {
                    max_output: Some(1024),
                    num_ctx: None,
                },
            )]
            .into_iter()
            .collect(),
        };
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        c.model = "m".into();
        c.temperature = Some(0.9);
        c.max_tokens = Some(4096);
        let p = OpenAiProvider::with_profiles(&c, &[plugin.clone()]).unwrap();

        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["n_ctx"], json!(8192), "the manifest names the field");
        assert_eq!(
            body["max_tokens"],
            json!(2048),
            "the cap wins over the config's 4096"
        );
        assert!(
            body.get("temperature").is_none(),
            "a route that rejects it never sees it"
        );

        // A refusal is dropped rather than sent to be refused.
        let mut patch = crate::hooks::RequestPatch::default();
        patch
            .extra_params
            .insert("response_format".into(), json!({"type": "json_object"}));
        let body = p.request_body_with(&[Message::user("hi")], &[], &patch);
        assert!(body.get("response_format").is_none(), "{body}");
        // A format it does not refuse still goes.
        let mut patch = crate::hooks::RequestPatch::default();
        patch.extra_params.insert(
            "response_format".into(),
            json!({"type": "json_schema", "json_schema": {}}),
        );
        let body = p.request_body_with(&[Message::user("hi")], &[], &patch);
        assert_eq!(body["response_format"]["type"], json!("json_schema"));

        // Per-model limits beat the profile's.
        let mut c2 = c.clone();
        c2.model = "big-model".into();
        let p2 = OpenAiProvider::with_profiles(&c2, &[plugin]).unwrap();
        assert_eq!(
            p2.request_body(&[Message::user("hi")], &[])["max_tokens"],
            json!(1024)
        );
    }

    /// A profile that declares no `body` table must not replace the request with `null`. It did:
    /// `merge_json(body, Null)` assigned the null, and the next index-then-assign (`stream: true`)
    /// rebuilt an object containing only that key — a fifteen-byte request the endpoint could only
    /// answer with "no model id could be identified". Every example manifest had a `body` table, so
    /// nothing caught it until a shipped profile without one ran against a real server.
    #[test]
    fn a_profile_with_no_body_does_not_replace_the_request_with_null() {
        let mut plugin = ProviderProfile::builtin("llamacpp").unwrap();
        plugin.name = "no-body".into();
        plugin.body = serde_json::Value::Null;
        let mut c = cfg("http://h/v1");
        c.profile = Some("no-body".into());
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["model"], json!("m"), "the model survives the merge");
        assert!(body["messages"].is_array(), "{body}");
    }

    /// #227's headline: `/reasoning high` changes the next request's body in the *same* provider,
    /// because the effort is read per request instead of being frozen into the client's options.
    #[test]
    fn the_effort_is_read_per_request_so_a_session_override_reaches_the_next_body() {
        use crate::reasoning::Dial;
        let mut c = cfg("http://h/v1");
        c.reasoning_effort = Some("low".into());
        let dial = std::sync::Arc::new(Dial::new(c.reasoning_effort.clone()));
        let p = OpenAiProvider::with_dial(&c, &[], Some(dial.clone())).unwrap();

        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(
            body["reasoning_effort"],
            json!("low"),
            "the configured level"
        );

        dial.set_session(Some("high".into()));
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(
            body["reasoning_effort"],
            json!("high"),
            "the same provider, the next request: no restart"
        );

        // The built-in OpenAI profile declares no off switch — that endpoint rejects `none` — so
        // the field is omitted rather than sent to be refused, which is the difference between a
        // 400 and a quiet no-op.
        dial.set_session(Some("none".into()));
        assert!(p
            .request_body(&[Message::user("hi")], &[])
            .get("reasoning_effort")
            .is_none());
    }

    /// `#830`: a route's own `reasoning_effort` reaches the wire. Two providers of one session, the
    /// top-level file saying `high` and one route declaring `off`: the body is where the truth is,
    /// and before this the route's value was discarded at construction.
    #[test]
    fn a_route_sends_its_own_level_and_only_a_session_override_moves_it() {
        use crate::reasoning::Session;
        let session = Session::new(Some("high".into()));

        let mut main = cfg("http://h/v1");
        main.reasoning_effort = None;
        main.profile = Some("custom".into());
        let p_main =
            OpenAiProvider::with_dial(&main, &[], Some(std::sync::Arc::new(session.dial(None))))
                .unwrap();

        let mut aux = cfg("http://h/v1");
        aux.reasoning_effort = Some("off".into());
        aux.profile = Some("custom".into());
        let aux_dial = std::sync::Arc::new(session.dial(aux.reasoning_effort.clone()));
        let p_aux = OpenAiProvider::with_dial(&aux, &[], Some(aux_dial.clone())).unwrap();

        assert_eq!(
            p_main.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("high"),
            "the route declares nothing, so the file's level is on the wire"
        );
        assert_eq!(
            p_aux.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("none"),
            "the route says off: the custom profile's off switch is `none`, and it is sent"
        );

        // `/reasoning low` — the session's answer beats both configured levels, on every route.
        aux_dial.set_session(Some("low".into()));
        assert_eq!(
            p_main.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("low")
        );
        assert_eq!(
            p_aux.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("low")
        );

        // `/reasoning default` — each route is back on its own declaration.
        aux_dial.clear_session();
        assert_eq!(
            p_aux.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("none")
        );
    }

    /// `#278`: after `#276` made an absent `reasoning_effort` mean the profile's default, there was
    /// no way to say "put no field on the wire". `omit` is that word, and every declared profile
    /// answers it the same way — asserted against the body, which is the only witness.
    #[test]
    fn omit_puts_no_reasoning_field_on_the_wire_on_every_declared_profile() {
        for (profile, model) in [
            ("provider-profile-llamacpp", "mmnuc/inkling-2-mini"),
            ("provider-profile-ollama-cloud", "gpt-oss:120b"),
        ] {
            assert_eq!(
                shipped_effort(profile, model, Some("omit")),
                json!(null),
                "{profile} was asked for no field"
            );
            assert_ne!(
                shipped_effort(profile, model, Some("omit")),
                shipped_effort(profile, model, Some("none")),
                "{profile}: `omit` and `none` are two outcomes, not one"
            );
        }
    }

    /// The other half of the same claim: a backend nobody declared is sent a level verbatim, and
    /// `omit` is not a level — sending the word would be the opposite of what it asks.
    #[test]
    fn an_undeclared_backend_is_not_sent_the_word_omit() {
        let c = cfg("http://h/v1");
        let dial = std::sync::Arc::new(crate::reasoning::Dial::new(Some("omit".into())));
        let p = OpenAiProvider::with_dial(&c, &[], Some(dial)).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert!(
            body.get("reasoning_effort").is_none(),
            "an undeclared backend carries no field: {body}"
        );
    }

    /// A level the wire does not have is never sent as itself, and a model with no graded dial gets
    /// no field at all — the two ways "it did nothing" used to look like "it worked".
    #[test]
    fn a_level_the_backend_lacks_is_clamped_or_omitted_never_sent_as_itself() {
        use crate::reasoning::{Dial, Policy};
        use std::collections::BTreeMap;
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        c.reasoning_effort = Some("xhigh".into());
        let dial = std::sync::Arc::new(Dial::new(c.reasoning_effort.clone()));

        // The built-in llama.cpp policy: three rungs, and a declared map for `xhigh`.
        let p = OpenAiProvider::with_dial(&c, &[], Some(dial.clone())).unwrap();
        assert_eq!(
            p.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("high"),
            "xhigh is not a rung llama.cpp has; the nearest weaker one is"
        );

        // A model that only switches on or off: no graded level goes out at all.
        let mut models = BTreeMap::new();
        models.insert(
            "gemma-4-12b".to_string(),
            ModelReasoning::Policy(Policy {
                field: "reasoning_effort".into(),
                kind: crate::reasoning::Kind::Level,
                off: Some("none".into()),
                ollama_off: None,
                levels: Vec::new(),
                map: BTreeMap::new(),
                default: None,
            }),
        );
        let mut plugin = ProviderProfile::builtin("llamacpp").unwrap();
        plugin.models = models;
        let mut c2 = c.clone();
        c2.model = "gemma-4-12b".into();
        let p = OpenAiProvider::with_dial(&c2, &[plugin], Some(dial.clone())).unwrap();
        assert!(
            p.request_body(&[Message::user("hi")], &[])
                .get("reasoning_effort")
                .is_none(),
            "a level this model has nowhere to put is omitted, not sent and ignored"
        );
        // ...and its off switch still works.
        dial.set_session(Some("none".into()));
        assert_eq!(
            p.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("none")
        );
    }

    /// Ollama Cloud's declared mapping, as a manifest writes it: `xhigh` is `max`, `minimal` is
    /// `low` (it 400s), and `none` is the only off switch.
    #[test]
    fn a_declared_vendor_mapping_is_what_reaches_an_ollama_cloud_body() {
        use crate::reasoning::{Dial, Policy};
        use std::collections::BTreeMap;
        let mut map = BTreeMap::new();
        map.insert("minimal".to_string(), "low".to_string());
        map.insert("xhigh".to_string(), "max".to_string());
        let policy = Policy {
            field: "reasoning_effort".into(),
            kind: crate::reasoning::Kind::Level,
            off: Some("none".into()),
            ollama_off: None,
            levels: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
            map,
            default: None,
        };
        let mut plugin = ProviderProfile::builtin("openai").unwrap();
        plugin.name = "ollama-cloud".into();
        plugin.reasoning = Some(policy);
        let mut c = cfg("https://ollama.com/v1");
        c.profile = Some("ollama-cloud".into());
        let dial = std::sync::Arc::new(Dial::new(None));
        let p = OpenAiProvider::with_dial(&c, &[plugin], Some(dial.clone())).unwrap();

        for (asked, sent) in [("xhigh", "max"), ("minimal", "low"), ("high", "high")] {
            dial.set_session(Some(asked.into()));
            assert_eq!(
                p.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
                json!(sent),
                "{asked} on ollama-cloud"
            );
        }
        dial.set_session(Some("none".into()));
        assert_eq!(
            p.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("none")
        );
        // Never `think`: that is Ollama's native flag, and this wire ignores it.
        dial.set_session(Some("none".into()));
        assert!(p
            .request_body(&[Message::user("hi")], &[])
            .get("think")
            .is_none());
    }

    #[test]
    fn a_plugin_profile_can_replace_a_builtin_and_add_body_fields() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        let plugin = ProviderProfile {
            name: "llamacpp".into(),
            tool_choice: true,
            stream_usage: false,
            max_tokens_field: Some("max_completion_tokens".into()),
            supports_tools: true,
            send_reasoning: false,
            body: json!({"chat_template_kwargs": {"enable_thinking": false}}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert_eq!(body["tool_choice"], "auto", "the plugin profile won");
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"],
            json!(false),
            "profile body fields reach the request"
        );
    }

    #[test]
    fn a_profile_can_disable_tools_entirely() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("notools".into());
        let plugin = ProviderProfile {
            name: "notools".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: None,
            supports_tools: false,
            send_reasoning: false,
            body: json!({}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "t".into(),
                description: "d".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let body = p.request_body(&[Message::user("hi")], &tools);
        assert!(body.get("tools").is_none());
        assert!(body.get("tool_choice").is_none());
    }

    /// `#2338`: the standing path keeps `tools` off the wire for a profile that breaks on it, but
    /// the patch arm re-added `tools: []` and a `tool_choice` behind that guard. A hook setting
    /// `tool_choice` must not be able to hand such a backend the array it 400s on.
    #[test]
    fn a_patched_tool_choice_cannot_re_add_tools_a_profile_refuses() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("notools".into());
        let plugin = ProviderProfile {
            name: "notools".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: None,
            supports_tools: false,
            send_reasoning: false,
            body: json!({}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let patch = crate::hooks::RequestPatch {
            tool_choice: Some(crate::hooks::ToolChoice::Required),
            ..Default::default()
        };
        let body = p.request_body_with(&[Message::user("hi")], &[], &patch);
        assert!(body.get("tools").is_none(), "{body}");
        assert!(body.get("tool_choice").is_none(), "{body}");
    }

    #[test]
    fn a_reply_cap_is_sent_under_the_profiles_field_name() {
        let mut c = cfg("http://h/v1");
        c.max_tokens = Some(64);
        let p = OpenAiProvider::new(&c).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["max_tokens"], 64);

        let mut plugin = ProviderProfile::builtin("openai").unwrap();
        plugin.max_tokens_field = Some("max_completion_tokens".into());
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["max_completion_tokens"], 64);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn an_unknown_profile_is_a_config_error_that_lists_the_options() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("nope".into());
        let err = OpenAiProvider::new(&c).unwrap_err().to_string();
        assert!(err.contains("unknown provider profile"), "{err}");
        assert!(err.contains("llamacpp"), "{err}");
    }

    const PROPS_404: (&str, &str, &str) = ("404 Not Found", "", r#"{"error":"no props"}"#);

    /// One `/props` 404, one `/props?model=` 404, then the model list — the probe's order.
    fn props_then_models(models: &'static str) -> Vec<(&'static str, &'static str, &'static str)> {
        vec![PROPS_404, PROPS_404, ("200 OK", "", models)]
    }

    /// `#2495` and `#3026`: neither props URL may be sent without `autoload=false`, and the
    /// per-model dialect is asked first.
    ///
    /// llama-swap's `handleProps` refuses a model it is not running **only** when `autoload` is
    /// present and not `true`/`1`; with the parameter absent it dispatches, and a dispatch
    /// starts the model the request names and stops whatever else was resident in the swap
    /// group. Measured on llama-swap v284: `GET /props?model=<other>` answered 404 after 6.5 s
    /// and had evicted the resident lane, while the same request with `&autoload=false` answered
    /// 409 and left it alone. The gateway sends these two requests once a minute, so this was
    /// a probe that reloaded the default model behind Max's back.
    ///
    /// The order is the half `#3026` added: `/props?model=<id>` first, because the bare `/props`
    /// describes whichever model the server happens to have loaded. `seen[0]` and `seen[1]` are
    /// asserted by content, not by count, so a swap in either direction fails here.
    ///
    /// The assertion is on the request line the server actually received — the count-only
    /// helper the other probe tests use cannot see a URL, which is why none of them caught it.
    #[tokio::test]
    async fn the_props_probe_asks_without_letting_a_router_load_a_model() {
        let (base, h) = serve_script_recording(vec![PROPS_404, PROPS_404, PROPS_404]).await;
        let _ = advertised_context_window(
            &base,
            None,
            "mmnuc/qwen4-35b-a3b",
            Duration::from_millis(400),
        )
        .await;
        let seen = h.await.unwrap();
        assert_eq!(
            seen.len(),
            3,
            "two props probes and the model list: {seen:?}"
        );
        // `GET /props?model=mmnuc%2Fqwen4-35b-a3b&autoload=false HTTP/1.1` — the per-model
        // dialect, asked first and guarded (`#3026`).
        assert!(
            seen[0].contains("/props?model=mmnuc%2Fqwen4-35b-a3b&autoload=false"),
            "the per-model /props probe is asked first and must carry autoload=false: {:?}",
            seen[0]
        );
        // `GET /props?autoload=false HTTP/1.1` — the bare dialect, guarded, and second.
        assert!(
            seen[1].contains("/props?autoload=false"),
            "the bare /props probe is asked second and must carry autoload=false: {:?}",
            seen[1]
        );
    }

    /// The half of `#2495` that keeps the fix from breaking llama-swap: a 409 is just another
    /// non-2xx, so the guarded probe falls through to `/models` — which already carries
    /// `context_length` for every lane — and the window still resolves.
    ///
    /// `#3026` added the second half: a 409 to the per-model probe stops the props dialects
    /// there. A router refusing to autoload names the model it *has* loaded, so asking the bare
    /// `/props` next would report that model's window — the wrong answer the per-model question
    /// just declined to give. The script below therefore scripts **two** answers, not three:
    /// the 409 and the list. A build that still sends the bare probe would hang on an answer
    /// that is not scripted, and one that sends it and reads it would fail the `seen[1]` check.
    #[tokio::test]
    async fn a_router_refusing_to_autoload_still_answers_the_window_from_the_model_list() {
        let rows = r#"{"data":[{"id":"mmnuc/muse-glimmer-1.5-30b","context_length":524288},
                               {"id":"mmnuc/qwen4-35b-a3b","context_length":327680}]}"#;
        let conflict = (
            "409 Conflict",
            "",
            r#"{"error":"model mmnuc/qwen4-35b-a3b is not loaded; autoload=false requests cannot start it"}"#,
        );
        let (base, h) = serve_script_recording(vec![conflict, ("200 OK", "", rows)]).await;
        let got = advertised_context_window(
            &base,
            None,
            "mmnuc/qwen4-35b-a3b",
            Duration::from_millis(400),
        )
        .await;
        assert_eq!(got, Some(327680), "the list's figure, not an invented one");
        let seen = h.await.unwrap();
        assert_eq!(
            seen.len(),
            2,
            "a 409 to the per-model probe skips the bare /props entirely (`#3026`): {seen:?}"
        );
        assert!(seen[0].contains("autoload=false"), "{:?}", seen[0]);
        assert!(
            seen[0].contains("/props?model=mmnuc%2Fqwen4-35b-a3b"),
            "the refused probe is the per-model one: {:?}",
            seen[0]
        );
        assert!(
            seen[1].contains("/models"),
            "the bare /props is never asked after a 409 — the next question is the list: {:?}",
            seen[1]
        );
    }

    /// `#3026`: a router that answers the **bare** `/props` with `200` (whichever model it has
    /// loaded) must not be allowed to report that model's window for the model we asked about.
    ///
    /// llama-swap answers bare `/props?autoload=false` with the resident lane's `n_ctx`, so
    /// asking it first returned 328K where the configured model's window is 512K. The server
    /// here answers both dialects honestly — per-model `524288`, bare `327680` — which is the
    /// shape only a URL-aware server can express, and the per-model figure is the one required.
    #[tokio::test]
    async fn a_bare_props_answer_never_speaks_for_the_model_we_asked_about() {
        let per_model = r#"{"default_generation_settings":{"n_ctx":524288}}"#;
        let bare = r#"{"default_generation_settings":{"n_ctx":327680}}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let h = tokio::spawn(async move {
            let mut seen: Vec<String> = Vec::new();
            // Up to four answers; every one is chosen by the URL the request carried, so the
            // server is honest about both dialects at once. The accept times out when the probe
            // stops asking, which is how the loop ends.
            for _ in 0..4 {
                let accepted = tokio::time::timeout(Duration::from_millis(500), listener.accept());
                let Ok(Ok((mut s, _))) = accepted.await else {
                    break;
                };
                let req = read_request(&mut s).await;
                let line = req.lines().next().unwrap_or_default().to_string();
                // The per-model dialect carries `model=`; the bare one does not.
                let body = if line.contains("model=") {
                    per_model
                } else {
                    bare
                };
                seen.push(line);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });
        let got = advertised_context_window(
            &base,
            None,
            "mmnuc/inkling-2-mini",
            Duration::from_millis(400),
        )
        .await;
        assert_eq!(
            got,
            Some(524_288),
            "the configured model's own window, not the resident lane's 328K (`#3026`)"
        );
        let seen = h.await.unwrap();
        assert!(
            seen[0].contains("/props?model=mmnuc%2Finkling-2-mini"),
            "the per-model dialect is the first props question: {seen:?}"
        );
        assert_eq!(
            seen.len(),
            1,
            "and it answered, so nothing followed: {seen:?}"
        );
    }

    #[tokio::test]
    async fn context_window_prefers_llama_cpp_props() {
        let (base, h) = serve_script(vec![(
            "200 OK",
            "",
            r#"{"default_generation_settings":{"n_ctx":327680}}"#,
        )])
        .await;
        let got = advertised_context_window(&base, None, "m", Duration::from_millis(400)).await;
        assert_eq!(got, Some(327680));
        h.await.unwrap();
    }

    /// The regression the first version shipped: on a multi-model endpoint the first row is
    /// not the configured model, and its window is not ours.
    #[tokio::test]
    async fn a_multi_model_list_reports_the_configured_models_window_not_the_first_row() {
        let rows = r#"{"data":[{"id":"mmnuc/gemma-4-12b-it-qat","context_length":131072},
                               {"id":"mmnuc/inkling-2-mini","context_length":327680},
                               {"id":"pc1/qwen-3.8-125b","context_length":262144}]}"#;
        let (base, h) = serve_script(props_then_models(rows)).await;
        let got = advertised_context_window(
            &base,
            None,
            "mmnuc/inkling-2-mini",
            Duration::from_millis(400),
        )
        .await;
        assert_eq!(
            got,
            Some(327680),
            "the configured model's window, not row 0's"
        );
        h.await.unwrap();
    }

    /// One endpoint's namespacing is not a reason to show nothing: `pc1/x` serves `x`.
    #[tokio::test]
    async fn a_namespaced_id_matches_on_its_last_segment() {
        let rows = r#"{"data":[{"id":"mmnuc/gemma-4-12b-it-qat","context_length":131072},
                               {"id":"pc1/inkling-2-mini","context_window":327680}]}"#;
        let (base, h) = serve_script(props_then_models(rows)).await;
        let got =
            advertised_context_window(&base, None, "inkling-2-mini", Duration::from_millis(400))
                .await;
        assert_eq!(got, Some(327680));
        h.await.unwrap();
    }

    /// A substring match would let `qwen-3.8-27b` answer for `qwen-3.8-125b`; only the last
    /// path segment is compared.
    #[tokio::test]
    async fn a_similar_but_different_model_is_not_a_match() {
        let rows = r#"{"data":[{"id":"pc1/qwen-3.8-27b","context_length":262144},
                               {"id":"pc1/qwen-3.8-125b-model","context_length":32768}]}"#;
        let (base, h) = serve_script(props_then_models(rows)).await;
        let got =
            advertised_context_window(&base, None, "qwen-3.8-125b", Duration::from_millis(400))
                .await;
        assert_eq!(got, None, "no row is this model, so nothing is invented");
        h.await.unwrap();
    }

    /// A single-model server whose id we did not guess right: with one candidate the row
    /// cannot be the wrong model, so its figure is the honest answer.
    #[tokio::test]
    async fn a_single_row_list_is_used_even_when_its_id_differs() {
        let rows = r#"{"data":[{"id":"local-alias","max_model_len":131072}]}"#;
        let (base, h) = serve_script(props_then_models(rows)).await;
        let got = advertised_context_window(&base, None, "m", Duration::from_millis(400)).await;
        assert_eq!(got, Some(131072));
        h.await.unwrap();
    }

    #[tokio::test]
    async fn context_window_is_none_when_nothing_answers() {
        let rows = r#"{"data":[{"id":"m"}]}"#;
        // `#2438`: four answers now — `/props`, `/props?model=`, `/models`, and the native
        // `/api/show` that is tried when the first three state nothing.
        let mut script = props_then_models(rows);
        script.push(("404 Not Found", "", r#"{"error":"not found"}"#));
        let (base, h) = serve_script(script).await;
        let got = advertised_context_window(&base, None, "m", Duration::from_millis(400)).await;
        assert_eq!(
            got, None,
            "no figure anywhere: no budget, never an invented one"
        );
        h.await.unwrap();
    }

    /// `#2438`: the dialect Ollama Cloud publishes its window on, and the only one that answers
    /// there.
    ///
    /// Measured against `https://ollama.com` 2026-12-20: `/props`, `/props?model=<id>` and
    /// `/v1/props` all answer 404, and `/v1/models` lists 29 rows with no context figure at all.
    /// `POST /api/show` answers `model_info.deepseek_v41.context_length = 1048576` and a
    /// `capabilities` array. Without this dialect a route pinned to that model found *nothing*.
    #[tokio::test]
    async fn the_ollama_show_dialect_pins_the_window_for_a_deepseek_v41_model() {
        let body = r#"{"model_info":{"general.architecture":"deepseek_v41",
                       "deepseek_v41.context_length":1048576,
                       "deepseek_v41.embedding_length":4096},
                       "capabilities":["completion","thinking","tools","vision"]}"#;
        let script = vec![
            PROPS_404,
            PROPS_404,
            (
                "200 OK",
                "",
                r#"{"data":[{"id":"deepseek-v4.1-flash:1214"}]}"#,
            ),
            ("200 OK", "", body),
        ];
        let (base, h) = serve_script(script).await;
        let got = advertised_model(
            &base,
            None,
            "deepseek-v4.1-flash:1214",
            Duration::from_millis(400),
        )
        .await;
        assert_eq!(
            got.window,
            Some(1_048_576),
            "the window the endpoint published, not a guessed one"
        );
        assert_eq!(
            got.vision,
            Some(true),
            "`capabilities` said this model can see"
        );
        h.await.unwrap();
    }

    /// The arch key under `model_info` is the model family and is not ours to know: every dialect
    /// of it — `deepseek_v41`, `llama`, `qwen35` — has to be read out.
    #[test]
    fn the_context_length_is_found_under_whichever_arch_the_body_names() {
        for arch in ["deepseek_v41", "llama", "qwen35", "gemma4"] {
            // The shape `ollama.com` actually answers: one flat map of `"<arch>.<field>"` names.
            let body = serde_json::json!({
                "model_info": {
                    "general.architecture": arch,
                    format!("{arch}.context_length"): 1_048_576_u64,
                    format!("{arch}.n_ctx_train"): 8192_u64,
                }
            });
            assert_eq!(
                window_from_ollama_show(&body),
                Some(1_048_576),
                "{arch}: the served window, not the training one"
            );
        }
        // A nested `model_info` — what a proxy may hand back — is read too.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {"deepseek_v41": {"context_length": 131_072_u64}}
            })),
            Some(131_072)
        );
        // A body that states the window at the top level is what a newer Ollama answers.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({"context_length": 131_072})),
            Some(131_072)
        );
        // Nothing stated is nothing invented, and `n_ctx_train` alone is not the served window.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {"llama.n_ctx_train": 8192}
            })),
            None
        );
        assert_eq!(window_from_ollama_show(&serde_json::json!({})), None);
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({"model_info": 7})),
            None
        );
        // A zero window would say "no window" to every surface that reads it as a denominator.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {"llama.context_length": 0}
            })),
            None
        );
    }

    /// `#2465`: `model_info` is read in key order, so a multimodal model's
    /// `clip.context_length` (512) won over the `llama.context_length` (131072) that
    /// `general.architecture` named — under-reporting the window and compacting early.
    #[test]
    fn the_arch_named_in_general_architecture_wins_over_an_earlier_key() {
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {
                    "general.architecture": "llama",
                    "clip.context_length": 512_u64,
                    "llama.context_length": 131_072_u64,
                }
            })),
            Some(131_072),
            "the named arch's window, not the vision encoder's"
        );
        // The same ordering bug in the nested shape a proxy may hand back.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {
                    "general.architecture": "llama",
                    "clip": {"context_length": 512_u64},
                    "llama": {"context_length": 131_072_u64},
                }
            })),
            Some(131_072)
        );
        // An arch that names no entry still falls back to whatever key is stated.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {
                    "general.architecture": "llama",
                    "qwen35.context_length": 32_768_u64,
                }
            })),
            Some(32_768)
        );
    }

    /// `#2797`: with no `general.architecture` to name the right key, the fallback walked
    /// `model_info` in key order and took the *first* `*.context_length` — a multimodal model's
    /// `clip.` (512) over `llama.`'s 131072, under-reporting the window and compacting early.
    /// The largest positive figure is the model's own, and the auxiliary projector prefixes never
    /// carry it.
    #[test]
    fn without_a_named_arch_the_largest_context_length_wins_and_auxiliary_prefixes_are_skipped() {
        // No `general.architecture` at all — the flat fallback.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {
                    "clip.context_length": 512_u64,
                    "llama.context_length": 131_072_u64,
                }
            })),
            Some(131_072),
            "the vision encoder's 512 must not beat the model's real window"
        );
        // A `general.architecture` that matches no key prefix reaches the same fallback.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {
                    "general.architecture": "llama4",
                    "clip.context_length": 512_u64,
                    "llama.context_length": 131_072_u64,
                }
            })),
            Some(131_072)
        );
        // The nested shape reaches the same fallback, with the same answer.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {
                    "clip": {"context_length": 512_u64},
                    "llama": {"context_length": 131_072_u64},
                }
            })),
            Some(131_072)
        );
        // `clip.` alone is not this model's window, and nothing else is stated.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {"clip.context_length": 512_u64}
            })),
            None,
            "the projector's window is not the model's"
        );
        // The other side: one stated key still answers, whatever its prefix, and a smaller one is
        // not preferred — the rule is the largest, not any key.
        assert_eq!(
            window_from_ollama_show(&serde_json::json!({
                "model_info": {"qwen35.context_length": 32_768_u64}
            })),
            Some(32_768)
        );
    }

    /// `#2438`: whether a model can see a picture is published here — and only here.
    #[test]
    fn capabilities_name_the_vision_claim_and_nothing_else_does() {
        let vision =
            serde_json::json!({"capabilities": ["completion", "thinking", "tools", "vision"]});
        assert_eq!(vision_from_ollama_show(&vision), Some(true));
        let blind = serde_json::json!({"capabilities": ["completion", "tools"]});
        assert_eq!(
            vision_from_ollama_show(&blind),
            Some(false),
            "a list that does not name vision is the endpoint saying no"
        );
        // No list at all is the endpoint saying nothing: the config or the manifest decides.
        assert_eq!(vision_from_ollama_show(&serde_json::json!({})), None);
        assert_eq!(
            vision_from_ollama_show(&serde_json::json!({"capabilities": "vision"})),
            None,
            "a field of the wrong shape is not an answer"
        );
    }

    /// The native dialect is tried **last**: a server that answers the cheaper dialects is not
    /// asked for a body it did not need to send.
    #[tokio::test]
    async fn the_ollama_show_dialect_is_not_asked_when_a_cheaper_one_answered() {
        let rows = r#"{"data":[{"id":"m","context_length":131072}]}"#;
        // `serve_script` prints `seen` as what it accepted: three requests and no fourth.
        let (base, h) = serve_script(props_then_models(rows)).await;
        let got = advertised_model(&base, None, "m", Duration::from_millis(200)).await;
        assert_eq!(got.window, Some(131_072));
        assert_eq!(
            got.vision, None,
            "this dialect says nothing about capability"
        );
        assert_eq!(h.await.unwrap(), 3, "no `/api/show` request was sent");
    }

    #[tokio::test]
    async fn listing_models_reads_the_openai_shape_and_fails_small() {
        // A server that answers `/models` like a real one, and 404s anything else.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serving = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                use std::io::{Read, Write};
                let n = s.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (code, body) = if req.contains("/wrong") {
                    ("404 Not Found", r#"{"error":"nope"}"#)
                } else if req.contains("/models") {
                    (
                        "200 OK",
                        r#"{"data":[{"id":"m-one"},{"id":"m-two"},{"id":"m-two"}]}"#,
                    )
                } else {
                    ("404 Not Found", r#"{"error":"nope"}"#)
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 {code}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });

        let models = list_models(&base, None, std::time::Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(models, vec!["m-one", "m-two"], "ids, deduplicated");

        // A base URL that points somewhere else (or a dead server) is an Err, not a panic:
        // the wizard only needs to know it cannot offer a list.
        let err = list_models(
            &format!("{base}/wrong"),
            None,
            std::time::Duration::from_secs(2),
        )
        .await
        .expect_err("404 is not a model list");
        assert!(err.to_string().contains("404"), "{err}");
        serving.join().unwrap();
    }

    /// `#1560`: a base URL can carry a credential in its userinfo, and both of `list_models`'
    /// failures printed it — the unreadable-answer one in the message, the transport one in the
    /// `url` field that `Display` prints as `could not reach {url}`. Both are read by a person.
    #[tokio::test]
    async fn a_models_probe_never_prints_the_credential_in_its_base_url() {
        let (base, server) =
            serve_script(vec![("200 OK", "", "<html>not a model list</html>")]).await;
        let credentialed = base.replace("http://", "http://user:s3cret-token@");
        let err = list_models(&credentialed, None, std::time::Duration::from_secs(2))
            .await
            .expect_err("an HTML page is not a model list");
        let said = err.to_string();
        assert!(said.contains("did not answer with JSON"), "{said}");
        assert!(
            said.contains("127.0.0.1"),
            "and the failure still says which endpoint answered: {said}"
        );
        assert!(
            !said.contains("s3cret-token"),
            "the credential stays out of the message: {said}"
        );
        server.await.unwrap();

        // The transport half: the same credentialed base, with nothing listening on it.
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = dead.local_addr().unwrap();
        drop(dead);
        let err = list_models(
            &format!("http://user:s3cret-token@{addr}/v1"),
            None,
            std::time::Duration::from_secs(2),
        )
        .await
        .expect_err("nothing is listening there");
        let said = err.to_string();
        assert!(said.contains("could not reach"), "{said}");
        assert!(
            !said.contains("s3cret-token"),
            "nor out of the transport failure: {said}"
        );
    }

    // ---- M10: the failure taxonomy, the retry policy and the typed options --------------

    #[tokio::test]
    async fn an_http_failure_keeps_the_status_the_body_and_the_request_id() {
        // A server that keeps failing: four answers of the same 500, which is what the retry
        // loop actually meets. (A one-shot server would be worse than useless here — the
        // retries would hit "connection refused" and report that instead of the 500.)
        let err_body = r#"{"error":{"message":"upstream model crashed"}}"#;
        let (base, server) = serve_script(vec![
            (
                "500 Internal Server Error",
                "x-request-id: req_abc123\r\n",
                err_body,
            ),
            (
                "500 Internal Server Error",
                "x-request-id: req_abc123\r\n",
                err_body,
            ),
            (
                "500 Internal Server Error",
                "x-request-id: req_abc123\r\n",
                err_body,
            ),
            (
                "500 Internal Server Error",
                "x-request-id: req_abc123\r\n",
                err_body,
            ),
        ])
        .await;
        let err = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err();
        let failure = err.provider_failure().expect("a provider failure");
        assert_eq!(failure.kind(), crate::error::ProviderFailureKind::Http);
        assert_eq!(failure.status(), Some(500));
        assert!(
            failure.body().unwrap().contains("upstream model crashed"),
            "the server's own words survive: {:?}",
            failure.body()
        );
        assert_eq!(failure.request_id(), Some("req_abc123"));
        assert_eq!(server.await.unwrap(), 4, "1 try + 3 retries");
        // ...and the same things are in what a person actually reads.
        let rendered = err.to_string();
        assert!(rendered.contains("500"), "{rendered}");
        assert!(rendered.contains("upstream model crashed"), "{rendered}");
        assert!(rendered.contains("req_abc123"), "{rendered}");
        assert!(rendered.contains("4 attempts"), "{rendered}");
    }

    #[tokio::test]
    async fn a_wrong_key_is_classified_as_unauthorized_and_not_retried() {
        let (base, server) = serve_script(vec![
            ("401 Unauthorized", "", r#"{"error":"bad key"}"#),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let err = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err();
        assert_eq!(
            err.provider_failure().map(|f| f.kind()),
            Some(crate::error::ProviderFailureKind::Unauthorized)
        );
        assert!(!err.provider_failure().unwrap().is_retryable());
        // The second scripted answer is never asked for.
        assert!(
            server.await.unwrap() <= 1,
            "a bad key is not worth repeating"
        );
    }

    #[tokio::test]
    async fn an_option_the_server_refuses_names_the_option_and_the_model() {
        let (base, _h) = serve_once(
            "400 Bad Request",
            r#"{"error":{"message":"unknown field 'top_p'","type":"invalid_request_error"}}"#,
        )
        .await;
        let mut c = cfg(&base);
        c.model = "qwen3.8-27b".into();
        c.top_p = Some(0.9);
        let err = OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err();
        let failure = err.provider_failure().unwrap();
        assert_eq!(
            failure.kind(),
            crate::error::ProviderFailureKind::InvalidRequest
        );
        assert_eq!(failure.status(), Some(400));
        let hint = failure.hint().expect("a hint naming the field");
        assert!(hint.contains("top_p"), "{hint}");
        assert!(hint.contains("qwen3.8-27b"), "{hint}");
        assert!(
            hint.contains("extra_body"),
            "it says what to do instead: {hint}"
        );
        // The operator sees it in the message they actually get.
        assert!(err.to_string().contains("provider.top_p"), "{err}");
    }

    #[tokio::test]
    async fn an_unreadable_reply_is_not_retried() {
        let (base, server) = serve_script(vec![
            ("200 OK", "", "this is not json"),
            ("200 OK", "", OK_BODY),
        ])
        .await;
        let err = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap_err();
        assert_eq!(
            err.provider_failure().map(|f| f.kind()),
            Some(crate::error::ProviderFailureKind::Response)
        );
        assert_eq!(server.await.unwrap(), 1, "reading it twice reads the same");
    }

    #[test]
    fn optional_fields_are_absent_from_the_body_until_asked_for() {
        let p = OpenAiProvider::new(&cfg("http://h/v1")).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        for key in ["top_p", "seed", "stop", "parallel_tool_calls"] {
            assert!(
                body.get(key).is_none(),
                "{key} must not be sent unless configured: {body}"
            );
        }
        // Reasoning is the one optional field with a shipped answer (`#276`): a route that
        // declares a default is sent it, because "an install that was never configured reasons
        // at medium" is the whole point of the default. Every field without a declared default
        // stays off the wire — and a backend that declares none gets nothing here either,
        // which `the_shipped_profiles_send_exactly_what_they_promise` covers.
        assert_eq!(
            body.get("reasoning_effort"),
            Some(&serde_json::json!(crate::reasoning::SHIPPED_DEFAULT)),
            "the route's declared default is the level an unconfigured request carries: {body}"
        );
    }

    #[test]
    fn top_p_seed_and_the_rest_reach_the_body_when_set() {
        let mut c = cfg("http://h/v1");
        c.top_p = Some(0.9);
        c.seed = Some(7);
        c.stop = Some(vec!["</s>".into(), "USER:".into()]);
        c.reasoning_effort = Some("high".into());
        c.parallel_tool_calls = Some(false);
        let p = OpenAiProvider::new(&c).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(body["top_p"], json!(0.9));
        assert_eq!(body["seed"], json!(7));
        assert_eq!(body["stop"], json!(["</s>", "USER:"]));
        assert_eq!(body["reasoning_effort"], json!("high"));
        assert_eq!(body["parallel_tool_calls"], json!(false));
    }

    #[tokio::test]
    async fn the_options_are_on_the_wire_not_just_in_the_body_builder() {
        let (base, h) = serve_once("200 OK", OK_BODY).await;
        let mut c = cfg(&base);
        c.top_p = Some(0.9);
        c.seed = Some(7);
        OpenAiProvider::new(&c)
            .unwrap()
            .chat(&[Message::user("x")], &[])
            .await
            .unwrap();
        let sent = h.await.unwrap();
        assert!(sent.contains("\"top_p\":0.9"), "{sent}");
        assert!(sent.contains("\"seed\":7"), "{sent}");
    }

    #[test]
    fn an_out_of_range_top_p_is_a_config_error_rather_than_a_400() {
        let mut c = cfg("http://h/v1");
        c.top_p = Some(1.5);
        let err = OpenAiProvider::new(&c).unwrap_err().to_string();
        assert!(err.contains("provider.top_p"), "{err}");
        assert!(err.contains("1.5"), "{err}");
    }

    #[test]
    fn a_tool_choice_from_config_overrides_the_profiles_default() {
        // The profile's boolean decides whether an *unset* choice is sent; an explicit one is
        // the operator's decision and goes out even on a profile that would not default to it.
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "read_file".into(),
                description: "read".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        let plain = OpenAiProvider::new(&c).unwrap();
        assert!(plain
            .request_body(&[Message::user("hi")], &tools)
            .get("tool_choice")
            .is_none());

        c.tool_choice = Some(ToolChoice::Function("read_file".into()));
        let forced = OpenAiProvider::new(&c).unwrap();
        let body = forced.request_body(&[Message::user("hi")], &tools);
        assert_eq!(
            body["tool_choice"],
            json!({"type": "function", "function": {"name": "read_file"}})
        );
    }

    /// `#3014`: a model the profile's table marks as not supporting an option is refused that
    /// option **before** the request — naming the model and the feature — and no request is sent
    /// at all. `serve_once_typed` answers one call and hands back what the client asked, so the
    /// empty string here is the proof that nothing went out.
    #[tokio::test]
    async fn an_option_a_models_capability_row_refuses_is_refused_before_the_request() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("custom".into());
        c.tool_choice = Some(ToolChoice::Required);
        let mut plugin = ProviderProfile {
            name: "custom".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: Some("max_tokens".into()),
            supports_tools: true,
            send_reasoning: false,
            body: json!({}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        plugin.capabilities.insert(
            "m".into(),
            ModelCapabilities {
                tool_choice: Some(false),
                response_format: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        c.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "read_file".into(),
                description: "read".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        // `#3014`: this listener never answers. If the check is gone the request goes out and this
        // call hangs until its own budget, which is the failure; with the check it returns at once.
        let refused = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            p.chat(&[Message::user("hi")], &tools),
        )
        .await
        .expect("the request was refused before it was sent, not left waiting on a server");
        let err = refused.expect_err("the table refuses this model's tool_choice");
        let said = err.to_string();
        // The model and the feature, both: "unsupported option" alone is not actionable.
        assert!(said.contains("`m`"), "the model is named: {said}");
        assert!(said.contains("tool_choice"), "the feature is named: {said}");
        assert!(
            said.contains("before it was sent"),
            "it says when it refused: {said}"
        );
        // The server was never asked. If the request had gone out, this listener would already hold
        // a connection by the time `chat` returned — so an accept that finds none is the proof.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "no connection may reach the server"
        );
    }

    /// The acceptance line that keeps this a table and not a gate: **a model with no row behaves
    /// exactly as it did**, and a row that names a feature it *does* support refuses nothing.
    #[tokio::test]
    async fn a_model_with_no_capability_row_is_refused_nothing() {
        let mut plugin = ProviderProfile {
            name: "custom".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: Some("max_tokens".into()),
            supports_tools: true,
            send_reasoning: false,
            body: json!({}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        // A row for *another* model, and a row for this one that permits the feature: neither may
        // refuse anything, and the second is what stops the check from becoming "has a row at all".
        plugin.capabilities.insert(
            "someone-else".into(),
            ModelCapabilities {
                tool_choice: Some(false),
                response_format: Some(false),
            },
        );
        plugin.capabilities.insert(
            "m".into(),
            ModelCapabilities {
                tool_choice: Some(true),
                response_format: None,
            },
        );
        let mut c = cfg("http://h/v1");
        c.profile = Some("custom".into());
        c.tool_choice = Some(ToolChoice::Required);
        let (base, sent) = serve_once("200 OK", r#"{"choices":[]}"#).await;
        c.base_url = base;
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "read_file".into(),
                description: "read".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        // The request goes out — the point is that nothing in the table stopped it.
        let _ = p.chat(&[Message::user("hi")], &tools).await;
        let body = sent.await.unwrap();
        assert!(
            body.contains("tool_choice"),
            "a permitted feature still reaches the wire: {body:?}"
        );

        // And with no row at all for this model, the same: nothing is refused.
        let mut bare = ProviderProfile {
            name: "custom".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: Some("max_tokens".into()),
            supports_tools: true,
            send_reasoning: false,
            body: json!({}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        bare.capabilities.clear();
        let (base2, sent2) = serve_once("200 OK", r#"{"choices":[]}"#).await;
        let mut c2 = cfg(&base2);
        c2.profile = Some("custom".into());
        c2.tool_choice = Some(ToolChoice::Required);
        let p2 = OpenAiProvider::with_profiles(&c2, &[bare]).unwrap();
        let _ = p2.chat(&[Message::user("hi")], &tools).await;
        let body2 = sent2.await.unwrap();
        assert!(
            body2.contains("tool_choice"),
            "a model with no row behaves exactly as before: {body2:?}"
        );
    }

    /// `#3014`: the refusal reads the *body*, not the config, so a per-turn patch cannot smuggle a
    /// refused option past the table — a hook's `tool_choice` is the fourth way one arrives.
    #[tokio::test]
    async fn a_hooks_tool_choice_cannot_smuggle_a_refused_option_past_the_table() {
        let mut plugin = ProviderProfile {
            name: "custom".into(),
            tool_choice: true,
            stream_usage: true,
            max_tokens_field: Some("max_tokens".into()),
            supports_tools: true,
            send_reasoning: false,
            body: json!({}),
            reasoning: None,
            models: std::collections::BTreeMap::new(),
            request: RequestPolicy::default(),
            vision: None,
            capabilities: std::collections::BTreeMap::new(),
            max_parallel: None,
        };
        plugin.capabilities.insert(
            "m".into(),
            ModelCapabilities {
                tool_choice: Some(false),
                response_format: None,
            },
        );
        let mut c = cfg("http://h/v1");
        // Nothing in the *config* asks for a choice: only the patch below does.
        c.profile = Some("custom".into());
        c.tool_choice = None;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        c.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let tools = vec![ToolSpec {
            kind: "function",
            function: ToolSpecFunction {
                name: "read_file".into(),
                description: "read".into(),
                parameters: json!({"type": "object"}),
            },
        }];
        let patch = crate::hooks::RequestPatch {
            tool_choice: Some(ToolChoice::Required),
            ..Default::default()
        };
        // Same rule as the test above: this listener never answers, so a request that went out
        // would hang here. The refusal is what makes it return.
        let refused = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            p.chat_stream_patched(&[Message::user("hi")], &tools, &|_| {}, &patch),
        )
        .await
        .expect("the patched request was refused before it was sent");
        let err = refused.expect_err("the patch asked for an option this model refuses");
        assert!(err.to_string().contains("tool_choice"), "{err}");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept())
                .await
                .is_err(),
            "the patched request was not sent"
        );
    }

    #[test]
    fn extra_body_is_the_escape_hatch_and_a_turn_patch_still_wins() {
        let mut c = cfg("http://h/v1");
        c.extra_body = Some(json!({
            "chat_template_kwargs": {"enable_thinking": false},
            "seed": 1
        }));
        let p = OpenAiProvider::new(&c).unwrap();
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(
            body["chat_template_kwargs"]["enable_thinking"],
            json!(false)
        );
        assert_eq!(body["seed"], json!(1));

        // A per-turn patch is the more specific decision, so it lands after the escape hatch.
        let patch = crate::hooks::RequestPatch {
            extra_params: [("seed".to_string(), json!(99))].into_iter().collect(),
            ..Default::default()
        };
        let patched = p.request_body_with(&[Message::user("hi")], &[], &patch);
        assert_eq!(patched["seed"], json!(99));
        assert_eq!(
            patched["chat_template_kwargs"]["enable_thinking"],
            json!(false)
        );
    }

    /// `#2003`: a session that asked for no field (`/reasoning default`, or `/reasoning omit`) must
    /// put nothing on the wire — the read-out says `not sent`, and the route's declared default used
    /// to reach the body anyway because the dial answered `None`.
    #[test]
    fn a_session_that_asked_for_no_field_sends_no_field() {
        use crate::reasoning::Dial;
        let dial = std::sync::Arc::new(Dial::new(Some("medium".into())));
        let p = OpenAiProvider::with_dial(&cfg("http://h/v1"), &[], Some(dial.clone())).unwrap();
        assert_eq!(
            p.request_body(&[Message::user("hi")], &[])["reasoning_effort"],
            json!("medium"),
            "the configured level is what an untouched session sends"
        );
        dial.set_session(None);
        let body = p.request_body(&[Message::user("hi")], &[]);
        assert!(
            body.get("reasoning_effort").is_none(),
            "the session asked for no field, and the read-out says so: {body}"
        );
    }

    #[tokio::test]
    async fn a_stream_cut_before_any_text_is_retried_once_and_can_succeed() {
        // Only a usage chunk arrives before the cut: nothing was shown, so repeating the turn
        // cannot duplicate anything the reader has seen — and `#2187` asks the config first, since
        // the request *was* sent and the server billed it.
        let (base, server) =
            serve_sse_cut_then_ok("data: {\"choices\":[],\"usage\":{\"total_tokens\":3}}\n\n")
                .await;
        let mut c = cfg(&base);
        c.retry_after_send = true;
        let p = OpenAiProvider::new(&c).unwrap();
        let reply = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .expect("a cut before any text is worth one more request when the config allows it");
        assert_eq!(reply.content.as_deref(), Some("whole"));
        assert_eq!(server.await.unwrap(), 2);
    }

    /// `#2187`: a stream the server accepted and then cut is a failure *after* the send, so it
    /// follows the same rule as a dropped request — not repeated unless `retry_after_send` says so.
    /// Re-sending it paid for the same generation twice.
    #[tokio::test]
    async fn a_stream_cut_before_any_text_is_not_repeated_by_default() {
        let (base, server) =
            serve_sse_cut_then_ok("data: {\"choices\":[],\"usage\":{\"total_tokens\":3}}\n\n")
                .await;
        let err = OpenAiProvider::new(&cfg(&base))
            .unwrap()
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .expect_err("a billed stream is not repeated unless the config says so");
        assert_eq!(
            err.provider_failure().map(|f| f.kind()),
            Some(crate::error::ProviderFailureKind::Truncated)
        );
        assert_eq!(
            server.await.unwrap(),
            1,
            "exactly one request reached the server"
        );
    }

    #[tokio::test]
    async fn a_stream_cut_after_text_is_not_retried() {
        // "half" was already handed to the reader; repeating the turn would print it twice.
        let (base, server) =
            serve_sse_cut_then_ok("data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n")
                .await;
        let p = OpenAiProvider::new(&cfg(&base)).unwrap();
        let seen = Mutex::new(Vec::<String>::new());
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|d| {
                if let crate::stream::Delta::Text(t) = d {
                    seen.lock().unwrap().push(t);
                }
            })
            .await
            .unwrap_err();
        assert_eq!(*seen.lock().unwrap(), ["half"]);
        assert_eq!(
            err.provider_failure().map(|f| f.kind()),
            Some(crate::error::ProviderFailureKind::Truncated)
        );
        assert_eq!(server.await.unwrap(), 1, "the reader already saw the start");
    }

    /// `#1939`: a `503` that outlasts `send()`'s own retries is not worth a second whole round. The
    /// turn used to run that loop again from zero — `2 * (max_retries + 1)` requests for a report
    /// that still said `max_retries + 1` attempts.
    #[tokio::test]
    async fn a_stream_whose_request_never_got_an_answer_is_not_retried_twice() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut seen = 0usize;
            while let Ok(Ok((mut s, _))) =
                tokio::time::timeout(Duration::from_millis(400), listener.accept()).await
            {
                let _ = read_request(&mut s).await;
                seen += 1;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\n\
                          content-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
                let _ = s.flush().await;
                drop(s);
            }
            seen
        });
        let mut c = cfg(&base);
        c.max_retries = 1;
        c.retry_base_delay_ms = 1;
        let p = OpenAiProvider::new(&c).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err();
        let said = err.to_string();
        assert!(said.contains("2 attempts"), "{said}");
        assert_eq!(
            server.await.unwrap(),
            2,
            "one attempt and one retry, not a second whole round"
        );
    }

    /// `#2002`: a connection that is accepted and then says nothing for the whole budget is
    /// `Transport { sent: true }`, which `retry_after_send` governs. That branch used to return
    /// before `wait_before_retry` was ever asked, so the operator's setting could not apply.
    #[tokio::test]
    async fn a_header_wait_timeout_is_retried_when_after_send_retries_are_allowed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        // The sockets are held open and never answered: silence, not a refusal.
        let held: Arc<Mutex<Vec<tokio::net::TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
        let keep = held.clone();
        let server = tokio::spawn(async move {
            let mut seen = 0usize;
            while seen < 2 {
                let Ok(Ok((s, _))) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept()).await
                else {
                    break;
                };
                seen += 1;
                keep.lock().unwrap().push(s);
            }
            seen
        });
        let mut c = cfg(&base);
        c.stream = true;
        c.timeout_secs = 1;
        c.max_retries = 1;
        c.retry_after_send = true;
        c.retry_base_delay_ms = 1;
        let p = OpenAiProvider::new(&c).unwrap();
        let err = p
            .chat_stream(&[Message::user("x")], &[], &|_| {})
            .await
            .unwrap_err();
        let said = err.to_string();
        assert!(said.contains("said nothing"), "{said}");
        assert_eq!(
            server.await.unwrap(),
            2,
            "`retry_after_send` is what decides, and it said yes"
        );
    }

    #[test]
    fn a_field_name_is_matched_as_a_word_not_as_a_substring() {
        assert!(mentions_field("unknown field 'top_p'", "top_p"));
        assert!(mentions_field("top_p is not supported", "top_p"));
        assert!(!mentions_field("the stop_reason was null", "stop"));
        assert!(!mentions_field("unstoppable", "stop"));
        assert!(mentions_field("bad value for stop", "stop"));
    }

    /// `#2000`: a backend that spells the reply cap `max_completion_tokens` is still configured with
    /// `provider.max_tokens`. The hint named the wire field, so the operator went looking for a key
    /// the config does not have.
    #[test]
    fn a_refused_reply_cap_names_the_config_key_not_the_wire_field() {
        let mut plugin = ProviderProfile::builtin("openai").unwrap();
        plugin.name = "spelled".into();
        plugin.max_tokens_field = Some("max_completion_tokens".into());
        let mut c = cfg("http://h/v1");
        c.profile = Some("spelled".into());
        c.max_tokens = Some(64);
        let p = OpenAiProvider::with_profiles(&c, &[plugin]).unwrap();
        let sent = p.request_body(&[Message::user("hi")], &[]);
        assert_eq!(sent["max_completion_tokens"], json!(64), "the wire field");
        let hint = p
            .explain(
                400,
                r#"{"error":{"message":"Unsupported value: max_completion_tokens"}}"#,
                &sent,
                None,
            )
            .expect("a hint naming the field the server refused");
        assert!(hint.contains("`max_completion_tokens`"), "{hint}");
        assert!(hint.contains("provider.max_tokens"), "{hint}");
        assert!(
            !hint.contains("provider.max_completion_tokens"),
            "the config has no such key: {hint}"
        );
    }

    #[test]
    fn per_route_vision_overrides_the_profile() {
        let mut c = cfg("http://h/v1");
        c.profile = Some("llamacpp".into());
        assert!(!OpenAiProvider::new(&c).unwrap().can_see());

        c.vision = Some(true);
        assert!(OpenAiProvider::new(&c).unwrap().can_see());

        let mut seeing = ProviderProfile::builtin("openai").unwrap();
        seeing.name = "seeing".into();
        seeing.vision = Some(true);
        let profiles = [seeing];

        c.profile = Some("seeing".into());
        c.vision = None;
        assert!(OpenAiProvider::with_profiles(&c, &profiles)
            .unwrap()
            .can_see());

        c.vision = Some(false);
        assert!(!OpenAiProvider::with_profiles(&c, &profiles)
            .unwrap()
            .can_see());
    }

    /// `#2530`: a 413 used to be the server's JSON and nothing else — no size, no advice, and the
    /// next turn sent the identical body. The hint names the size that left, the cap when the
    /// answer declared one, and what the send path does about it.
    #[test]
    fn a_413_names_the_body_size_the_cap_and_what_the_send_path_does_about_it() {
        let c = cfg("http://h/v1");
        let p = OpenAiProvider::new(&c).unwrap();
        let sent = p.request_body(&[Message::user("hi")], &[]);

        let hint = p
            .explain(
                413,
                r#"{"error":{"message":"Request Entity Too Large","type":"api_error"}}"#,
                &sent,
                None,
            )
            .expect("a 413 carries a hint");
        assert!(
            hint.contains("older ones are sent as their description"),
            "{hint}"
        );
        assert!(
            hint.contains("this request body ("),
            "names what was sent: {hint}"
        );
        assert!(hint.contains("start a new session"), "{hint}");

        let capped = p
            .explain(
                413,
                "request body 18.5 MB exceeds the 10 MB limit",
                &sent,
                None,
            )
            .expect("a 413 carries a hint");
        assert!(capped.contains("over 10.0 MB"), "{capped}");
    }

    #[test]
    fn nested_clip_and_mmproj_keys_are_skipped_by_window_from_ollama_show() {
        let only_proj = serde_json::json!({
            "model_info": {
                "clip": { "context_length": 512 },
                "mmproj": { "context_length": 1024 }
            }
        });
        assert_eq!(window_from_ollama_show(&only_proj), None);

        let mixed = serde_json::json!({
            "model_info": {
                "clip": { "context_length": 999_999 },
                "llama": { "context_length": 32768 }
            }
        });
        assert_eq!(window_from_ollama_show(&mixed), Some(32768));
    }
}
