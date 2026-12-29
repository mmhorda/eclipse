//! How much a model thinks, and where the number goes.
//!
//! Two halves, and the split is the point. **What the user asks for** is one ladder, shared by every
//! backend: `none < minimal < low < medium < high < xhigh < max`. **What a backend accepts** is not
//! knowable from here — llama.cpp takes a graded `reasoning_effort` on some models and ignores it on
//! others, a bool-valued chat-template kwarg is the only switch on a third, and an endpoint may
//! reject a level with a 400 — so it is *declared*, per provider profile and per model, in an
//! editable manifest (see the `[[provider_profile.reasoning]]` table). This module holds the math
//! and the manifest shape; the manifests hold the knowledge.
//!
//! The clamping rule is borrowed from Hermes' `agent/reasoning_effort.clamp_effort`, and the
//! per-model mapping shape from Pi's `thinkingLevelMap` — both are the same idea: a requested level
//! resolves to a level *this* wire has, never upward, and a level that maps to nothing is omitted
//! rather than guessed.
//!
//! The floor is the one exception, and it is not upward — `#2800`: a request *weaker* than every
//! rung a wire supports resolves to that wire's weakest non-`none` rung, because there is nothing
//! below it to clamp to and sending nothing at all would silently drop the request. `low` on a
//! wire that offers only `medium` and `high` answers `medium`; the rule that a backend never
//! *costs* more than the ladder is about which rung is chosen, not about the floor.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The ladder, weakest first. A request is clamped *down* it and never up: a level a backend does
/// not have must not quietly cost more than the one that was asked for. The one floor is named in
/// the module doc (`#2800`): a request weaker than every rung a wire supports takes that wire's
/// weakest rung, because there is nothing weaker to clamp to.
pub const LADDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The level an install reasons at when nobody said otherwise: the `default` both shipped profiles
/// declare, and the line `config init` writes live into `config.toml`.
///
/// One constant because the two answers are one fact (`#276`). A starter file that says `medium`
/// while the resolver says nothing is the drift that makes a fresh install's read-out contradict
/// its own config — the starter's key is not a second opinion, it is the same answer written down
/// where the operator can see and edit it.
pub const SHIPPED_DEFAULT: &str = "medium";

/// What the read-out says when the next request carries no reasoning field at all.
///
/// Not `(unset)`: after `#276` an unset *file* means the level above, so the only thing left for
/// this label to mean is "nothing goes on the wire" — which is a fact about the backend, not a gap
/// in the configuration, and it should read like one.
pub const NOT_SENT: &str = "not sent";

/// The levels a `/reasoning` argument may name. `none` is here because it is also the off switch on
/// every backend measured so far; a manifest that has no disable maps it to nothing instead.
pub fn is_level(word: &str) -> bool {
    LADDER.contains(&word.trim().to_lowercase().as_str())
}

/// The word that says "put no reasoning field on the wire at all".
///
/// Deliberately *not* a rung of [`LADDER`]: `none` is the off switch — it asks the model to stop
/// thinking and puts a field on the wire — while `omit` sends nothing and leaves the endpoint's own
/// default in charge (`#278`). It is a word in the same place, because the two settings that decide
/// this are the file and the profile, and a second key for one knob would need a precedence rule
/// every surface has to honour forever.
pub const OMIT: &str = "omit";

/// Whether this word is the "send no field" sentinel rather than a level.
pub fn is_omit(word: &str) -> bool {
    word.trim().to_lowercase() == OMIT
}

fn rank(level: &str) -> Option<usize> {
    LADDER.iter().position(|l| *l == level)
}

/// What a backend's reasoning field takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Graded: the level itself goes on the wire (`reasoning_effort: "high"`).
    #[default]
    Level,
    /// A bool-valued switch (`chat_template_kwargs: {enable_thinking: true}`): every graded level
    /// means "on", the off level means "off", and there is nothing in between to send.
    Bool,
}

/// How a backend turns thinking off, which is not the same anywhere.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum OffSwitch {
    /// A level at the policy's field: `off = "none"`.
    Text(String),
    /// A bool at the policy's field: `off = false` for `enable_thinking`.
    Flag(bool),
    /// A whole body fragment, merged as it is: the switch is not at `field` at all.
    Body(serde_json::Value),
}

impl From<&str> for OffSwitch {
    fn from(text: &str) -> Self {
        OffSwitch::Text(text.to_string())
    }
}

impl OffSwitch {
    /// The value to put at the policy's field, when that is the shape it is.
    fn at_field(&self) -> Option<serde_json::Value> {
        match self {
            OffSwitch::Text(s) => Some(serde_json::Value::String(s.clone())),
            OffSwitch::Flag(b) => Some(serde_json::Value::Bool(*b)),
            OffSwitch::Body(_) => None,
        }
    }
}

/// One backend's reasoning policy, as a manifest declares it.
///
/// ```toml
/// [provider_profile.reasoning]
/// field  = "reasoning_effort"     # dotted path on the request body
/// kind   = "level"                # "level" (default) or "bool"
/// off    = "none"                 # level kind: what turns it off
/// levels = ["low", "medium", "high"]
/// map    = { minimal = "low", xhigh = "high" }
/// default = "medium"              # when nothing was set; absent = send nothing
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// Dotted path into the request body: `reasoning_effort`, or
    /// `chat_template_kwargs.enable_thinking`.
    pub field: String,
    #[serde(default)]
    pub kind: Kind,
    /// What disables reasoning on this backend: a level (`"none"`), a bool for a bool field, or a
    /// body fragment when the switch lives somewhere else entirely
    /// (`chat_template_kwargs = { enable_thinking = false }`). `None` = cannot be switched off.
    #[serde(default)]
    pub off: Option<OffSwitch>,
    /// The off switch to use instead of `off` when the base URL is Ollama itself, because Ollama
    /// ignores `reasoning_effort` on its native port and `think = false` 422s anywhere else.
    #[serde(default)]
    pub ollama_off: Option<OffSwitch>,
    /// The graded levels this wire accepts, weakest first. Empty = it has no graded dial (on/off
    /// only, or nothing at all).
    #[serde(default)]
    pub levels: Vec<String>,
    /// Declared vendor mappings, consulted before the ladder: `minimal = "low"`, `xhigh = "high"`.
    #[serde(default)]
    pub map: BTreeMap<String, String>,
    /// What to send when the user set nothing. Absent = send nothing and let the server default
    /// apply — which is the honest default, because an endpoint's own default is not ours to guess.
    #[serde(default)]
    pub default: Option<String>,
}

/// What one request should carry, and what can be said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wire {
    /// Put this value at the policy's field. `true`/`false` for a bool field, a string for a level.
    Set(serde_json::Value),
    /// Merge this fragment as it is: the switch is a whole table, not one field.
    Body(serde_json::Value),
    /// Send nothing: the backend has no dial for this ask (or no dial at all).
    Omit(Omitted),
}

/// Why nothing is being sent — the sentence `/reasoning` prints instead of pretending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Omitted {
    /// The policy has no field at all: this model does not reason, or nobody declared how it does.
    NoPolicy,
    /// A graded level was asked of a backend with no graded levels (it has an off switch only).
    NoLevels,
    /// The level resolves to nothing on this wire (its `map` says `null`, or it is not on the
    /// ladder and not in `levels`).
    NotOnThisWire,
    /// Nothing was asked and the policy declares no default.
    NothingAsked,
    /// Somebody decided, deliberately, that this route carries no reasoning field — the `omit`
    /// sentinel, in the file, in a profile's default, or from `/reasoning` for one session
    /// (`#278`). A different sentence from [`Omitted::NothingAsked`]: that one is an absence
    /// nobody chose.
    AskedToOmit,
}

impl Wire {
    /// The body patch this puts on the wire, as one dotted key.
    pub fn body(&self, policy: &Policy) -> serde_json::Value {
        match self {
            Wire::Set(value) => put(&policy.field, value.clone()),
            Wire::Body(fragment) => fragment.clone(),
            Wire::Omit(_) => serde_json::json!({}),
        }
    }
}

/// `{"a.b": v}` as a nested object: `{"a": {"b": v}}`. Public because a profile names the path for
/// anything it places (the reasoning field, `num_ctx`) and there should be one spelling of that.
pub fn field_path(field: &str, value: serde_json::Value) -> serde_json::Value {
    put(field, value)
}

/// `{"a.b": v}` as a nested object: `{"a": {"b": v}}`.
fn put(field: &str, value: serde_json::Value) -> serde_json::Value {
    let mut parts: Vec<&str> = field.split('.').filter(|p| !p.is_empty()).collect();
    let Some(last) = parts.pop() else {
        return serde_json::json!({});
    };
    let mut out = serde_json::json!({ last: value });
    for part in parts.into_iter().rev() {
        out = serde_json::json!({ part: out });
    }
    out
}

impl Policy {
    /// The real OpenAI API's graded vocabulary. No off switch: `reasoning_effort: "none"` is not
    /// something that endpoint accepts, and inventing it would be a 400.
    ///
    /// `default = medium` is what a fresh install reasons at (`#276`): a route nobody configured
    /// still gets a level this wire is known to take, and a route that declares no policy at all
    /// still gets no field. `SHIPPED_DEFAULT` is the same answer the starter file writes live, and
    /// the test below is what keeps the two from drifting apart.
    pub fn openai() -> Self {
        Self {
            field: "reasoning_effort".into(),
            kind: Kind::Level,
            off: None,
            ollama_off: None,
            levels: vec![
                "minimal".into(),
                "low".into(),
                "medium".into(),
                "high".into(),
            ],
            map: BTreeMap::new(),
            default: Some(SHIPPED_DEFAULT.into()),
        }
    }

    /// What a `custom` server (llama.cpp, llama-swap, vLLM, LM Studio) was measured to take on this
    /// fleet: a graded dial on some models, `none` as the off switch everywhere, `minimal` silently
    /// meaning "no thinking", and nothing above `high`. A model that ignores the graded levels
    /// overrides this in a manifest.
    ///
    /// `default = medium` for the reason `openai` declares it; a per-model entry that declares no
    /// default (the off-only gemma shape) sends nothing, which is what a graded level would be
    /// there: a level the server ignores, reported as if it had worked.
    pub fn custom() -> Self {
        let mut map = BTreeMap::new();
        map.insert("minimal".to_string(), "low".to_string());
        map.insert("xhigh".to_string(), "high".to_string());
        map.insert("max".to_string(), "high".to_string());
        Self {
            field: "reasoning_effort".into(),
            kind: Kind::Level,
            off: Some("none".into()),
            ollama_off: None,
            levels: vec!["low".into(), "medium".into(), "high".into()],
            map,
            default: Some(SHIPPED_DEFAULT.into()),
        }
    }

    /// What Ollama Cloud's OpenAI-compatible wire was measured to take: `xhigh` is `max` (its own
    /// top rung, undocumented but real), `minimal` is `low` (`minimal` is a 400 there), thinking
    /// defaults on and the only off switch is a top-level `reasoning_effort: "none"`. A local
    /// server on the same profile sends `think: false` instead — the native flag, which the cloud
    /// ignores — and the host matcher decides which of the two is in force.
    pub fn ollama_cloud() -> Self {
        let mut map = BTreeMap::new();
        map.insert("minimal".to_string(), "low".to_string());
        map.insert("xhigh".to_string(), "max".to_string());
        Self {
            field: "reasoning_effort".into(),
            kind: Kind::Level,
            off: Some("none".into()),
            ollama_off: Some(OffSwitch::Body(serde_json::json!({ "think": false }))),
            levels: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
            map,
            default: Some(SHIPPED_DEFAULT.into()),
        }
    }

    /// Whether this backend has any reasoning control at all.
    pub fn has_dial(&self) -> bool {
        !self.field.is_empty()
            && (self.off.is_some() || self.ollama_off.is_some() || !self.levels.is_empty())
    }

    /// The off switch as a word, when it is one — `asks_off` compares map targets against it.
    fn off_text(&self) -> Option<&str> {
        match &self.off {
            Some(OffSwitch::Text(text)) => Some(text.as_str()),
            _ => None,
        }
    }

    /// Whether this route can turn thinking off at all (`#293`). The switch in the dashboard's
    /// submenu is one of these: a route without an off draws it disabled, because the alternative
    /// is a control that presses and changes nothing.
    pub fn has_off(&self) -> bool {
        !self.field.is_empty() && (self.off.is_some() || self.ollama_off.is_some())
    }

    /// Whether it has graded levels, as opposed to only off/on.
    pub fn has_levels(&self) -> bool {
        !self.levels.is_empty()
    }

    /// The words this wire takes, as a menu should offer them (`#275`): the graded levels it
    /// declared, plus its off switch when it has one.
    ///
    /// The point of serving this instead of a union spelled in a front end is that a row offered
    /// is a row that works. `openai` has no off switch — `reasoning_effort: "none"` is a 400
    /// there — while `llamacpp` has `none` and only three rungs, and an off-only model can do
    /// nothing but turn thinking off. Empty for a policy with no dial at all, which the menu says
    /// in words instead of listing six dead ones.
    pub fn vocabulary(&self) -> Vec<String> {
        if !self.has_dial() {
            return Vec::new();
        }
        let mut out = self.levels.clone();
        // The off switch is asked for by the word `none` whatever shape it takes — a level, a
        // bool, or a body fragment — because that is the word `asks_off` recognises, and a
        // fragment is not something a person types.
        if self.has_off() && !out.iter().any(|l| l == "none") {
            out.push("none".to_string());
        }
        out
    }

    /// The effort in force when nothing was asked *and* nothing was configured.
    pub fn default_effort(&self) -> Option<&str> {
        self.default.as_deref()
    }

    /// The declared default as the resolver will compare it: a manifest may spell `default =
    /// "Medium"`, and the ladder and the `map` are lowercased, so a default taken verbatim would
    /// silently be `NotOnThisWire`. An empty or blank default is no default at all.
    fn normalized_default(&self) -> Option<String> {
        self.default_effort()
            .map(|d| d.trim().to_lowercase())
            .filter(|d| !d.is_empty())
    }

    /// Resolve a requested level into what this request carries.
    pub fn resolve(&self, requested: Option<&str>) -> Wire {
        self.resolve_at(requested, None)
    }

    /// The same, with the endpoint in hand: Ollama ignores `reasoning_effort` on its native port
    /// and `think = false` 422s everywhere else, so which switch is the off switch is a property of
    /// where the request is going.
    pub fn resolve_at(&self, requested: Option<&str>, base_url: Option<&str>) -> Wire {
        if !self.has_dial() {
            return Wire::Omit(Omitted::NoPolicy);
        }
        let asked = requested
            .map(|r| r.trim().to_lowercase())
            .filter(|r| !r.is_empty());
        let Some(asked) = asked.or_else(|| self.normalized_default()) else {
            return Wire::Omit(Omitted::NothingAsked);
        };
        // Before the ladder, and before the off switch: the sentinel is not a level any wire is
        // asked to take, it is the absence of the field, so nothing may clamp it into something
        // that is sent.
        if is_omit(&asked) {
            return Wire::Omit(Omitted::AskedToOmit);
        }
        if asks_off(&asked, self) {
            return match self.off_wire(base_url) {
                Some(Wire::Body(fragment)) => Wire::Body(fragment),
                Some(Wire::Set(value)) => Wire::Set(value),
                _ => Wire::Omit(Omitted::NotOnThisWire),
            };
        }
        match self.kind {
            // `#2335`: a bool switch has nothing to grade, but it still only says "on" to a word it
            // knows: a misspelled `reasoning_effort` ("warp") used to resolve to `true` and be
            // reported as "sends thinking on", where a `Kind::Level` policy omits the same word.
            // Enabling thinking on a typo is the one failure the off switch cannot undo.
            Kind::Bool => {
                let known = is_level(&asked)
                    || self
                        .levels
                        .iter()
                        .any(|level| level.to_lowercase() == asked)
                    || self.map.contains_key(&asked);
                match self.on_value() {
                    Some(value) if known => Wire::Set(value),
                    _ => Wire::Omit(Omitted::NotOnThisWire),
                }
            }
            Kind::Level => {
                if !self.has_levels() {
                    // An off switch and nothing else: an enabled ask has nowhere to go. Sending
                    // the level anyway is how a "high" that changed nothing gets reported as if it
                    // had worked.
                    return Wire::Omit(Omitted::NoLevels);
                }
                match clamp(&asked, self) {
                    Some(level) => Wire::Set(serde_json::Value::String(level)),
                    None => Wire::Omit(Omitted::NotOnThisWire),
                }
            }
        }
    }

    /// A sentence for a report: what this ask becomes on this backend.
    ///
    /// The address is not in the policy, and it decides one thing the sentence has to get right:
    /// a local Ollama honours `{"think": false}` where the cloud takes `reasoning_effort: "none"`
    /// (#2103). Without it the report describes the cloud's field for a route that sends the
    /// native flag instead, so a caller that knows the route's `base_url` passes it here — and
    /// [`describe`](Self::describe) is the answer for one that does not.
    pub fn describe_at(&self, requested: Option<&str>, base_url: Option<&str>) -> String {
        if !self.has_dial() {
            return "no reasoning control on this backend".to_string();
        }
        let asked = requested
            .map(|r| r.trim().to_lowercase())
            .filter(|r| !r.is_empty())
            .or_else(|| self.normalized_default());
        let Some(asked) = asked else {
            return "not sent: nothing asked and this backend declares no default".to_string();
        };
        match self.resolve_at(Some(&asked), base_url) {
            Wire::Set(serde_json::Value::String(clamped)) if clamped == asked => {
                format!("sends {clamped}")
            }
            // A clamp is said out loud: a report that echoed the request would claim a level this
            // backend does not have.
            Wire::Set(serde_json::Value::String(clamped)) => format!("{asked} → sends {clamped}"),
            Wire::Set(serde_json::Value::Bool(true)) => "sends thinking on".to_string(),
            Wire::Set(serde_json::Value::Bool(false)) => "sends thinking off".to_string(),
            Wire::Set(_) => "sends it".to_string(),
            // The switch is a table, not a level: name the keys rather than the JSON.
            Wire::Body(fragment) => {
                let keys: Vec<String> = fragment
                    .as_object()
                    .map(|o| o.keys().cloned().collect())
                    .unwrap_or_default();
                if keys.is_empty() {
                    format!("{asked} → sends a body fragment")
                } else {
                    format!("{asked} → sends {}", keys.join(", "))
                }
            }
            Wire::Omit(Omitted::NoLevels) => {
                "not sent: this backend has no levels, only on or off".to_string()
            }
            Wire::Omit(Omitted::NotOnThisWire) => {
                format!("not sent: {asked} is not a level this backend takes")
            }
            Wire::Omit(Omitted::NothingAsked) => "not sent: nothing asked".to_string(),
            Wire::Omit(Omitted::AskedToOmit) => {
                "not sent: asked for no field on this route".to_string()
            }
            Wire::Omit(Omitted::NoPolicy) => "no reasoning control on this backend".to_string(),
        }
    }

    /// [`describe_at`](Self::describe_at) for a caller that does not know the route's address.
    pub fn describe(&self, requested: Option<&str>) -> String {
        self.describe_at(requested, None)
    }

    /// The switch this endpoint honours, as the wire shape to send.
    fn off_wire(&self, base_url: Option<&str>) -> Option<Wire> {
        let chosen = match (&self.ollama_off, base_url) {
            (Some(switch), Some(url)) if looks_like_ollama(url) => switch,
            _ => self.off.as_ref()?,
        };
        Some(match chosen {
            OffSwitch::Body(fragment) => Wire::Body(fragment.clone()),
            other => Wire::Set(other.at_field()?),
        })
    }

    fn on_value(&self) -> Option<serde_json::Value> {
        match self.kind {
            Kind::Bool => Some(serde_json::Value::Bool(true)),
            Kind::Level => self.levels.first().cloned().map(serde_json::Value::String),
        }
    }
}

/// Is this base URL Ollama *itself* rather than something that merely speaks its wire?
///
/// The native port, or a host name that names Ollama and is not a public domain: a container/service
/// name (`ollama`, `my-ollama`), or one under a private label (`ollama.lan`, `ollama.internal`).
/// `https://ollama.com` is the cloud — it speaks the OpenAI wire, ignores `think` and takes
/// `reasoning_effort: "none"` — so a substring test on the whole URL would get this exactly backwards.
pub fn looks_like_ollama(base_url: &str) -> bool {
    let trimmed = base_url.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(without_scheme);
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    if authority.is_empty() {
        return false;
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (authority, None),
    };
    // The native port is Ollama whatever it is called.
    if port == Some("11434") {
        return true;
    }
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if host.is_empty() || !host.contains("ollama") {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    // A single label is a container or service name: `ollama`, `my-ollama`.
    if labels.len() == 1 {
        return true;
    }
    // `home.arpa` is the reserved tree for a home network, so anything under `.arpa` is somebody's
    // own (#2104). The test is on the whole host: a label from `split('.')` never contains a dot,
    // so `label.ends_with(".arpa")` could not fire — and `home.arpa` cannot be one label either.
    if host.ends_with(".arpa") {
        return true;
    }
    // Anything under a private label is on somebody's own network.
    const PRIVATE: [&str; 5] = ["local", "lan", "internal", "home", "localdomain"];
    labels.iter().any(|label| PRIVATE.contains(label))
}

/// Whether this ask is the off switch — by name, or by a declared `map` that points at it.
fn asks_off(asked: &str, policy: &Policy) -> bool {
    // `#830`: three spellings of one answer. `none` is the wire's own word, `off` is the config's
    // (`reasoning_effort = "off"` is what every route in the fleet writes, and `config check`
    // prints it as `off → none`), and `false` is the bool-shaped switch's. None of them is a level
    // `is_level` accepts, so reading all three as the off switch loses nothing — and before this,
    // a route that said "off" fell through to the ladder, was not a level, and had its field
    // *omitted*, which on a server whose thinking defaults to on is the opposite of what it asked.
    if matches!(asked, "none" | "off" | "false") {
        return true;
    }
    let Some(mapped) = policy.map.get(asked) else {
        return false;
    };
    // `#2467`: a map target naming the off switch is the off switch whatever shape the switch
    // itself takes — `off_text()` is `None` for a `Flag(false)` or a `Body` fragment, so
    // `minimal = "none"` on a bool backend sent `true` (thinking *on*) and on a body backend sent
    // the string `"none"` at `field` instead of the fragment.
    if matches!(mapped.as_str(), "none" | "off" | "false") {
        return true;
    }
    policy.off_text().is_some_and(|off| mapped == off)
}

/// The nearest level this wire has, never stronger than the one asked for.
///
/// Verbatim when supported; a declared `map` wins over the ladder; otherwise the nearest *weaker*
/// supported level, and only when nothing weaker exists the weakest supported one. `none` is never
/// a degradation target: clamping an enabled ask down to it would silently switch thinking off.
fn clamp(asked: &str, policy: &Policy) -> Option<String> {
    // Verbatim against the *declared* list, whatever the levels are called: a custom endpoint's
    // bespoke name (`turbo`) is a level, even though it is not a rung of our ladder.
    if let Some(level) = policy
        .levels
        .iter()
        .find(|level| level.to_lowercase() == asked)
    {
        return Some(level.clone());
    }
    if let Some(mapped) = policy.map.get(asked) {
        let known = policy
            .levels
            .iter()
            .find(|level| level.as_str() == mapped.as_str());
        return Some(known.cloned().unwrap_or_else(|| mapped.clone()));
    }
    // Clamping needs the ladder: only a named rung has a "nearest weaker" one.
    let supported: Vec<&String> = policy
        .levels
        .iter()
        .filter(|level| rank(&level.to_lowercase()).is_some())
        .collect();
    if supported.is_empty() {
        return None;
    }
    let asked_rank = rank(asked)?;
    let mut weaker: Vec<&&String> = supported
        .iter()
        .filter(|level| level.to_lowercase() != "none")
        .filter(|level| {
            rank(&level.to_lowercase())
                .map(|r| r < asked_rank)
                .unwrap_or(false)
        })
        .collect();
    weaker.sort_by_key(|level| rank(&level.to_lowercase()));
    if let Some(best) = weaker.pop() {
        return Some((**best).clone());
    }
    let mut any: Vec<&&String> = supported
        .iter()
        .filter(|level| level.to_lowercase() != "none")
        .collect();
    any.sort_by_key(|level| rank(&level.to_lowercase()));
    any.first().map(|level| (**level).clone())
}

/// The effort a request carries, read **per request**.
///
/// The issue this exists for: `[provider] reasoning_effort` is copied into the client's options when
/// the client is built, so the one moment you want a different level — right after a turn that
/// thought too little — is the one the running session cannot do. So the configured level stays the
/// *default*, and a session override sits in front of it, in an `Arc` shared by every route the
/// session opened.
///
/// `#830`: three facts, not two, and the middle one used to be missing. A route's own
/// `reasoning_effort` is a declaration about *that* endpoint — `off` for a small model that reasons
/// badly, a level for a big one — and it outranks `[provider]`'s default. Before this, one dial
/// built from `[provider] reasoning_effort` was handed to every route and the route's own value was
/// discarded at construction, so `[[provider.route]] ovms` saying `off` still reasoned at `high`.
///
/// The two shared cells are what `/reasoning` and `--global` must reach: the default is the file's
/// level for every route that declares none, and the override is the session's own answer for all of
/// them. Each dial keeps the one fact that is its own — the route's declaration.
#[derive(Debug, Default)]
pub struct Dial {
    /// The route's own `reasoning_effort`, when it declares one. `None` inherits the shared default.
    ///
    /// This is the field `#830` added: a per-route declaration is not an opinion about the session,
    /// it is a fact about the endpoint, so nothing the session does may overwrite it.
    route: Option<String>,
    /// The cells every dial of one session shares.
    session: Session,
}

/// The two levels that are *not* per route: the file's default and the session's override.
///
/// One object so a caller cannot hand a dial a default and forget the override, which is how a
/// `/reasoning high` would reach the first route and not a fallback hop.
#[derive(Debug, Default, Clone)]
pub struct Session {
    /// `[provider] reasoning_effort`, as loaded — and `#604`: updated when `/reasoning --global`
    /// writes the file. It used to be left as loaded, so the dial kept saying "config.toml says
    /// low" about a file that now said something else, and `default` reverted to the old level.
    default: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// `/reasoning <level>` for this process. `None` = follow the configuration, `Some(Some(level))`
    /// = that level, and `Some(None)` = **no field at all**, whatever the file says — which is what
    /// [`Dial::set_session`] with `None` means (`#2003`).
    chosen: std::sync::Arc<std::sync::Mutex<Option<Option<String>>>>,
}

impl Session {
    /// The default a whole process reads: `[provider] reasoning_effort`, cleaned.
    pub fn new(default: Option<String>) -> Self {
        Self {
            default: std::sync::Arc::new(std::sync::Mutex::new(clean(default.as_deref()))),
            chosen: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// One route's dial: its own declaration, on the session's two shared cells.
    pub fn dial(&self, route: Option<String>) -> Dial {
        Dial {
            route: clean(route.as_deref()),
            session: self.clone(),
        }
    }

    /// What `/reasoning --global <level>` just wrote to the file, for every route that declares
    /// no level of its own.
    pub fn set_default(&self, level: Option<&str>) {
        let mut default = self.default.lock().unwrap_or_else(|e| e.into_inner());
        *default = clean(level);
    }

    /// `/reasoning <level>`: from the next request on, in this process only — on every route.
    pub fn set_chosen(&self, level: Option<String>) {
        let mut chosen = self.chosen.lock().unwrap_or_else(|e| e.into_inner());
        *chosen = Some(level.map(|l| l.trim().to_lowercase()));
    }

    /// Drop the override: the configuration is in force again, on every route.
    pub fn clear_chosen(&self) {
        let mut chosen = self.chosen.lock().unwrap_or_else(|e| e.into_inner());
        *chosen = None;
    }

    /// The session's own answer, if it gave one.
    fn chosen(&self) -> Option<Option<String>> {
        self.chosen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The file's default, for a route that declares none.
    fn default(&self) -> Option<String> {
        self.default
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Dial {
    /// A dial with no route behind it: `configured` is the default this one dial reads.
    ///
    /// The shape every provider built without a session uses (`OpenAiProvider::new`), and the one
    /// the tests write: a single dial, one level, nothing shared.
    pub fn new(configured: Option<String>) -> Self {
        Self {
            route: None,
            session: Session::new(configured),
        }
    }

    /// `#604`: what `/reasoning --global <level>` just wrote to the file, so the next report says
    /// the file's level instead of the one this process started with.
    pub fn set_configured(&self, level: Option<&str>) {
        self.session.set_default(level);
    }

    /// What the next request should ask for: the session's override, else this route's own
    /// declaration, else the file's default.
    pub fn effort(&self) -> Option<String> {
        self.effort_with_scope(None)
    }

    fn effective_chosen(&self, scope: Option<&EffortScope>) -> Option<Option<String>> {
        let active = scope
            .cloned()
            .or_else(|| SESSION_EFFORT.try_with(|s| s.clone()).ok().flatten());
        match active {
            Some(EffortScope::Override(level)) => Some(level),
            Some(EffortScope::FileDefault) => None,
            None => self.session.chosen(),
        }
    }

    fn effort_with_scope(&self, scope: Option<&EffortScope>) -> Option<String> {
        match self.effective_chosen(scope) {
            // `#2003`: a session that asked for no field answers with the word the wire already
            // understands for "no field". It used to answer `None`, which the provider read as
            // "nothing asked" — so the route's declared default (`medium`) went out while the
            // read-out said `not sent`.
            Some(None) => Some(OMIT.to_string()),
            Some(level) => level,
            None => self.configured(),
        }
    }

    /// `/reasoning <level>`: from the next request on, in this process only, on every route that
    /// shares this session, which is what a fallback hop must see. `None` asks for **no field**
    /// (`#2003`) rather than going back to the file — that is [`Dial::clear_session`].
    pub fn set_session(&self, level: Option<String>) {
        self.session.set_chosen(level);
    }

    /// Drop the override: the configuration is in force again.
    pub fn clear_session(&self) {
        self.session.clear_chosen();
    }

    /// What was configured for this route, for a report that has to say "the same as the file".
    ///
    /// A route that declares its own level answers with it — that *is* what the file configures for
    /// this route — and every other route answers with `[provider] reasoning_effort`.
    pub fn configured(&self) -> Option<String> {
        self.route.clone().or_else(|| self.session.default())
    }

    /// Whether a session override is in force.
    pub fn overridden(&self) -> bool {
        self.effective_chosen(None).is_some()
    }

    /// The level in force, with the one clause that makes an override visible: `high`,
    /// `high (this session; config.toml says low)`, `medium (this backend's default; config.toml
    /// sets nothing)`, or `not sent`.
    ///
    /// This is the read-out's wording and `/reasoning`'s, from one function, so the line under the
    /// composer cannot claim a level the report does not. Three answers, because a dial has three:
    /// the session asked (`/reasoning high`), the file asked, or neither did and the route's own
    /// policy supplies the shipped default (`#276`). `not sent` is the fourth case and a fact, not
    /// a shrug: the backend takes no level, or nobody declared one, so the field is not on the wire.
    pub fn in_force(&self) -> String {
        self.resolution(None).1
    }

    /// What is in force, and where it came from: `(level, wording)`.
    ///
    /// `default` is the route's declared default — [`crate::provider::Reasoning::declared_default`]
    /// — and it is a parameter rather than a field because a route changes under a live dial
    /// (`/model`), and a copy taken at construction is how a read-out starts describing a backend
    /// the session left behind.
    fn resolution(&self, default: Option<&str>) -> (Option<String>, String) {
        self.resolution_with_scope(default, None)
    }

    fn resolution_with_scope(
        &self,
        default: Option<&str>,
        scope: Option<&EffortScope>,
    ) -> (Option<String>, String) {
        let session_level = self.effective_chosen(scope);
        match session_level {
            // `/reasoning <level>`: the session's own answer, and it says so. `omit` is a word a
            // session may choose (`#278`), and the report calls the outcome what it is.
            Some(Some(level)) => {
                let label = (!is_omit(&level)).then(|| level.clone());
                let word = shown(label.as_deref());
                let said = match self.configured() {
                    Some(configured) if is_omit(&configured) => {
                        format!("{word} (this session; config.toml asks for no field)")
                    }
                    Some(configured) => {
                        format!("{word} (this session; config.toml says {configured})")
                    }
                    None => format!("{word} (this session; config.toml sets nothing)"),
                };
                (label, said)
            }
            // `/reasoning default` after an override, or an override that asked for nothing:
            // the session decided, and what it decided is "no field".
            Some(None) => {
                let said = match self.configured() {
                    Some(configured) if is_omit(&configured) => {
                        format!("{NOT_SENT} (this session; config.toml asks for no field)")
                    }
                    Some(configured) => {
                        format!("{NOT_SENT} (this session; config.toml says {configured})")
                    }
                    None => format!("{NOT_SENT} (this session; config.toml sets nothing)"),
                };
                (None, said)
            }
            None => match self.configured() {
                Some(configured) if is_omit(&configured) => {
                    (None, format!("{NOT_SENT} (config.toml asks for no field)"))
                }
                Some(configured) => (Some(configured.to_string()), configured.to_string()),
                // Nobody set it: the route's declared default is the shipped answer, and the
                // wording says so rather than pretending the file named it.
                None => match clean(default) {
                    Some(level) if is_omit(&level) => (
                        None,
                        format!("{NOT_SENT} (this backend's default; config.toml sets nothing)"),
                    ),
                    Some(level) => (
                        Some(level.clone()),
                        format!("{level} (this backend's default; config.toml sets nothing)"),
                    ),
                    None => (None, NOT_SENT.to_string()),
                },
            },
        }
    }
}

/// What a report calls a level: the level itself, or `not sent` when there is none — which is what
/// the `omit` sentinel resolves to (`#278`).
fn shown(level: Option<&str>) -> String {
    level.unwrap_or(NOT_SENT).to_string()
}

/// A level as the dial holds them: trimmed, lowercased, empty means absent.
fn clean(level: Option<&str>) -> Option<String> {
    level
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty())
}

/// The effort in force, in the forms each surface needs (`#264`).
///
/// One struct rather than four parallel strings, because the line under the composer, the
/// full-screen read-out, `/status` and the dashboard all answer the same question and had all been
/// answering it differently — three of them by silence.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InForce {
    /// `high`, or `not sent` — the read-out's form, short enough for a line that is already full.
    pub label: String,
    /// `high (this session; config.toml says low)` — `/reasoning`'s and `/status`'s form.
    pub in_force: String,
    /// Whether `/reasoning` moved it for this process.
    pub session: bool,
    /// The level came from the backend's declared default, not from the file or the session: the
    /// one origin a reader would otherwise have to guess at, because nothing in `config.toml` says
    /// it.
    pub by_default: bool,
    /// What that level becomes on the route in force, in the provider's own words. Empty when
    /// nobody could resolve it — a read-out that filled this in from a table would be the second
    /// guess `/reasoning` exists to prevent.
    pub resolved: String,
}

impl InForce {
    /// The whole thing in one sentence: the level and its origin, then the field it is sent as.
    ///
    /// One formatter, because `/status`, the dashboard's `title` and the full-screen interface's
    /// tooltip all describe one dial — and three copies of that sentence is how a read-out starts
    /// disagreeing with a command about the same session (`#264`).
    pub fn sentence(&self) -> String {
        if self.resolved.is_empty() {
            return self.in_force.clone();
        }
        // "not sent" is already the whole answer, and the backend's reason stands in for it:
        // "not sent · on this backend: not sent: nothing asked" is one contradiction too many.
        if self.label == NOT_SENT {
            return self.resolved.clone();
        }
        format!("{} · on this backend: {}", self.in_force, self.resolved)
    }
}

impl Dial {
    /// The dial's own half of [`InForce`]: what it will ask for, why, and what that becomes.
    ///
    /// `default` is the route in force's declared default (`#276`): `Some("medium")` on both
    /// shipped profiles, `None` for a backend that declares no policy or no default. With no
    /// session override and no file value, that is the level the next request carries — and the
    /// label says `not sent`, not a guessed level, when even that is absent.
    pub fn in_force_report(&self, default: Option<&str>) -> InForce {
        self.in_force_report_with_scope(default, None)
    }

    fn in_force_report_with_scope(
        &self,
        default: Option<&str>,
        scope: Option<&EffortScope>,
    ) -> InForce {
        let (level, in_force) = self.resolution_with_scope(default, scope);
        let overridden = self.effective_chosen(scope).is_some();
        InForce {
            label: level.clone().unwrap_or_else(|| NOT_SENT.to_string()),
            by_default: level.is_some() && !overridden && self.configured().is_none(),
            in_force,
            session: overridden,
            resolved: String::new(),
        }
    }
}

/// Per-run task-local effort override so concurrent sessions on a shared `Agent` keep their own
/// effort without mutating the process-wide `Dial`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortScope {
    /// Use this session's override (`Some(level)` or `None` for `OMIT`), ignoring `Dial.session.chosen`.
    Override(Option<String>),
    /// Use the route's file/declared default, ignoring `Dial.session.chosen`.
    FileDefault,
}

tokio::task_local! {
    static SESSION_EFFORT: Option<EffortScope>;
}

/// Scope `SESSION_EFFORT` to one run's task.
pub async fn scope_session_effort<F: std::future::Future>(
    scope: Option<EffortScope>,
    fut: F,
) -> F::Output {
    SESSION_EFFORT.scope(scope, fut).await
}

/// The exact level string that goes on the wire for `asked` under `control`, or `None` when
/// nothing is sent (`not sent`).
pub fn sent_effort(
    control: Option<&crate::provider::Reasoning>,
    asked: Option<&str>,
    base_url: Option<&str>,
) -> Option<String> {
    use crate::provider::Reasoning;
    match control {
        Some(Reasoning::Off) | None => None,
        Some(Reasoning::Policy(policy)) => match policy.resolve_at(asked, base_url) {
            Wire::Set(serde_json::Value::String(level)) => Some(level),
            Wire::Set(serde_json::Value::Bool(false)) | Wire::Body(_) => Some("none".to_string()),
            Wire::Set(serde_json::Value::Bool(true)) => clean(asked)
                .or_else(|| clean(policy.default_effort()))
                .filter(|l| !is_omit(l)),
            Wire::Set(_) => clean(asked),
            Wire::Omit(_) => None,
        },
        Some(Reasoning::Undeclared) => {
            clean(asked).filter(|l| !is_omit(l) && l != "off" && is_level(l))
        }
    }
}

/// The effort label recorded in `turn_routes` for what the request actually sent.
pub fn sent_effort_label(
    control: Option<&crate::provider::Reasoning>,
    asked: Option<&str>,
    base_url: Option<&str>,
) -> String {
    match control {
        Some(_) => sent_effort(control, asked, base_url).unwrap_or_else(|| NOT_SENT.to_string()),
        None => clean(asked)
            .filter(|l| !is_omit(l))
            .unwrap_or_else(|| NOT_SENT.to_string()),
    }
}

/// The whole report for a dial and the route behind it: the one construction every front uses.
///
/// `control` is what the next request's route resolves to ([`crate::provider::Reasoning`]), and it
/// supplies both halves the dial cannot answer alone — the declared default (`#276`) and the
/// backend's own sentence for what a level becomes. `base_url` is that route's address, which the
/// sentence needs because it decides the off switch (`#2103`). `Agent::reasoning_report()`, the
/// full-screen read-out and `/reasoning` all call this, so a surface cannot describe the dial
/// differently from the command that moved it.
pub fn report_for(
    dial: &Dial,
    control: Option<&crate::provider::Reasoning>,
    base_url: Option<&str>,
) -> InForce {
    report_with_scope(dial, None, control, base_url)
}

/// [`report_for`] evaluated under an explicit [`EffortScope`] without mutating the shared dial.
pub fn report_with_scope(
    dial: &Dial,
    scope: Option<&EffortScope>,
    control: Option<&crate::provider::Reasoning>,
    base_url: Option<&str>,
) -> InForce {
    let mut report =
        dial.in_force_report_with_scope(control.and_then(|c| c.declared_default()), scope);
    let asked = dial.effort_with_scope(scope);
    if control.is_some() {
        report.label = sent_effort(control, asked.as_deref(), base_url)
            .unwrap_or_else(|| NOT_SENT.to_string());
    }
    report.resolved = sentence(control, asked.as_deref(), base_url);
    report
}

/// A dial every route of one session shares.
pub type Shared = std::sync::Arc<Dial>;

/// One sentence for a level, given the control a route resolved to. The single wording for
/// `/reasoning`, the launch panel and the readout, so a clamp is described the same way wherever it
/// is reported.
///
/// `None` means this agent could not resolve a profile at all — not "no reasoning control", which
/// is [`crate::provider::Reasoning::Off`]. `base_url` is the route's address, which `Policy` cannot
/// carry and which decides the off switch (`#2103`).
pub fn sentence(
    control: Option<&crate::provider::Reasoning>,
    level: Option<&str>,
    base_url: Option<&str>,
) -> String {
    use crate::provider::Reasoning;
    match control {
        None => "unknown: this agent has no provider configuration to describe".to_string(),
        Some(Reasoning::Policy(policy)) => policy.describe_at(level, base_url),
        Some(Reasoning::Off) => "no reasoning control on this model".to_string(),
        // `#2003`: this mirrors what `provider.rs` puts on the wire for an undeclared backend — a
        // rung goes out verbatim, and `omit`, `off` and any word outside the ladder send nothing.
        // The sentence used to promise "sent as-is" for every value, including the three the body
        // builder drops.
        Some(Reasoning::Undeclared) => match level {
            Some(level) => {
                let level = level.trim().to_ascii_lowercase();
                if level.is_empty() {
                    "not sent: nothing was asked and nothing is configured".to_string()
                } else if is_omit(&level) || level == "off" || !is_level(&level) {
                    format!("not sent: {level} is not a field this backend takes")
                } else {
                    "sent as-is (this backend declares no reasoning control)".to_string()
                }
            }
            None => "not sent: nothing was asked and nothing is configured".to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#278`: the sentinel answers before the ladder, so no policy can clamp it into a level that
    /// is sent — and the sentence says it was a decision, not an absence.
    #[test]
    fn the_omit_sentinel_is_answered_before_the_ladder_and_says_so() {
        for policy in [Policy::openai(), Policy::custom()] {
            assert_eq!(
                policy.resolve(Some(OMIT)),
                Wire::Omit(Omitted::AskedToOmit),
                "resolve({OMIT}) on a policy with a dial"
            );
        }
        // A backend with no dial at all keeps its own answer: there is no field for the operator
        // to omit, and saying "asked for no field" would hide that the model has no control.
        assert_eq!(
            Policy::default().resolve(Some(OMIT)),
            Wire::Omit(Omitted::NoPolicy)
        );
        assert_eq!(
            Policy::openai().describe(Some(OMIT)),
            "not sent: asked for no field on this route"
        );
        // Not a level: nothing may reach it by clamping, and the menu must not offer it (the
        // vocabulary test above holds that an offered word goes on the wire).
        assert!(!is_level(OMIT));
        assert!(is_omit("  OMIT "));
        assert!(!is_omit("none"));
        for policy in [Policy::openai(), Policy::custom()] {
            assert!(!policy.vocabulary().iter().any(|w| w == OMIT), "{policy:?}");
        }
    }

    /// A profile may ship the sentinel as its default: the route then carries no field unless a
    /// session asks for a level, which is how an operator keeps a config quiet without Rust.
    #[test]
    fn a_profile_default_of_omit_carries_no_field() {
        let mut policy = Policy::openai();
        policy.default = Some(OMIT.to_string());
        assert_eq!(policy.resolve(None), Wire::Omit(Omitted::AskedToOmit));
        assert_eq!(
            policy.describe(None),
            "not sent: asked for no field on this route"
        );
        // And a session still outranks it, which is the point of a default rather than a switch.
        assert_eq!(
            policy.resolve(Some("high")),
            Wire::Set(serde_json::Value::String("high".into()))
        );
    }

    /// The read-out's wording for a session that asked for no field: `not sent`, with the file's
    /// own answer beside it — never the word `omit`, which is a spelling rather than a state.
    #[test]
    fn a_session_that_asked_for_no_field_reports_not_sent() {
        let dial = Dial::new(Some(SHIPPED_DEFAULT.to_string()));
        dial.set_session(Some(OMIT.to_string()));
        let report = dial.in_force_report(Some(SHIPPED_DEFAULT));
        assert_eq!(report.label, NOT_SENT);
        assert_eq!(
            report.in_force,
            format!("{NOT_SENT} (this session; config.toml says {SHIPPED_DEFAULT})")
        );
        assert!(report.session);

        // The same word written into the file, with no session override.
        let configured = Dial::new(Some(OMIT.to_string()));
        let report = configured.in_force_report(Some(SHIPPED_DEFAULT));
        assert_eq!(report.label, NOT_SENT);
        assert_eq!(
            report.in_force,
            format!("{NOT_SENT} (config.toml asks for no field)")
        );
    }

    /// `#275`: the menu may only offer what the wire takes. `openai` has no off switch —
    /// `reasoning_effort: "none"` is a 400 there — and `llamacpp` has one, whatever shape it takes.
    #[test]
    fn the_vocabulary_is_the_wires_own_and_not_a_union() {
        assert_eq!(
            Policy::openai().vocabulary(),
            vec!["minimal", "low", "medium", "high"],
            "four rungs, no off switch to offer"
        );
        assert_eq!(
            Policy::custom().vocabulary(),
            vec!["low", "medium", "high", "none"],
            "its three rungs, then the word its off switch is asked for by"
        );
        assert!(
            Policy::default().vocabulary().is_empty(),
            "a policy with no dial has nothing to offer, and saying so is the answer"
        );
        // Every word offered resolves to something that goes on the wire: a menu row that cannot
        // be clicked is the bug this exists to prevent.
        for policy in [Policy::openai(), Policy::custom()] {
            for level in policy.vocabulary() {
                assert!(
                    !matches!(policy.resolve(Some(&level)), Wire::Omit(_)),
                    "{level} is offered but refused"
                );
            }
        }
    }

    #[test]
    fn the_session_override_wins_over_the_configured_level_until_it_is_cleared() {
        let dial = Dial::new(Some("low".into()));
        assert_eq!(dial.effort().as_deref(), Some("low"));
        assert!(!dial.overridden());
        dial.set_session(Some(" HIGH ".into()));
        assert_eq!(
            dial.effort().as_deref(),
            Some("high"),
            "trimmed, lowercased"
        );
        assert!(dial.overridden());
        dial.clear_session();
        assert_eq!(
            dial.effort().as_deref(),
            Some("low"),
            "the configuration is back in force"
        );
        assert!(!dial.overridden());
    }

    /// `/reasoning default` after a session override asks for *nothing*, which is not the same as
    /// asking for what the file says.
    #[test]
    fn an_explicit_absence_is_a_decision_not_a_fallthrough() {
        let dial = Dial::new(Some("low".into()));
        dial.set_session(None);
        // `#2003`: the provider reads `effort()` per request, and `None` there means "nothing asked"
        // — which fell through to the route's declared default. The decision is `OMIT`, the word the
        // wire answers with "no field".
        assert_eq!(dial.effort().as_deref(), Some(OMIT));
        assert!(dial.overridden(), "the override is still a decision");
        dial.clear_session();
        assert_eq!(dial.effort().as_deref(), Some("low"));
    }

    /// `#2003`: the sentence a report prints has to agree with what `provider.rs` puts on the wire
    /// for a backend that declares no reasoning control — a rung goes out, and `omit`, `off` and a
    /// word outside the ladder do not.
    #[test]
    fn an_undeclared_backend_says_what_it_actually_sends() {
        use crate::provider::Reasoning;
        let undeclared = Reasoning::Undeclared;
        assert_eq!(
            sentence(Some(&undeclared), Some("high"), None),
            "sent as-is (this backend declares no reasoning control)"
        );
        for dropped in ["omit", "off", "warp"] {
            let said = sentence(Some(&undeclared), Some(dropped), None);
            assert!(
                said.starts_with("not sent"),
                "{dropped} is not on the wire, so it cannot be described as sent: {said}"
            );
        }
        assert!(sentence(Some(&undeclared), None, None).starts_with("not sent"));
    }

    /// `#2103`: the address decides which off switch a policy sends, so the sentence has to be
    /// built with it. The same policy and the same ask report the cloud's `reasoning_effort: none`
    /// for a public endpoint and Ollama's native `think` flag for a local one.
    #[test]
    fn the_report_names_the_ollama_switch_only_when_the_route_is_ollama() {
        use crate::provider::Reasoning;
        let control = Reasoning::Policy(Policy::ollama_cloud());
        let local = "http://127.0.0.1:11434/v1";
        let cloud = "https://ollama.com/v1";
        assert_eq!(
            sentence(Some(&control), Some("none"), Some(local)),
            "none → sends think",
            "a local server is sent the native flag, and the report has to name the field it sends"
        );
        assert_eq!(
            sentence(Some(&control), Some("none"), Some(cloud)),
            "sends none",
            "the cloud takes the level itself in reasoning_effort"
        );
        // Without an address the policy cannot know, and describes its own declared field.
        assert_eq!(sentence(Some(&control), Some("none"), None), "sends none");
    }

    /// The read-out's wording, from the dial itself: what is in force, whether that is a session
    /// override, and never a guessed level where nothing was asked (`#276`).
    #[test]
    fn in_force_names_the_level_and_says_when_the_session_moved_it() {
        let dial = Dial::new(Some("low".into()));
        assert_eq!(dial.in_force(), "low");
        dial.set_session(Some("high".into()));
        assert_eq!(dial.in_force(), "high (this session; config.toml says low)");
        dial.set_session(None);
        assert_eq!(
            dial.in_force(),
            "not sent (this session; config.toml says low)",
            "asking for nothing is a decision, and no field is what it will send"
        );
        dial.clear_session();
        assert_eq!(dial.in_force(), "low");

        // Nothing configured and a route that declares nothing: `not sent`, not a guessed level.
        let bare = Dial::new(None);
        assert_eq!(bare.in_force(), NOT_SENT);
        bare.set_session(Some("high".into()));
        assert_eq!(
            bare.in_force(),
            "high (this session; config.toml sets nothing)"
        );
    }

    /// `#276`: what a fresh install looks like. The file says nothing, the route declares a
    /// default, and the read-out answers with the level the request will carry — saying where it
    /// came from, because `config.toml` does not.
    #[test]
    fn a_policy_that_declares_a_default_resolves_it_and_says_the_file_did_not() {
        let bare = Dial::new(None);
        let report = bare.in_force_report(Some(SHIPPED_DEFAULT));
        assert_eq!(report.label, SHIPPED_DEFAULT);
        assert_eq!(
            report.in_force,
            "medium (this backend's default; config.toml sets nothing)"
        );
        assert!(report.by_default, "the origin is the backend, not the file");
        assert!(!report.session);

        // The file wins over the default, and the wording goes quiet about it.
        let filed = Dial::new(Some("low".into())).in_force_report(Some(SHIPPED_DEFAULT));
        assert_eq!(filed.label, "low");
        assert_eq!(filed.in_force, "low");
        assert!(!filed.by_default);

        // A session override wins over both.
        let dial = Dial::new(None);
        dial.set_session(Some("high".into()));
        let over = dial.in_force_report(Some(SHIPPED_DEFAULT));
        assert_eq!(over.label, "high");
        assert_eq!(
            over.in_force,
            "high (this session; config.toml sets nothing)"
        );
        assert!(!over.by_default);

        // A route that declares no default still sends nothing, and the label says so rather
        // than claiming the level that is not on its wire.
        let undeclared = bare.in_force_report(None);
        assert_eq!(undeclared.label, NOT_SENT);
        assert_eq!(undeclared.in_force, NOT_SENT);
        assert!(!undeclared.by_default);
    }

    /// The two shipped profiles are the reason `medium` is the answer, and the starter file is the
    /// same answer written down. One test, because the alternative is the drift `#245` exists to
    /// prevent: a file that says `medium` over a resolver that says nothing.
    #[test]
    fn the_shipped_profiles_and_the_starter_file_agree_on_the_default() {
        for policy in [Policy::openai(), Policy::custom()] {
            assert_eq!(
                policy.default_effort(),
                Some(SHIPPED_DEFAULT),
                "a shipped profile declares the level the starter file names"
            );
            assert_eq!(
                policy.resolve(None),
                Wire::Set(serde_json::Value::String(SHIPPED_DEFAULT.into())),
                "and an unconfigured request carries it"
            );
        }
        let shipped = crate::config::starter_config().expect("the starter config generates");
        let starter = crate::config::Config::from_toml_str(&shipped).expect("it parses");
        assert_eq!(
            starter.provider.reasoning_effort.as_deref(),
            Some(SHIPPED_DEFAULT),
            "`config init` writes the same level on a live line"
        );
        assert!(
            shipped.contains(&format!("reasoning_effort = \"{SHIPPED_DEFAULT}\"")),
            "and it is on a line a person can read"
        );
    }

    #[test]
    fn an_unset_configuration_means_no_effort_is_asked_for() {
        let dial = Dial::new(None);
        assert_eq!(dial.effort(), None);
        assert_eq!(dial.configured(), None);
        let blank = Dial::new(Some("   ".into()));
        assert_eq!(blank.effort(), None, "blank is absent, not a level");
    }

    fn level_policy(levels: &[&str]) -> Policy {
        Policy {
            field: "reasoning_effort".into(),
            kind: Kind::Level,
            off: Some("none".into()),
            ollama_off: None,
            levels: levels.iter().map(|l| l.to_string()).collect(),
            map: BTreeMap::new(),
            default: None,
        }
    }

    fn set(value: &str) -> Wire {
        Wire::Set(serde_json::Value::String(value.into()))
    }

    #[test]
    fn a_level_the_wire_has_is_sent_verbatim() {
        let p = level_policy(&["low", "medium", "high"]);
        assert_eq!(p.resolve(Some("high")), set("high"));
        assert_eq!(p.resolve(Some("low")), set("low"));
    }

    /// Clamping goes down, never up: asking for a level a backend does not have must not cost more
    /// than asking for one it does. `#2800` — the floor is the one exception, and it is named in
    /// the module doc now: with nothing weaker to clamp to, the weakest rung is the answer.
    #[test]
    fn a_level_it_does_not_have_clamps_to_the_nearest_weaker_one() {
        let three = level_policy(&["low", "medium", "high"]);
        assert_eq!(three.resolve(Some("xhigh")), set("high"));
        assert_eq!(three.resolve(Some("max")), set("high"));
        // Nothing weaker than `low`: the floor is the closest honest answer.
        let floor = level_policy(&["medium", "high"]);
        assert_eq!(floor.resolve(Some("low")), set("medium"));
        // And `minimal` on a wire that starts at `low`.
        assert_eq!(three.resolve(Some("minimal")), set("low"));
    }

    /// `none` is the off switch, not a degradation target — and a wire that cannot be switched off
    /// says so rather than sending a level that would look like it had.
    #[test]
    fn off_is_its_own_answer_and_never_a_clamp_target() {
        let p = level_policy(&["low", "medium", "high"]);
        assert_eq!(p.resolve(Some("none")), set("none"));
        let mut no_off = level_policy(&["low", "high"]);
        no_off.off = None;
        assert_eq!(
            no_off.resolve(Some("none")),
            Wire::Omit(Omitted::NotOnThisWire)
        );
    }

    /// A declared mapping wins over the ladder, which is how a vendor's bespoke naming is
    /// expressed without inventing a rung for it.
    #[test]
    fn a_declared_mapping_is_consulted_before_the_ladder() {
        let mut p = level_policy(&["low", "high", "max"]);
        p.map.insert("medium".into(), "high".into());
        p.map.insert("xhigh".into(), "max".into());
        assert_eq!(
            p.resolve(Some("medium")),
            set("high"),
            "K3-shaped: the middle rung is `high`"
        );
        assert_eq!(p.resolve(Some("xhigh")), set("max"));
        // A mapping that points at the off value is the off switch.
        let mut off_by_map = level_policy(&["low", "high", "max"]);
        off_by_map.map.insert("minimal".into(), "none".into());
        assert_eq!(off_by_map.resolve(Some("minimal")), set("none"));
    }

    /// A bool-valued backend has an on and an off, and nothing else; a graded ask is omitted with a
    /// reason instead of being sent as `true` and reported as "high".
    #[test]
    fn a_bool_backend_sends_on_or_off_and_says_when_it_has_no_levels() {
        let p = Policy {
            field: "chat_template_kwargs.enable_thinking".into(),
            kind: Kind::Bool,
            // `off = false` in a manifest: the switch is a bool, and the manifest says so instead of
            // the code guessing from `kind`.
            off: Some(OffSwitch::Flag(false)),
            ollama_off: None,
            levels: vec!["low".into()],
            map: BTreeMap::new(),
            default: None,
        };
        assert_eq!(
            p.resolve(Some("high")),
            Wire::Set(serde_json::Value::Bool(true))
        );
        assert_eq!(
            p.resolve(Some("none")),
            Wire::Set(serde_json::Value::Bool(false))
        );
        assert_eq!(
            p.describe(Some("high")),
            "sends thinking on",
            "the report says on, not `high`"
        );
    }

    /// A word nobody recognises is not "on". A misspelled `reasoning_effort` on a bool switch used
    /// to enable thinking and report "sends thinking on", where a graded policy omits the same ask
    /// with the word named — turning thinking on by typo is the one failure a person cannot see.
    #[test]
    fn a_bool_backend_omits_a_word_that_is_not_a_level() {
        let p = Policy {
            field: "chat_template_kwargs.enable_thinking".into(),
            kind: Kind::Bool,
            off: Some(OffSwitch::Flag(false)),
            ollama_off: None,
            levels: Vec::new(),
            map: BTreeMap::new(),
            default: None,
        };
        assert_eq!(p.resolve(Some("warp")), Wire::Omit(Omitted::NotOnThisWire));
        assert_eq!(
            p.describe(Some("warp")),
            "not sent: warp is not a level this backend takes"
        );
        // A level it does know still reaches the switch, and a declared mapping is a word it knows.
        assert_eq!(
            p.resolve(Some("high")),
            Wire::Set(serde_json::Value::Bool(true))
        );
        let mut mapped = p;
        mapped.map.insert("turbo".into(), "high".into());
        assert_eq!(
            mapped.resolve(Some("turbo")),
            Wire::Set(serde_json::Value::Bool(true))
        );
    }

    /// `#2467`: `asks_off` only matched a mapped off value when the switch was spelled as text, so
    /// a `map` pointing at `"none"` on a bool switch sent `true` — thinking *on* — and on a body
    /// switch sent the string `"none"` at `field` instead of the fragment.
    #[test]
    fn a_map_target_naming_the_off_switch_selects_it_on_every_shape() {
        let mut bool_policy = Policy {
            field: "chat_template_kwargs.enable_thinking".into(),
            kind: Kind::Bool,
            off: Some(OffSwitch::Flag(false)),
            ollama_off: None,
            levels: vec!["low".into()],
            map: BTreeMap::new(),
            default: None,
        };
        bool_policy.map.insert("minimal".into(), "none".into());
        assert_eq!(
            bool_policy.resolve(Some("minimal")),
            Wire::Set(serde_json::Value::Bool(false)),
            "a mapped `none` turns a bool switch off, not on"
        );

        let mut body_policy = Policy {
            field: "reasoning_effort".into(),
            kind: Kind::Level,
            off: Some(OffSwitch::Body(serde_json::json!({"think": false}))),
            ollama_off: None,
            levels: vec!["low".into(), "high".into()],
            map: BTreeMap::new(),
            default: None,
        };
        body_policy.map.insert("minimal".into(), "off".into());
        assert_eq!(
            body_policy.resolve(Some("minimal")),
            Wire::Body(serde_json::json!({"think": false})),
            "a mapped `off` selects the body fragment"
        );
        // The text switch still answers to its own declared word.
        let mut text_policy = level_policy(&["low", "high"]);
        text_policy.map.insert("minimal".into(), "none".into());
        assert_eq!(text_policy.resolve(Some("minimal")), set("none"));
    }

    /// A backend with an off switch and no graded dial is the measured shape of gemma on llama.cpp:
    /// every level it was sent produced the same number of reasoning tokens.
    #[test]
    fn an_off_only_backend_refuses_an_enabled_ask_by_name() {
        let p = level_policy(&[]);
        assert!(p.has_dial() && !p.has_levels());
        assert_eq!(p.resolve(Some("high")), Wire::Omit(Omitted::NoLevels));
        assert_eq!(p.resolve(Some("none")), set("none"));
        assert!(p.describe(Some("high")).contains("no levels"));
    }

    #[test]
    fn a_model_with_no_policy_gets_no_field_at_all() {
        let p = Policy::default();
        assert!(!p.has_dial());
        assert_eq!(p.resolve(Some("high")), Wire::Omit(Omitted::NoPolicy));
        assert_eq!(
            p.describe(Some("high")),
            "no reasoning control on this backend"
        );
    }

    /// Nothing asked and no declared default: send nothing. A default that is *declared* is sent,
    /// which is how "an unset effort leaves the endpoint's ceiling in charge" is fixed deliberately
    /// rather than by accident.
    #[test]
    fn an_unasked_level_is_omitted_unless_the_manifest_declares_a_default() {
        let mut p = level_policy(&["low", "medium", "high"]);
        assert_eq!(p.resolve(None), Wire::Omit(Omitted::NothingAsked));
        assert_eq!(p.describe(None).split(':').next(), Some("not sent"));
        p.default = Some("medium".into());
        assert_eq!(p.resolve(None), set("medium"));
        assert_eq!(p.describe(None), "sends medium");
    }

    /// A manifest may spell its default the way a person would (`Medium`, or ` none `). The
    /// resolver compares against the lowercased ladder and `map`, so the default must be
    /// normalized too — otherwise a declared default silently reads as not-on-this-wire.
    #[test]
    fn a_declared_default_is_normalized_before_it_is_compared() {
        let mut p = level_policy(&["low", "medium", "high"]);
        p.default = Some("  Medium ".into());
        assert_eq!(p.resolve(None), set("medium"));
        assert_eq!(p.describe(None), "sends medium");

        // Uppercase `None` is the off switch, not a level nobody lists.
        let mut off = level_policy(&["low", "high"]);
        off.default = Some("None".into());
        assert_eq!(off.resolve(None), set("none"));
        assert_eq!(off.describe(None), "sends none");

        // A blank default is no default, so nothing is sent and the sentence says why.
        let mut blank = level_policy(&["low", "medium", "high"]);
        blank.default = Some("   ".into());
        assert_eq!(blank.resolve(None), Wire::Omit(Omitted::NothingAsked));
    }

    /// The field is a dotted path, so a backend that wants a nested object gets one.
    #[test]
    fn a_dotted_field_becomes_a_nested_body_key() {
        let p = Policy {
            field: "chat_template_kwargs.enable_thinking".into(),
            kind: Kind::Bool,
            // `off = false` in a manifest: the switch is a bool, and the manifest says so instead of
            // the code guessing from `kind`.
            off: Some(OffSwitch::Flag(false)),
            ollama_off: None,
            levels: Vec::new(),
            map: BTreeMap::new(),
            default: None,
        };
        assert_eq!(
            p.resolve(Some("none")).body(&p),
            serde_json::json!({"chat_template_kwargs": {"enable_thinking": false}})
        );
        let flat = level_policy(&["high"]);
        assert_eq!(
            flat.resolve(Some("high")).body(&flat),
            serde_json::json!({"reasoning_effort": "high"})
        );
    }

    /// A bespoke level a custom endpoint invented is passed through rather than dropped: the ladder
    /// is Hermes'/Pi's vocabulary, not a closed set every server agrees on.
    #[test]
    fn a_bespoke_level_passes_through_when_the_wire_lists_it() {
        let p = level_policy(&["low", "turbo"]);
        assert_eq!(p.resolve(Some("turbo")), set("turbo"));
        // And one nobody lists is refused with the level named.
        assert_eq!(p.resolve(Some("warp")), Wire::Omit(Omitted::NotOnThisWire));
        assert!(p.describe(Some("warp")).contains("warp"));
    }

    #[test]
    fn the_ladder_is_ordered_and_answers_what_it_accepts() {
        for level in LADDER {
            assert!(is_level(level), "{level}");
        }
        assert!(is_level(" HIGH "), "trimmed and lowercased");
        assert!(!is_level("turbo"));
        assert!(!is_level(""));
    }

    /// `#830`: three facts, and each dial owns exactly one of them. A route's declaration is a fact
    /// about that endpoint, so it survives a `/reasoning` override and a `--global` write; the
    /// override is the session's answer, so it reaches every route of that session.
    #[test]
    fn a_route_keeps_its_own_level_and_one_override_reaches_them_all() {
        let session = Session::new(Some("high".into()));
        let main = session.dial(None);
        let aux = session.dial(Some("off".into()));

        assert_eq!(main.effort().as_deref(), Some("high"), "inherits the file");
        assert_eq!(aux.effort().as_deref(), Some("off"), "its own declaration");

        // `/reasoning low` — one route set, both routes answer.
        aux.set_session(Some("low".into()));
        assert_eq!(main.effort().as_deref(), Some("low"));
        assert!(main.overridden() && aux.overridden());
        assert_eq!(
            main.configured().as_deref(),
            Some("high"),
            "the file still says high for the route that declares nothing"
        );
        assert_eq!(
            aux.configured().as_deref(),
            Some("off"),
            "and off for the route that does"
        );

        // `/reasoning default` — back to each route's own answer, not one for the process.
        main.clear_session();
        assert_eq!(main.effort().as_deref(), Some("high"));
        assert_eq!(aux.effort().as_deref(), Some("off"));

        // `--global medium` — the file's default moves, and the route that declares its own
        // level ignores it. This is the half a single dial could not express.
        session.set_default(Some("medium"));
        assert_eq!(main.effort().as_deref(), Some("medium"));
        assert_eq!(aux.effort().as_deref(), Some("off"));
    }

    /// A dial with no session behind it still reads one level: what every provider built without a
    /// chain and every test writes.
    #[test]
    fn a_dial_built_alone_reads_the_level_it_was_given() {
        let dial = Dial::new(Some("low".into()));
        assert_eq!(dial.effort().as_deref(), Some("low"));
        dial.set_configured(Some("medium"));
        assert_eq!(
            dial.effort().as_deref(),
            Some("medium"),
            "`#604`: a global write is what this dial reads next"
        );
    }
}
