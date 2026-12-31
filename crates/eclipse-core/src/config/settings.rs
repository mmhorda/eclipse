//! The settings catalogue, and the one setter all three surfaces use.
//!
//! M24 exists because every setting was a file edit: `config` could write a starter file, show
//! the result and check the keys nothing reads, but it could not change *one key*, so the answer
//! to "how do I change this" was a document. This module is the missing half.
//!
//! # Where the list of keys comes from
//!
//! Not from a list written by hand. `Config::default()` serialised to TOML *is* the schema: every
//! table and key a struct holds, with the value a build uses when the file says nothing. The
//! loaded config serialised the same way is the effective value. So the catalogue is derived, and
//! a field added later is settable the moment it exists — the same rule [`crate::config::check`]
//! already follows for unknown keys, which is why the setter and the checker cannot disagree
//! about what a key is called.
//!
//! Two shapes are deliberately **not** in the catalogue: a nested table (`provider.route` is a
//! list of routes, `[hooks.<name>]` belongs to its hook) and an array of tables. They are
//! structures, not values; a settings page that offers to "set" one has misunderstood it.
//!
//! # The one hand-written list, and why it is a test
//!
//! A field of type `Option<T>` that is `None` by default is *absent* from the serialised config,
//! so the derivation cannot see it — and `provider.api_key` is exactly that. [`ABSENT_BY_DEFAULT`]
//! declares those keys and their types, and
//! `every_key_that_is_absent_by_default_is_real_and_settable` proves each one by setting it,
//! parsing the result and reading the value back: an entry for a field that does not exist would
//! be refused by the setter's own round-trip check.
//!
//! # Why the setter edits text instead of re-serialising
//!
//! Re-serialising would be simpler and would delete every comment the user wrote. `toml_set_value`
//! replaces one line — or turns a commented `# key = …` into the real thing, or inserts the key
//! under its section header — so ordering, comments and unrelated lines survive exactly. What is
//! written is then **proved**: the edited text is parsed as a [`Config`] and the key is read back
//! to equal what was asked for. A setter that can leave an unloadable config behind is worse than
//! no setter.

use super::{is_secret_key, Config};
use std::fmt;

/// When a changed key takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applies {
    /// The next run reads it. Every key the agent is built from: the provider, the tools, the
    /// context files, the hooks.
    NextRun,
    /// The process that is serving reads it once, at startup: `[web]`, which is the address, the
    /// token and the session lifetime of an `eclipse-web` that is already running, and `[gateway]`,
    /// whose intervals are captured when `eclipse-gateway` starts (`#403`).
    RestartProcess,
}

/// Which sections a running process has already read.
///
/// `[gateway]`'s intervals are captured when `eclipse-gateway` starts, so a change to one is not
/// "next run" — the separate process has to come up again for it to matter (`#403`).
fn applies_to(section: &str) -> Applies {
    match section {
        "web" | "gateway" => Applies::RestartProcess,
        _ => Applies::NextRun,
    }
}

impl Applies {
    pub fn as_str(&self) -> &'static str {
        match self {
            Applies::NextRun => "next run",
            Applies::RestartProcess => "restart the background process",
        }
    }
}

/// The type a key holds, used both to validate what was typed and to say what went wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Str,
    Integer,
    Float,
    Bool,
    List,
    Datetime,
}

impl Kind {
    fn of(value: &toml::Value) -> Kind {
        match value {
            toml::Value::String(_) => Kind::Str,
            toml::Value::Integer(_) => Kind::Integer,
            toml::Value::Float(_) => Kind::Float,
            toml::Value::Boolean(_) => Kind::Bool,
            toml::Value::Array(_) => Kind::List,
            toml::Value::Datetime(_) => Kind::Datetime,
            // A table is not a setting; the catalogue skips them, so this is unreachable in
            // practice and named anyway rather than guessed at.
            toml::Value::Table(_) => Kind::List,
        }
    }
}

impl Kind {
    /// The spelling a surface switches on — `"bool"`, `"integer"` — as opposed to [`Display`],
    /// which is the same thing in a sentence. A control is chosen from this, so it is a closed set
    /// on the wire and cannot be a sentence a page has to pattern-match.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Str => "str",
            Kind::Integer => "integer",
            Kind::Float => "float",
            Kind::Bool => "bool",
            Kind::List => "list",
            Kind::Datetime => "datetime",
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Str => "a string",
            Kind::Integer => "an integer",
            Kind::Float => "a number",
            Kind::Bool => "true or false",
            Kind::List => "a list",
            Kind::Datetime => "a date",
        })
    }
}

/// Whether this is the empty string — the spelling that means "not in use".
fn is_empty_string(value: &toml::Value) -> bool {
    matches!(value, toml::Value::String(s) if s.is_empty())
}

/// One key a person can read and write: `[section] key`, its default and its current value.
#[derive(Debug, Clone, PartialEq)]
pub struct Setting {
    pub section: String,
    pub key: String,
    /// What this build uses when the file does not set it. `None` for a key that is simply absent
    /// until somebody sets it (`provider.api_key`), which is not the same as an empty string.
    pub default: Option<toml::Value>,
    /// What the loaded config holds now. `None` when the key is unset.
    pub value: Option<toml::Value>,
    pub kind: Kind,
    /// A secret: never printed, never rendered to a page, only set.
    pub secret: bool,
    pub applies: Applies,
    /// One line: what this key does. See [`about`].
    pub about: &'static str,
    /// The values it accepts when the set is closed. See [`choices`].
    pub choices: &'static [&'static str],
}

impl Setting {
    /// `provider.model` — the spelling `config set` takes and the surfaces show.
    pub fn path(&self) -> String {
        format!("{}.{}", self.section, self.key)
    }

    /// Whether the loaded value is the default, so a surface can say "not set here".
    pub fn is_default(&self) -> bool {
        self.value == self.default
    }

    /// The value as a person should see it: the TOML rendering, a redaction for a secret, or
    /// `(not set)` for a key the file leaves alone.
    pub fn rendered(&self) -> String {
        if self.secret {
            return "«redacted»".to_string();
        }
        match &self.value {
            Some(value) => render(value),
            None => "(not set)".to_string(),
        }
    }

    /// The default in the same form [`Self::rendered`] uses, when this build has one for the key.
    ///
    /// Not every absent key has a default (an API key has none), which is why it is an `Option`
    /// and why `config keys` prints nothing rather than `(not set)` twice.
    pub fn rendered_default(&self) -> Option<String> {
        if self.secret {
            return None;
        }
        self.default.as_ref().map(render)
    }
}

impl fmt::Display for Setting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} = {}", self.path(), self.rendered())?;
        if self.is_default() {
            write!(f, " (default)")?;
        }
        if self.applies == Applies::RestartProcess {
            write!(f, " [{}]", self.applies.as_str())?;
        }
        Ok(())
    }
}

/// Keys that exist, are read, and serialise to nothing when unset: `(table, key, type)`.
///
/// A field of type `Option<T>` that is `None` by default has no TOML representation, so the
/// derived catalogue cannot see it. This list is the exception, and the test below is what keeps
/// it honest.
pub(crate) const ABSENT_BY_DEFAULT: &[(&str, &str, Kind)] = &[
    // `[provider]`: everything `provider.rs` reads and a default config does not write.
    ("flares", "total_tokens", Kind::Integer),
    ("flares", "routes", Kind::List),
    ("provider", "api_key", Kind::Str),
    ("provider", "api_key_env", Kind::Str),
    ("provider", "name", Kind::Str),
    ("provider", "aux", Kind::Str),
    ("provider", "approver", Kind::Str),
    ("provider", "title", Kind::Str),
    ("provider", "judge", Kind::Str),
    ("provider", "delegate", Kind::Str),
    ("provider", "fallback", Kind::List),
    // `#3238`: the lane count a stock install had no way to state.
    ("provider", "max_parallel", Kind::Integer),
    ("provider", "temperature", Kind::Float),
    ("provider", "max_tokens", Kind::Integer),
    ("provider", "profile", Kind::Str),
    ("provider", "top_p", Kind::Float),
    ("provider", "seed", Kind::Integer),
    ("provider", "stop", Kind::List),
    ("provider", "reasoning_effort", Kind::Str),
    ("provider", "parallel_tool_calls", Kind::Bool),
    ("provider", "tool_choice", Kind::Str),
    ("provider", "vision", Kind::Bool),
    ("agent", "output_schema", Kind::Str),
    ("tools", "workspace_root", Kind::Str),
    ("sessions", "dir", Kind::Str),
    ("attachments", "dir", Kind::Str),
    ("plugins", "dir", Kind::Str),
    ("plugins", "mcp_timeout_secs", Kind::Integer),
    ("web", "auth_token", Kind::Str),
    ("web", "default_profile", Kind::Str),
    ("cli", "color", Kind::Bool),
    ("cli", "markdown", Kind::Bool),
    ("context", "protect_last_tokens", Kind::Integer),
    ("update", "remote", Kind::Str),
    ("update", "releases", Kind::Str),
];

/// Fields that are deliberately *not* settings, each for a reason the catalogue's own rule gives:
/// structures (a table of routes, a map of per-hook options) are not scalar settings; `dotenv` is
/// what the loader *read*, not something a person sets; and the `serde(skip)` fields come from the
/// invocation (`--profile`, `--route`, `--no-mcp`), which their doc comments say outright.
///
/// It sits here, beside the list it complements, but only the completeness test reads it.
#[cfg(test)]
const NOT_SETTINGS: &[&str] = &[
    "provider.route",
    "provider.extra_body",
    "hooks.settings",
    "dotenv",
    "profile",
    "route_pin",
    "no_mcp",
    // `#1703`: `[[lsp.server]]` is an array of tables that ships empty, so the by-value test above
    // cannot tell it from a list of scalars. It is a structure, and the catalogue says so.
    "lsp.server",
    // `#1854`: `[generation.image]` and `[generation.gpu]` are tables *of settings* — the walk
    // descends one level and each scalar inside them is a row. The table itself is the structure
    // this list names, exactly as `provider.route` is.
    "generation.image",
    "generation.gpu",
    "generation.video",
    "generation.music",
];

/// A key that is absent by default but still has an answer this build stands behind.
///
/// `provider.reasoning_effort` is the one: `ProviderConfig::default()` leaves it `None` on purpose
/// (`unset = do not send` is what keeps an undeclared backend from being handed a field it may
/// 400 on), while the two shipped profiles declare `medium` as their default (`#276`). So the key
/// has a default a person can read — the level a fresh install resolves — without the config struct
/// claiming every backend understands it.
fn absent_default(section: &str, key: &str) -> Option<toml::Value> {
    match (section, key) {
        ("provider", "reasoning_effort") => Some(toml::Value::String(
            crate::reasoning::SHIPPED_DEFAULT.into(),
        )),
        _ => None,
    }
}

/// A TOML value as one line: strings quoted and escaped, everything else as TOML writes it.
///
/// `toml`'s own `Display` writes a string that holds a newline as a `"""` block, and a block is not
/// line-parseable — this file's own readers (`place_line`, `toml_value`, `shape_keys`) treat a
/// `[Chorus]` line as a table header. `toml_string` is the one escaped spelling, so every writer
/// goes through it.
fn render(value: &toml::Value) -> String {
    match value {
        toml::Value::String(s) => super::toml_string(s),
        // A list is one line for the same reason, and for its **elements**: `Value`'s `Display`
        // writes an element holding a newline as a `"""` block, which puts a `[Chorus]` inside a
        // list on a line of its own — and every reader here reads that as a table header (`#2261`).
        toml::Value::Array(items) => format!(
            "[{}]",
            items.iter().map(render).collect::<Vec<_>>().join(", ")
        ),
        other => other.to_string(),
    }
}

impl Config {
    /// Every scalar key this build knows, defaults and current values included, sorted by path.
    ///
    /// Nested tables and arrays of tables are skipped: they are structures, not settings (see the
    /// module doc). Arrays of scalars are settings and are included.
    pub fn settings(&self) -> Vec<Setting> {
        let Ok(defaults) = toml::Value::try_from(Config::default()) else {
            return Vec::new();
        };
        let Ok(current) = toml::Value::try_from(self) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (section, table) in defaults.as_table().into_iter().flatten() {
            let loaded = current.get(section).and_then(toml::Value::as_table);
            for (key, default) in table.as_table().into_iter().flatten() {
                if let Some(sub) = default.as_table() {
                    // `#1854`: one level down, deliberately. `[generation.image]` and
                    // `[generation.gpu]` are tables *of settings*, not structures: their scalars
                    // are what a person edits, so they get a row each (`generation.image.model`).
                    // The table itself is what `NOT_SETTINGS` names, and anything two levels down
                    // (a bucket map, a hook's options) stays out.
                    if matches!((section.as_str(), key.as_str()), ("lsp", "server")) {
                        continue;
                    }
                    let loaded_sub = loaded
                        .and_then(|t| t.get(key))
                        .and_then(toml::Value::as_table);
                    for (sub_key, sub_default) in sub {
                        if matches!(sub_default, toml::Value::Table(_)) {
                            continue;
                        }
                        if sub_default
                            .as_array()
                            .is_some_and(|items| items.iter().any(toml::Value::is_table))
                        {
                            continue;
                        }
                        let value = loaded_sub.and_then(|t| t.get(sub_key)).cloned();
                        out.push(Setting {
                            section: format!("{section}.{key}"),
                            key: sub_key.clone(),
                            kind: Kind::of(sub_default),
                            default: Some(sub_default.clone()),
                            value,
                            secret: is_secret_key(sub_key),
                            applies: applies_to(section),
                            about: "",
                            choices: &[],
                        });
                    }
                    continue;
                }
                if matches!(default, toml::Value::Table(_)) {
                    continue;
                }
                if default
                    .as_array()
                    .is_some_and(|items| items.iter().any(toml::Value::is_table))
                {
                    continue;
                }
                // `#1703`: an array of tables that ships **empty** serialises as `[]`, which is
                // indistinguishable from a list of scalars by value alone — so `[[lsp.server]]`
                // walked into the catalogue as a `Kind::List` setting, and the web settings page
                // offered a list input for it. No scalar write can ever set it: `set_in_text`
                // proves the edit through `parse_text`, and `["foo"]` does not deserialise into
                // `Vec<ServerSpec>`. The file's shape is unchanged (the starter still writes the
                // key); only the claim that it is a setting goes away.
                if matches!((section.as_str(), key.as_str()), ("lsp", "server")) {
                    continue;
                }
                let value = loaded.and_then(|t| t.get(key)).cloned();
                out.push(Setting {
                    section: section.clone(),
                    key: key.clone(),
                    kind: Kind::of(default),
                    default: Some(default.clone()),
                    value,
                    secret: is_secret_key(key),
                    applies: applies_to(section),
                    about: "",
                    choices: &[],
                });
            }
        }
        for (section, key, kind) in ABSENT_BY_DEFAULT {
            let value = current
                .get(section)
                .and_then(toml::Value::as_table)
                .and_then(|t| t.get(*key))
                .cloned();
            out.push(Setting {
                section: (*section).to_string(),
                key: (*key).to_string(),
                kind: *kind,
                default: absent_default(section, key),
                value,
                secret: is_secret_key(key),
                applies: applies_to(section),
                about: "",
                choices: &[],
            });
        }
        out.sort_by_key(Setting::path);
        out.dedup_by(|a, b| a.path() == b.path());
        // The words come from the tables above, keyed by the path the row shows: one lookup, so a
        // row cannot be explained by one surface and blank in another.
        for setting in &mut out {
            let path = setting.path();
            setting.about = about(&path);
            setting.choices = choices(&path);
            if let Some(kind) = word_default(&path) {
                setting.kind = kind;
            }
        }
        out
    }

    /// The setting `path` names (`provider.model`), if this build has it.
    ///
    /// A route-scoped path, `provider.route.<name>.<key>`, answers with the route's own value —
    /// the routes are not in the catalogue (a table of routes is a structure), so the row is
    /// built here from the same `[provider]` row the key has, plus the route's two own keys
    /// (`max_parallel`, `group`).
    pub fn setting(&self, path: &str) -> Option<Setting> {
        let path = path.trim();
        if let Some(setting) = self.settings().into_iter().find(|s| s.path() == path) {
            return Some(setting);
        }
        let (name, key) = route_path(path)?;
        let route = self.provider.route.iter().find(|r| r.name == name)?;
        route_setting_row(route, name, key)
    }
}

/// Split `provider.route.<name>.<key>` into the route name and the key, when the path has
/// exactly that shape (a deeper path is not a route key).
pub fn route_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.trim().strip_prefix("provider.route.")?;
    let (name, key) = rest.split_once('.')?;
    if name.is_empty() || key.is_empty() || key.contains('.') {
        return None;
    }
    Some((name, key))
}

/// Keys `validate_route` refuses inside a route — they belong directly under `[provider]`.
/// `name` is the route's id, and an edit does not rename (`route_update`), so it is not settable
/// either.
const PROVIDER_ONLY_ROUTE_KEYS: &[&str] = &[
    "name", "fallback", "aux", "approver", "title", "judge", "delegate", "route",
];

/// The shape of one route key: `max_parallel` and `group` live on the route itself, and every
/// other key answers to the `[provider]` catalogue row of the same name so the two surfaces can
/// never disagree about its type, default or words.
/// `(kind, default, secret, about, choices)` — the five columns a route key shares with its
/// `[provider]` row.
type RouteKeyShape = (
    Kind,
    Option<toml::Value>,
    bool,
    &'static str,
    &'static [&'static str],
);

fn route_key_shape(key: &str) -> Option<RouteKeyShape> {
    if PROVIDER_ONLY_ROUTE_KEYS.contains(&key) {
        return None;
    }
    let schema = Config::default();
    if let Some(row) = schema.setting(&format!("provider.{key}")) {
        return Some((row.kind, row.default, row.secret, row.about, row.choices));
    }
    match key {
        "max_parallel" => Some((
            Kind::Integer,
            None,
            false,
            "How many flares this route may run at once; unset takes the profile's default",
            &[],
        )),
        "group" => Some((
            Kind::Str,
            None,
            false,
            "Routes that share one server share its bound; a group takes its lowest member's `max_parallel`",
            &[],
        )),
        _ => None,
    }
}

/// Every key a route accepts, sorted, for a refusal that says what would have worked.
fn route_key_names() -> Vec<String> {
    let mut names: Vec<String> = Config::default()
        .settings()
        .into_iter()
        .filter(|s| s.section == "provider" && !PROVIDER_ONLY_ROUTE_KEYS.contains(&s.key.as_str()))
        .map(|s| s.key)
        .collect();
    names.push("group".to_string());
    names.push("max_parallel".to_string());
    names.sort();
    names.dedup();
    names
}

/// The catalogue row for `route`'s own value of `key`, shaped exactly like a `[provider]` row.
fn route_setting_row(route: &super::RouteConfig, name: &str, key: &str) -> Option<Setting> {
    let (kind, default, secret, about, choices) = route_key_shape(key)?;
    let table = match toml::Value::try_from(route) {
        Ok(toml::Value::Table(table)) => table,
        _ => return None,
    };
    Some(Setting {
        section: format!("provider.route.{name}"),
        key: key.to_string(),
        kind,
        default,
        value: table.get(key).cloned(),
        secret,
        applies: applies_to("provider"),
        about,
        choices,
    })
}

/// Serialise a route to a TOML table, apply one key edit and read it back as a route.
///
/// The round trip is the proof: a value of the wrong type is refused by the route's own
/// deserialiser, which names the route and the key, and `validate_route` runs in `route_update`
/// before anything is spliced into the file.
fn apply_route_key(
    route: &mut super::RouteConfig,
    key: &str,
    value: Option<&toml::Value>,
) -> std::result::Result<(), String> {
    let mut table = match toml::Value::try_from(&*route) {
        Ok(toml::Value::Table(table)) => table,
        Ok(_) => return Err("the route does not serialise as a table".to_string()),
        Err(e) => return Err(format!("the route could not be read for an edit: {e}")),
    };
    match value {
        Some(value) => {
            table.insert(key.to_string(), value.clone());
        }
        None => {
            table.remove(key);
        }
    }
    let parsed: super::RouteConfig =
        toml::Value::Table(table)
            .try_into()
            .map_err(|e: toml::de::Error| {
                format!(
                    "`{key}` does not fit this route: {}",
                    one_line(&e.to_string())
                )
            })?;
    *route = parsed;
    Ok(())
}

/// Check that `name` is a `[[provider.route]]` entry in `text` and `key` is one it reads.
fn check_route_key(text: &str, name: &str, key: &str) -> std::result::Result<(), String> {
    if name == super::DEFAULT_ROUTE {
        return Err(format!(
            "`{}` is the [provider] table itself, not a [[provider.route]] entry; write `provider.{key}`",
            super::DEFAULT_ROUTE
        ));
    }
    let declared = super::route_names_in_text(text)?;
    let routes: Vec<&String> = declared
        .iter()
        .filter(|n| n.as_str() != super::DEFAULT_ROUTE)
        .collect();
    if !routes.iter().any(|n| n.as_str() == name) {
        return Err(if routes.is_empty() {
            "no `[[provider.route]]` entry exists in this file".to_string()
        } else {
            format!(
                "no `[[provider.route]]` entry named `{name}`; this file declares {}",
                routes
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });
    }
    if route_key_shape(key).is_none() {
        return Err(format!(
            "route `{name}` has no key `{key}`; a route's keys are: {}",
            route_key_names().join(", ")
        ));
    }
    Ok(())
}

/// Set `provider.route.<name>.<key>` in `text`, touching only that route's block.
fn set_route_in_text(
    text: &str,
    name: &str,
    key: &str,
    value: &toml::Value,
) -> std::result::Result<String, String> {
    check_route_key(text, name, key)?;
    let Some((kind, _default, secret, _about, _choices)) = route_key_shape(key) else {
        return Err(format!("route `{name}` has no key `{key}`"));
    };
    let normalised;
    let value = match (&kind, value) {
        (Kind::Float, toml::Value::Integer(n)) => {
            normalised = toml::Value::Float(*n as f64);
            &normalised
        }
        (Kind::List, toml::Value::String(raw)) => {
            normalised = toml::Value::Array(
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| toml::Value::String(s.to_string()))
                    .collect(),
            );
            &normalised
        }
        _ => value,
    };
    let typed = Kind::of(value);
    if typed != kind {
        return Err(format!(
            "route `{name}`: `{key}` holds {} — {} is {}",
            kind,
            render(value),
            typed
        ));
    }
    let mut failure: Option<String> = None;
    let edited = super::route_update(text, name, |route| {
        if let Err(e) = apply_route_key(route, key, Some(value)) {
            failure = Some(e);
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    let edited = edited?;
    let checked = super::parse_text(&edited).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            one_line(&e.to_string())
        )
    })?;
    let after = checked
        .provider
        .route
        .iter()
        .find(|r| r.name == name)
        .and_then(|r| toml::Value::try_from(r).ok())
        .and_then(|v| match v {
            toml::Value::Table(t) => t.get(key).cloned(),
            _ => None,
        });
    let path = format!("provider.route.{name}.{key}");
    match after {
        Some(after) if &after == value => Ok(edited),
        // An empty value is absence (`empty_is_none`), so `key = ""` proves itself by loading
        // as unset — the same arm `set_in_text` keeps.
        None if is_empty_string(value) => Ok(edited),
        // `#2629`: a secret is never printed (`Setting::secret`), and a refused write is no
        // exception — `set_in_text`'s `#2186` arm had no sibling here, so a `${MY_KEY}` value read
        // back resolved and the credential went into the error message.
        Some(_) if secret => Err(format!(
            "the file would read `{path}` back as a different value; nothing was saved"
        )),
        Some(after) => Err(format!(
            "the file would read `{path}` back as {}, not {}; nothing was saved",
            render(&after),
            render(value)
        )),
        None => Err(format!(
            "`{path}` disappeared from the file when it was edited; nothing was saved"
        )),
    }
}

/// Comment one key out of a named route's block.
fn unset_route_in_text(text: &str, name: &str, key: &str) -> std::result::Result<String, String> {
    check_route_key(text, name, key)?;
    let before = super::parse_text(text).map_err(|e| one_line(&e.to_string()))?;
    let Some(before_route) = before
        .provider
        .route
        .iter()
        .find(|r| r.name == name)
        .cloned()
    else {
        return Err(format!("no `[[provider.route]]` entry named `{name}`"));
    };
    let mut expected_table = match toml::Value::try_from(&before_route) {
        Ok(toml::Value::Table(t)) => t,
        _ => return Err("the route does not serialise as a table".to_string()),
    };
    expected_table.remove(key);
    let expected: super::RouteConfig =
        toml::Value::Table(expected_table)
            .try_into()
            .map_err(|e: toml::de::Error| {
                format!(
                    "`{key}` cannot be removed from route `{name}`: {}",
                    one_line(&e.to_string())
                )
            })?;
    let mut failure: Option<String> = None;
    let edited = super::route_update(text, name, |route| {
        if let Err(e) = apply_route_key(route, key, None) {
            failure = Some(e);
        }
    });
    if let Some(e) = failure {
        return Err(e);
    }
    let edited = edited?;
    let checked = super::parse_text(&edited).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            one_line(&e.to_string())
        )
    })?;
    match checked.provider.route.iter().find(|r| r.name == name) {
        Some(after) if *after == expected => Ok(edited),
        Some(_) => Err(format!(
            "the file would still read a different `provider.route.{name}.{key}`; nothing was saved"
        )),
        None => Err(format!(
            "route `{name}` disappeared from the file when it was edited; nothing was saved"
        )),
    }
}

/// Parse one value as a person typed it.
///
/// TOML first — so `3`, `true`, `["a", "b"]` and `0.5` mean what they look like — and a bare word
/// that is not valid TOML is a **string**, so `config set provider.model gemma-4-12b` does what it
/// says instead of failing on a missing quote. That is the one ambiguity here, and it is settled
/// in the direction a person typing a value expects.
pub fn parse_value(raw: &str) -> toml::Value {
    let raw = raw.trim();
    if let Ok(value) = format!("v = {raw}").parse::<toml::Value>() {
        if let Some(inner) = value.get("v") {
            return inner.clone();
        }
    }
    toml::Value::String(raw.to_string())
}

/// Set `path` to `value` in this config text, returning the new text.
///
/// Refuses, with a reason, when the key is not one this build reads, when the value has the wrong
/// type for it, or when the edited text does not load back with that value. Nothing is written to
/// disk here: the caller decides where the text goes, which is what lets the same function serve
/// the CLI, the dashboard and the interface.
pub fn set_in_text(
    text: &str,
    path: &str,
    value: &toml::Value,
) -> std::result::Result<String, String> {
    if let Some((name, key)) = route_path(path) {
        return set_route_in_text(text, name, key, value);
    }
    let schema = Config::default();
    let Some(setting) = schema.setting(path) else {
        return Err(unknown_setting(&schema, path));
    };
    // `#545`: three spellings the catalogue documents and this function used to refuse, because it
    // compared the typed value against the type of the *stored* one. A whole number for a float key
    // is the same number (`context.compact_at 0` turns compaction off); `0` and `-1` for a turn
    // budget are how a person writes "no limit", which the file spells `unlimited`; and a list key
    // typed as `a,b` is a list. Normalise to the spelling the file will hold before the kind check
    // and before the readback, so both compare like with like.
    let normalised;
    // `#1989`: the turn budget accepts a handful of words for "no cap" (`none`, `inf`, `∞`, …), but
    // the file has exactly one spelling of it. Left as typed, the read-back compares `"inf"` against
    // the `"unlimited"` the loader resolves and refuses a value it had already accepted.
    let unlimited = word_default(&setting.path()).is_some() && is_unlimited(value);
    let value = match (&setting.kind, value) {
        (Kind::Float, toml::Value::Integer(n)) => {
            normalised = toml::Value::Float(*n as f64);
            &normalised
        }
        _ if unlimited => {
            normalised = toml::Value::String("unlimited".to_string());
            &normalised
        }
        (_, toml::Value::Integer(n)) if *n <= 0 && word_default(&setting.path()).is_some() => {
            normalised = toml::Value::String("unlimited".to_string());
            &normalised
        }
        (Kind::List, toml::Value::String(raw)) => {
            normalised = toml::Value::Array(
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| toml::Value::String(s.to_string()))
                    .collect(),
            );
            &normalised
        }
        // `agent.prompt_blocks` is `auto`, `off` or a list, so its catalogue value is a word and a
        // list never matched it: `a,b` was written as a string the loader then refused.
        (_, toml::Value::String(raw)) if takes_a_list(&setting.path()) && raw.contains(',') => {
            normalised = toml::Value::Array(
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| toml::Value::String(s.to_string()))
                    .collect(),
            );
            &normalised
        }
        _ => value,
    };
    let typed = Kind::of(value);
    // A number-spelled-as-a-word key takes either spelling: `40` and `unlimited` are the two things
    // a person types for a turn budget, and neither is a mistake.
    if typed != setting.kind
        && !(setting.kind == Kind::Integer && is_unlimited(value))
        && !(takes_a_list(&setting.path()) && typed == Kind::List)
    {
        return Err(format!(
            "`{}` holds {} — {} is {}",
            setting.path(),
            setting.kind,
            render(value),
            typed
        ));
    }
    let edited = super::toml_set_value(text, &setting.section, &setting.key, &render(value));
    let checked = super::parse_text(&edited).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            one_line(&e.to_string())
        )
    })?;
    // The loader's own checks are the proof: `parse_text` runs every one of them (`#2040`), so
    // this function needs no arms of its own. The refusals it produces still read "that would not
    // load, so nothing was saved", because that is what happened — nothing was.
    match checked.setting(&setting.path()) {
        Some(after) if after.value.as_ref() == Some(value) => Ok(edited),
        // An empty value *is* absence (`empty_is_none`, `Dotenv::load`), so `key = ""` proves itself
        // by loading as "not set". Without this arm every key whose shipped spelling is `""` could
        // not be written at all — `config set … ""` and a migration adding `aux = ""` both fail on
        // their own correct output.
        Some(after) if is_empty_string(value) && after.value.is_none() => Ok(edited),
        // `#2186`: a secret is never printed (`Setting::secret`), and a refused write is no
        // exception. A `${VAR}` value reads back resolved, so this arm is reachable for exactly the
        // keys whose text is a credential — the message names the key and says nothing else.
        Some(_) if setting.secret => Err(format!(
            "the file would read `{}` back as a different value; nothing was saved",
            setting.path()
        )),
        Some(after) => Err(format!(
            "the file would read `{}` back as {}, not {}; nothing was saved",
            setting.path(),
            after.rendered(),
            render(value)
        )),
        None => Err(format!(
            "`{}` disappeared from the file when it was edited; nothing was saved",
            setting.path()
        )),
    }
}

/// Set a list-valued key from `items` — `plugins.enabled = ["a", "b"]`.
///
/// The same proof as [`set_in_text`], and the reason it exists as its own function: a caller that
/// has `Vec<String>` should not have to build a `toml::Value` to say so, and the CLI does not
/// otherwise depend on the `toml` crate.
pub fn set_list_in_text(
    text: &str,
    path: &str,
    items: &[String],
) -> std::result::Result<String, String> {
    let value = toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect());
    set_in_text(text, path, &value)
}

/// One line per key: what it does, in words a person choosing it can use.
///
/// It lives here rather than in a doc comment because a doc comment is not a value at runtime, and
/// the window, `/settings` in the composer and `eclipse config keys` all have to say the same thing
/// (the rule the palette and the command table follow). A test asserts every key in
/// [`Config::settings`] has one, so a new key cannot ship unexplained.
pub fn about(path: &str) -> &'static str {
    const ABOUT: &[(&str, &str)] = &[
        // [agent]
        ("agent.context_file_max_chars", "Truncate one context file past this many characters, keeping its head and tail; 0 = no per-file cap"),
        ("agent.context_files_budget_chars", "Total character ceiling across all context files; whole files drop past it, broadest first (0 = no cap)"),
        ("agent.max_consecutive_malformed_tool_calls", "Stop the run after this many consecutive unusable tool calls (unknown tool or invalid JSON); 0 = off"),
        ("agent.max_identical_tool_calls", "Warn after this many repeats of one call — in a row, in laps of a cycle, or on one command in a turn — and stop the run at twice this; 0 = off"),
        ("agent.max_iterations", "Max model-and-tool round trips per turn; `0`, `-1`, absent or `unlimited` (default) = no cap"),
        ("agent.output_schema", "JSON Schema path or inline JSON every `eclipse run` reply must satisfy; ignored interactively, empty = none"),
        ("agent.system_prompt", "The standing instructions every run starts with, added to the built-in prompt rather than replacing it"),
        ("agent.trace_content", "Record full prompts, tool arguments and results in trace spans (off by default; may log sensitive data)"),
        ("agent.verify_gate", "After a run writes files: `off`, `warn` (state the recipe's outcome) or `block` (a failing phase goes back to the model, twice)"),
        ("agent.turn_timeout_secs", "Wall-clock ceiling for one turn in seconds (a model reply plus the tool calls it leads to); 0 = no bound"),
        (
            "agent.prompt_blocks",
            "Standing prompt blocks after system_prompt: `auto` (per model family), a list of names, or `off`",
        ),
        // [cli]
        (
            "cli.approval",
            "What an `ask` policy does: `ask` prompts, `auto` never does, `smart` asks a cheap model first and escalates when it is unsure",
        ),
        (
            "cli.approval_timeout_secs",
            "How long a card waits for a person before the refusal is a rule's, in seconds; 0 waits forever",
        ),
        ("cli.clear_on_exit", "What an interactive exit does to the screen: `screen`, `all` or `off`"),
        ("cli.color", "Colour on a terminal; unset means decide from the stream, and from `NO_COLOR`"),
        ("cli.history_size", "How many commands the REPL remembers for arrow-up"),
        ("cli.markdown", "Markdown in replies; unset means on when colour is on"),
        ("cli.mcp_startup", "What `eclipse` prints while MCP servers start: `lines`, `summary` or `off`; a failure is always named"),
        ("cli.reasoning_display", "How reasoning is drawn in the terminal: `folded` (default) is one summary row with its count, `full` every block, `hidden` none; `/reasoning` overrides it"),
        ("cli.tool_display", "How tool calls are drawn in the terminal and the REPL: `folded` (default) is the phrase row, `full` adds the command block and the arguments, `hidden` no row"),
        // [context]
        ("context.cache_window_secs", "Seconds the server's prefix cache is assumed to live before a compaction stops deferring to it; 0 = gate off"),
        ("context.compact_at", "0–1 share of the window (`context.window_tokens`, else server-advertised) that triggers compaction; 0 = off; `provider.context_budget_tokens` overrides"),
        ("context.handoff_chars", "Hard cap, in characters, on the compiled handoff replacing dropped turns (minimum 200; refused below)"),
        ("context.judge", "Spend one bounded model call (via `provider.judge`/`aux`) to summarize why dropped turns went as they did; false = deterministic only"),
        ("context.judge_timeout_secs", "Timeout in seconds for judge calls (compaction, `/goal`, `/loop --until`); 0 is read as 1"),
        ("context.max_messages", "Ceiling on the number of messages one request may carry; over it the history is planned down to it too; 0 = off"),
        ("context.protect_last_n", "Turns kept verbatim at the tail; 0 is read as 1"),
        ("context.protect_last_tokens", "Tokens the verbatim tail may spend; unset = a quarter of the window, 0 = no budget (a turn count bounds it)"),
        ("context.picture_tokens", "Estimated tokens one picture costs; 0 = the price learned per endpoint|model, else the flat 900"),
        ("context.prune", "Shorten old tool results before the planner compiles the middle away: no handoff, no prefix rewrite, every stub names a spill file; false = off"),
        ("context.window_tokens", "Model window in tokens for `compact_at` (skips endpoint probe when set); 0 = use advertised window or none; `provider.context_budget_tokens` overrides"),
        // [gateway]
        ("gateway.api_session_ttl_hours", "Hours to keep sessions created by `POST /v1/chat/completions` before sweeping; 0 = keep forever"),
        ("gateway.check_interval_hours", "Hours between gateway update checks (log-only, never auto-upgrades); 0 = off"),
        ("gateway.telegram_poll_timeout_secs", "Long-poll timeout in seconds for the Telegram bot adapter's `getUpdates` calls (clamped to 1–50; hard HTTP ceiling is 10 s higher)"),
        ("gateway.tool_display", "How tool calls are drawn in a chat lane's progress block: `folded` (default), `full` (plus clipped arguments), `hidden` (no call rows)"),
        ("gateway.progress_display", "How much of a chat lane's progress block is drawn: `full` (default: everything), `quiet` (call rows only), `off` (no block at all; the answer alone)"),
        // [hooks]
        // An unlisted hook does not run at all (`hooks.rs`: it is drawn as "(off)"), which is the
        // opposite of what this sentence used to say — an operator who wrote
        // `order = ["recall-sessions"]` from it silently turned `redact-secrets` off (#537).
        ("hooks.order", "The hooks that run, and in what order, by name; one that is not listed does not run, and `[]` runs none"),
        // [plugins]
        ("plugins.dir", "Root of the shared plugin directory (default `<config_dir>/plugins`)"),
        ("plugins.enabled", "Allowlist of plugins to load by directory name; unlisted plugins only supply wire profiles, `[]` loads none"),
        (
            "plugins.trust",
            "The plugin tools whose manifest may grant itself `allow` or `override`, as \
             `plugin:tool` or `plugin`; the rest ask",
        ),
        ("plugins.mcp_timeout_secs", "Default timeout in seconds per MCP call when `[[mcp]]` sets none (clamped to 1–600; unset = plugin default)"),
        // [provider]
        ("provider.api_key", "A key written into the file; prefer `api_key_env` or `ECLIPSE_API_KEY`, which keep it out of it"),
        ("provider.api_key_env", "Env var name holding the API key (beats literal `api_key`; `ECLIPSE_API_KEY` beats it); empty = unset"),
        ("provider.aux", "Housekeeping route (summaries, fallback for `approver`/`title`/`judge`); unset falls back to the run's route; unknown name refused at load"),
        ("provider.approver", "Route for smart-approval verdicts; unset falls back to `aux`, then the run's route; unknown name refused at load"),
        ("provider.title", "Route that rewrites session titles once; unset falls back to `aux`, then the run's route; unknown name refused at load"),
        ("provider.judge", "Route for judgements (compaction, `/goal`, `/loop --until`); unset falls back to `aux`, then the run's route; unknown name refused at load"),
        // [memory] (`#802`)
        ("memory.backend", "Where the agent's durable knowledge goes: `file` is MEMORY.md, `hindsight` is a bank on this LAN searched with `memory recall`"),
        ("memory.bank", "Hindsight bank id (URL path segment: letters, digits, `-`, `_`); required when `backend = \"hindsight\"`, empty = none"),
        ("memory.bank_url", "Hindsight server base URL (scheme, host, port only — no base path or query); required when `backend = \"hindsight\"`"),
        ("memory.bank_budget_tokens", "Max tokens one `memory recall` returns (minimum 64); excess is cut with a note"),
        ("memory.bank_allow_cloud", "Allow a bank URL that is not on this machine or this LAN — retaining a transcript off the box is the largest egress it makes"),
        ("memory.bank_retain", "Retain finished runs to the bank: `off` sends nothing, `settled` retains once (refused at load unless `backend = \"hindsight\"`)"),
        ("memory.bank_retain_async", "Hand a settled retain over and walk away (`true`, the default) or wait for the bank to extract it (`false`)"),
        ("memory.bank_timeout_secs", "Timeout in seconds per bank call (minimum 1; 0 refused; `reflect` always gets at least 120 s)"),
        ("memory.bank_recall", "Open every turn with what the bank ranks for the previous message; recalled in the background, so no answer waits (off = searched only when the model asks)"),
        ("memory.bank_recall_tokens", "Max tokens one per-turn recall puts in the prompt (minimum 64); its own number, not `bank_budget_tokens`"),
        ("memory.bank_recall_indicator", "Draw `🧠 recalled N memories` when a turn opened with a recall; the facts arrive either way"),
        ("provider.base_url", "Base URL of an OpenAI-compatible API, up to the `/v1`"),
        ("provider.context_budget_tokens", "Hard compaction rail in estimated tokens (chars / 4); beats `context.compact_at` and `window_tokens`; 0 = off (use `compact_at` instead)"),
        ("provider.window_tokens", "This route's model window in tokens (skips the endpoint probe for this route only); 0 = ask the endpoint for the model that answers"),
        ("provider.delegate", "Route for `delegate` child agents unless the call names one; unset falls back to the run's route; unknown name refused at load"),
        ("provider.fallback", "Ordered route chain on transient failures; unset = `default` alone; empty or unknown route refused at load; unlisted routes need `--route`"),
        ("provider.max_parallel", "How many flares this route may run at once; unset takes the profile's declared capacity (`openai` 4, `ollama-cloud` 3, `custom` 1, and 1 for any local address)"),
        ("provider.max_retries", "Extra attempts after a request fails with 408, 429 or 5xx, or could not be sent (0 = never)"),
        ("provider.max_tokens", "Max tokens per reply; unset = do not send a cap (server default)"),
        ("provider.model", "The model every request asks for"),
        ("provider.name", "What this route is called on screen; the id stays `default`, so `--route default` keeps working and this is a second spelling that also resolves"),
        ("provider.parallel_tool_calls", "Ask for several tool calls in one reply; unset = do not send"),
        ("provider.profile", "Wire profile: `openai` (unset default), `custom` (for local servers; `llamacpp` is an old alias), `ollama-cloud`, or a plugin-declared one"),
        ("provider.reasoning_effort", "How much the model thinks, on backends that have the knob (`low`, `medium`, `high` …), or `omit` to put no reasoning field on the wire at all"),
        ("provider.retry_after_send", "Retry failures after send (dropped stream or timeout); false by default because billed calls may charge twice"),
        ("provider.retry_base_delay_ms", "Initial retry backoff in milliseconds; each further attempt doubles it"),
        ("provider.soft_trip_after", "Consecutive transient failures (429/5xx/transport, a cut stream) that bench a route; a negative value never benches one"),
        ("provider.cooldown_secs", "Seconds a tripped route is benched for, replacing the 60/300/1800 s ladder; 0 keeps the ladder"),
        ("provider.seed", "Integer seed for reproducible sampling where supported; unset = do not send"),
        ("provider.stop", "Up to four stop sequences where generation halts; unset = do not send"),
        ("provider.stream", "Ask for a token-by-token (SSE) reply"),
        ("provider.temperature", "Sampling temperature, unset leaves whatever the server defaults to"),
        ("provider.timeout_secs", "Timeout in seconds for one provider request, from connect to last byte"),
        ("provider.tool_choice", "Tool selection mode: `auto`, `none`, `required`, or one tool name; unset = profile default"),
        ("provider.tool_images", "Where a tool's picture goes: `followup` (a user message after the call, the default) or `native` (inside the tool message)"),
        ("provider.top_p", "Nucleus sampling (0–1 probability share); unset = do not send (server default)"),
        ("provider.vision", "Whether this route's model sees images; unset = inherit wire profile"),
        // [attachments]
        (
            "attachments.dir",
            "Where attached files are stored: a relative path is under the workspace, and the default is `<workspace>/attachments`"
        ),
        (
            "attachments.max_total_bytes",
            "Ceiling for every picture kept on disk, in bytes; the oldest are pruned when an attach would exceed it, and only then is an attach refused (0 = no ceiling)"
        ),
        // [checkpoints]
        (
            "checkpoints.enabled",
            "Snapshot the working directory before the agent edits a file, so the edit can be undone; the model is never told this exists"
        ),
        (
            "checkpoints.max_snapshots",
            "Snapshots kept per project; oldest are dropped past this (0 is read as 1)"
        ),
        (
            "checkpoints.max_total_size_mb",
            "Ceiling for the whole snapshot store, in MiB; oldest snapshots drop first (0 = no ceiling)"
        ),
        (
            "checkpoints.max_file_size_mb",
            "Skip single files larger than this in MiB when taking a snapshot; 0 = no per-file cap"
        ),
        (
            "checkpoints.retention_days",
            "Drop snapshots older than this many days; 0 keeps them until the caps push them out"
        ),
        (
            "checkpoints.min_interval_hours",
            "Minimum hours between store-wide sweeps (0 = sweep every snapshot); per-project cap runs every time"
        ),
        // [search]
        ("search.url", "Base URL of the SearXNG `web_search` asks; empty means there is no search tool"),
        ("search.results", "How many results `web_search` asks for when the model does not say"),
        ("search.categories", "SearXNG categories to search, e.g. `[\"general\"]`; empty uses the instance's default"),
        ("search.safesearch", "Safesearch: 0 off, 1 moderate, 2 strict"),
        ("search.time_range", "Restrict results to `day`, `week`, `month` or `year`; empty = any time"),
        ("search.timeout_secs", "Timeout in seconds for one `web_search` request; error names `[search] url` when it fires"),
        // [browser]
        ("browser.url", "DevTools endpoint of the browser the five `browser_*` tools drive, e.g. `http://localhost:9222`; empty means there are none"),
        ("browser.token", "Bearer token sent to that endpoint (prefer `ECLIPSE_BROWSER_TOKEN` in `.env`); empty sends no `Authorization` header"),
        ("browser.timeout_secs", "Seconds one browser command, handshake or page load may take before it gives up and names the address"),
        ("browser.allow_local", "Whether `browser_navigate` may reach private, loopback and `localhost` addresses (`true`) or only the public web, vetted like `fetch` (`false`)"),
        // [sessions]
        ("sessions.auto_prune", "Apply retention limits on CLI startup (skips if >10 sessions would go; web never prunes)"),
        ("sessions.autotitle", "Name sessions: a name derived from the opening message, plus at most one small-model call"),
        ("sessions.dir", "Where sessions are stored; defaults to `<state_dir>/sessions`"),
        ("sessions.lock_wait_secs", "Seconds to wait for another process to release the same session lock; 0 = fail immediately"),
        ("sessions.retention_keep_count", "Default for `sessions prune --keep-count`: keep only the newest N; 0 = disabled"),
        ("sessions.retention_keep_days", "Default for `sessions prune --keep-days`: delete sessions idle past this many days; 0 = off"),
        // [skills]
        ("skills.index_budget_chars", "Character ceiling for the skill index in the system prompt; excess skills drop (0 = no cap)"),
        ("skills.dirs", "Extra directories searched for skills, after the workspace's and before any plugin's; `~` is the home directory"),
        // [vision]
        ("vision.mode", "A picture goes to the turn's model (`native`), to a route that describes it (`text`), or wherever the model's declared vision allows (`auto`)"),
        ("vision.route", "Route that describes images (`text` mode and `auto` fallback); empty = none; unknown name refused at load"),
        ("vision.allow_cloud", "Allow sending images to a non-local description route (false by default; refuses off-box routes)"),
        // [audio]
        ("audio.transcribe", "Route for speech-to-text (`/audio/transcriptions`); empty = off; unknown route refused at load"),
        ("audio.speak", "Route for text-to-speech (`/audio/speech`); empty = off; unknown route refused at load"),
        ("audio.allow_cloud", "Let audio leave this machine to a route that is not local; off by default"),
        ("audio.max_seconds", "Max duration in seconds of one audio file accepted for transcription (minimum 1; 0 refused)"),
        // [generation]
        (
            "generation.comfyui",
            "Route whose base_url is the ComfyUI root (not an OpenAI /v1 base); empty = no generation, unknown route refused at load",
        ),
        ("generation.allow_cloud", "Let a render leave this machine to a route that is not local; off by default"),
        ("generation.max_bytes", "Byte ceiling on one generated artifact, host copy and download alike; 0 is refused while the route is set"),
        ("generation.template_dir", "Directory holding the workflow templates (<lane>/<model>.json); empty = <config dir>/generation-templates"),
        ("generation.output_dir", "Host path of ComfyUI's output directory when it is a bind mount; empty = always fetch through /view"),
        ("generation.image.model", "Template stem under <template_dir>/image that defines the graph; a new model is a new file"),
        ("generation.image.steps", "Sampler steps handed to the template's sampler node"),
        ("generation.image.cfg_scale", "Classifier-free guidance scale handed to the template's sampler node"),
        ("generation.image.sampler", "Sampler name, passed to ComfyUI as-is; must be one the server offers"),
        ("generation.image.scheduler", "Scheduler name, passed to ComfyUI as-is; must be one the server offers"),
        ("generation.image.upscale", "Run the template's upscale tail; false ships the native bucket"),
        ("generation.image.upscale_model", "Upscale model file, resolved by ComfyUI itself"),
        ("generation.image.unet", "Diffusion model file, by name"),
        ("generation.image.clip", "Text encoder file, by name"),
        ("generation.image.vae", "VAE file, by name"),
        ("generation.gpu.pre_render", "argv run before a render, without a shell; empty = no eviction, so a shared card is never freed"),
        ("generation.gpu.post_render", "argv run after a render, without a shell; a failure warns but never loses the render"),
        ("generation.gpu.timeout_secs", "Deadline for one hook command in seconds; the hook's process group is killed after it (0 refused)"),
        ("generation.video.enabled", "Register `generate_video`. Off by default: a clip can hold the render cards for the better part of an hour"),
        ("generation.video.model", "Template stem under <template_dir>/video/ for a plain T2V clip; `-i2v` and `-firstlast` variants are picked by the arguments"),
        ("generation.video.duration", "Clip length in seconds, 1..15 — the model's own range; a longer piece is several clips"),
        ("generation.video.fps", "Frames per second of the delivered clip"),
        ("generation.video.width", "Final width; the two-pass template samples at half of it and reconstructs the rest"),
        ("generation.video.height", "Final height; the two-pass template samples at half of it"),
        ("generation.video.timeout_secs", "Deadline for one clip in seconds; the measured worst case on this box is 5400, not the image lane's 900"),
        ("generation.video.unet_fl2v", "Diffusion model for plain T2V / I2V / first+last (the fl2va checkpoint), by name"),
        ("generation.video.unet_ref2v", "Diffusion model for reference-to-video (the ref2va checkpoint), by name"),
        ("generation.video.clip", "Text encoder for the video lane, by name"),
        ("generation.video.vae_video", "Video VAE, by name"),
        ("generation.video.vae_audio", "Audio VAE: H3 is joint audio+video, so both decoders must be declared"),
        ("generation.music.enabled", "Register `generate_music`. Off by default: a song is 5-15 minutes of a shared render card"),
        ("generation.music.model", "Template stem under <template_dir>/music/; a new music model is a new file plus this key"),
        ("generation.music.bpm", "Advisory tempo written into the style tags, 30..300; the model drifts a few BPM up regardless"),
        ("generation.music.key", "Musical key written into the style tags: `E major`, `C# minor`"),
        ("generation.music.language", "Lyrics language code, rendered as the first style tag (YuE 2 has no language input)"),
        ("generation.music.duration_cap_s", "Ceiling on one song's length in seconds, at most 300; a CAP, so a song may finish earlier"),
        ("generation.music.steps", "Sampler steps, 4..64; the measured-good value for this checkpoint is 32"),
        ("generation.music.sampler", "Sampler name, passed to ComfyUI as-is; must be one the server offers"),
        ("generation.music.scheduler", "Scheduler name, passed to ComfyUI as-is; must be one the server offers"),
        ("generation.music.quality", "Quality for the mp3/opus savers (V0/128k/320k, 64k..320k); FLAC ignores it"),
        ("generation.music.format", "Which saver the template uses: flac, mp3 or opus"),
        ("generation.music.checkpoint", "The template's checkpoint slot: the YuE 2 weights file, by name"),
        ("generation.music.default_tags", "Style tags used when a call gives no styling of its own (language first, then genre, vocal, tempo)"),
        ("generation.music.default_lyrics", "Lyrics used when a call passes none; section tags like [Verse 1] / [Chorus]"),
        ("generation.music.timeout_secs", "Deadline for one song in seconds; the measured worst case is 3600"),
        // [flares]
        ("flares.count", "Default number of jobs for `flares run -n`; a local run starts from it (default 3)"),
        ("flares.max_concurrent", "Max flares in flight per run regardless of route capacity (0 is read as 1)"),
        ("flares.max_iterations", "Default turn cap per flare when the job sets none (0 is read as 1)"),
        ("flares.total_iterations", "Total turn budget across all flares in a run (0 is read as 1; not raised to `max_iterations`)"),
        ("flares.total_tokens", "Optional spend cap for the whole run, in tokens; unset = the budgets are the ceiling"),
        ("flares.routes", "Ordered routes a flare fan-out may use; unset or empty = every declared route; duplicate or unknown name refused at load"),
        // [tools]
        ("tools.compose", "Tools one `execute_code` execution may call under its single approval card (`[]` = none); durable-state names are dropped with a sentence"),
        ("tools.concurrency", "Max tool calls from one turn run concurrently (0 is read as 1; 1 = serial)"),
        ("tools.deferred", "Name/source globs (`*`, `plugin:mcp:*`) hidden from schemas until found via `tool_search`; `[]` = none"),
        ("tools.delegate", "Policy (`allow`/`ask`/`deny`) to spawn a child agent; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.diagnostics", "Policy (`allow`/`ask`/`deny`) for `diagnostics`: the project's own build command, reported for files this run wrote; `deny` stops the run-end check too"),
        ("tools.disabled", "Tool names removed completely (beats policy and plugin overrides; `[]` = none)"),
        ("tools.execute_code", "Policy (`allow`/`ask`/`deny`) to run temp code bridged to tools; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.fetch", "Policy (`allow`/`ask`/`deny`) to fetch a URL over HTTP; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.fetch_html", "`text` renders HTML responses as plain text; `raw` returns the source"),
        ("tools.fetch_timeout_secs", "Timeout in seconds for one `fetch` HTTP request"),
        ("tools.format", "Whether `write_file` and `patch` format what they wrote: `auto` runs the project's own formatter, `off` never formats"),
        ("tools.max_output_bytes", "Tool output is cut to this many bytes before the model sees it"),
        ("tools.memory", "Policy (`allow`/`ask`/`deny`) for saving durable facts; `ask` prompts in CLI/web on tainted writes only, refuses unattended"),
        ("tools.patch", "Policy (`allow`/`ask`/`deny`) for targeted edits to existing files; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.read_file", "Policy (`allow`/`ask`/`deny`) to read workspace files; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.rewrite_guard_bytes", "Size in bytes above which `write_file` needs `force` to overwrite an existing file; 0 = off"),
        ("tools.script", "Policy (`allow`/`ask`/`deny`) to run scripts from the scripts dir (`list` skips `ask`); `ask` prompts in CLI/web, refuses unattended"),
        ("tools.script_allow", "Script names (as a caller types them, e.g. `backup/run.sh`) that run without asking; `[tools] script` stays the rule for every other one"),
        ("tools.always_allow", "Durable grants an `Always` answer records: a tool name, or `shell:<program>` — never a bare `shell`, never `script`/`execute_code`"),
        ("tools.search", "Policy (`allow`/`ask`/`deny`) to query SearXNG (`web_search`); `ask` prompts in CLI/web and refuses unattended"),
        ("tools.browser", "Policy (`allow`/`ask`/`deny`) for all five browser tools; one key because driving a browser is one capability"),
        ("tools.search_files", "Policy (`allow`/`ask`/`deny`) to walk and search workspace files; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.shell", "Policy (`allow`/`ask`/`deny`) to run host commands; `ask` prompts in CLI/web per `shell_ask` and refuses unattended"),
        ("tools.shell_allowlist", "Programs `shell` may exec directly (no shell/pipes; arguments unrestrained, so an interpreter or launcher is refused at load); `[]` = off"),        ("tools.shell_ask", "Which `shell` commands prompt under `ask`: `dangerous` (destructive only) or `always` (every command)"),
        ("tools.shell_isolate", "Sandbox for `shell`: `off`, `process` (private PIDs) or `fs` (read-only root); non-`off` requires `bwrap` and refuses without it"),
        ("tools.shell_isolate_hide", "Paths replaced by an empty directory in `fs` mode, so nothing in them can be read"),
        ("tools.shell_isolate_network", "Whether `fs` isolation keeps the network"),
        ("tools.shell_isolate_writable", "Extra paths bound read-write in `fs` mode, beyond the workspace and the scripts directory"),
        ("tools.shell_memory_max_mb", "Memory ceiling (`memory.max`) per `shell` call under cgroups v2, in MiB (16–1048576)"),
        ("tools.shell_pids_max", "Process and thread ceiling (`pids.max`) per `shell` call under cgroups v2 (4–1048576)"),
        ("tools.shell_timeout_secs", "Ceiling in seconds for one `shell`, `script`, or `execute_code` call; a per-call `timeout` may shorten it, never lengthen it"),
        ("tools.tool_call", "Policy (`allow`/`ask`/`deny`) to invoke a deferred tool (target's policy still applies); `ask` prompts in CLI/web, refuses unattended"),
        ("tools.tool_describe", "Policy (`allow`/`ask`/`deny`) to fetch a deferred tool's full schema; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.tool_search", "Policy (`allow`/`ask`/`deny`) to search deferred tools by keyword; `ask` prompts in CLI/web and refuses unattended"),
        ("tools.workspace_root", "Directory file tools are confined to; unset = current working directory"),
        ("tools.write_file", "Policy (`allow`/`ask`/`deny`) to create or overwrite workspace files; `ask` prompts in CLI/web and refuses unattended"),
        // [lsp] (`#1621`): a language server's opinion of an edit, off by default.
        ("lsp.broken_retry_seconds", "Seconds before a server that failed to start is tried again; 0 = never in this session"),
        ("lsp.enabled", "Run a language server at all; `false` spawns no process, starts no task, and a write never waits on one"),
        ("lsp.idle_reap_seconds", "Seconds a client with no traffic stays running before it is shut down (floor 30)"),
        ("lsp.install_strategy", "How a missing server could be obtained: `none`, and nothing is ever installed"),
        ("lsp.max_baselines", "How many files' pre-write baselines are kept, so an error already in a file is not reported as this edit's"),
        ("lsp.server", "`[[lsp.server]]` entries: `name`, `command` (argv array), `extensions`, `env`, `initialization`; `[]` = no server declared"),
        ("lsp.wait_mode", "When a verdict is delivered: `inline` inside the edit, `deferred` with the next tool result, `off` no check at all"),
        ("lsp.wait_timeout", "Milliseconds a write may spend waiting for a verdict before it is deferred (80 is the shipped budget)"),
        // [update]
        ("update.check", "How often the update check asks: `daily`, `weekly` or `off`"),
        ("update.releases", "Mirror URL for release checks/downloads; empty = public GitHub repository"),
        ("update.remote", "Mirror URL for latest-commit checks; empty = public GitHub repository"),
        ("update.track", "Which branch a source install follows: `release` is main, the only long-lived branch"),
        // [user]
        ("user.file", "The user model file, relative to the config directory unless absolute"),
        ("user.memory_budget_chars", "Character ceiling for `MEMORY.md`; the `memory` tool refuses writes past it"),
        ("user.memory_file", "The agent's memory file, resolved the same way"),
        // [web]
        ("web.auth_token", "Dashboard login secret (prefer `ECLIPSE_WEB_AUTH_TOKEN` in `.env`); refuses to start if unset"),
        ("web.default_profile", "Profile served when `--profile` and `ECLIPSE_PROFILE` are unset; empty = `default`"),
        ("web.host", "The address the dashboard binds; loopback only"),
        ("web.port", "The port the dashboard listens on"),
        ("web.reasoning_display", "How reasoning is drawn in the page: `folded` (default), `full` or `hidden`"),
        ("web.tool_display", "How tool calls are drawn in the page: `folded` (default, the call card), `full` (open, with the arguments), `hidden` (no card)"),
        ("web.session_ttl_hours", "Hours a browser session stays signed in; 0 = default (12 hours)"),
        ("web.terminal", "Whether the dashboard draws a terminal pane: the reader's own shell in the workspace, off unless asked for"),
        ("web.files_write", "Whether the file pane may upload into the workspace and move files to the trash; off unless asked for"),
    ];
    ABOUT
        .iter()
        .find(|(key, _)| *key == path)
        .map(|(_, about)| *about)
        .unwrap_or("")
}

/// One sentence per config section, for the settings page and generated manual to show above each
/// group.
///
/// Kept beside [`about`] so section prose cannot drift from the keys inside it, and returns `None`
/// for sections that have nothing useful to say.
pub fn section_about(section: &str) -> Option<&'static str> {
    match section {
        "provider" => Some(
            "Where requests go: the default endpoint, wire profile, retries, sampling and named \
             role routes. Configure this first, before tuning agent or routing roles.",
        ),
        "agent" => Some(
            "How one turn runs once a provider is configured: turn budget, standing prompt \
             instructions, prompt blocks and context-file limits.",
        ),
        "tools" => Some(
            "Which built-in tools exist, their approval policies (`allow`/`ask`/`deny`), \
             workspace confinement, timeouts and shell sandboxing.",
        ),
        "lsp" => Some(
            "An optional language server's opinion of an edit: off by default, nothing is ever \
             installed, and an edit never waits for a verdict longer than `wait_timeout`.",
        ),
        "checkpoints" => Some(
            "Automatic shadow-git snapshots taken before the agent edits files, with per-project \
             and store-wide retention caps.",
        ),
        "search" => Some(
            "Optional SearXNG instance backing `web_search`; leave `url` empty to omit the \
             search tool entirely.",
        ),
        "browser" => Some(
            "The browsing container the five `browser_*` tools drive over its DevTools port: \
             nothing is bundled or installed, and an empty `url` omits every one of them.",
        ),
        "flares" => Some(
            "Parallel fan-out budgets and route limits for `flares` runs; set up your provider \
             routes before narrowing `routes` here.",
        ),
        "sessions" => Some(
            "Where conversation transcripts live, automatic session titling, lock waits and \
             retention pruning for the CLI.",
        ),
        "attachments" => {
            Some("Storage location and disk-space ceiling for images attached to conversations.")
        }
        "context" => Some(
            "Automatic compaction of long conversations: threshold, window size, protected tail \
             turns and optional judgement summary.",
        ),
        "plugins" => Some(
            "Plugin discovery directory, load allowlist, manifest trust grants and default MCP \
             call timeout.",
        ),
        "cli" => Some(
            "Terminal display and interactive approval behaviour for the REPL and CLI; changes \
             take effect on the next run.",
        ),
        "web" => Some(
            "Built-in browser dashboard bind address, authentication, session lifetime and UI \
             defaults; changes take effect after restarting `eclipse-web`.",
        ),
        "gateway" => Some(
            "Long-lived background gateway intervals and Telegram polling; changes take effect \
             after restarting `eclipse-gateway`.",
        ),
        "update" => Some(
            "Background update-check cadence, source branch track and optional private mirror \
             URLs.",
        ),
        "hooks" => Some(
            "In-process loop hooks and their exact execution order; any hook omitted from \
             `order` does not run.",
        ),
        "user" => Some(
            "Paths and size ceiling for the operator profile (`USER.md`) and local durable \
             memory (`MEMORY.md`).",
        ),
        "memory" => Some(
            "Durable memory backend: local `MEMORY.md` by default, or a Hindsight bank — \
             configure `bank_url` and `bank` before switching `backend`.",
        ),
        "skills" => Some(
            "Prompt budget for the discovered skills index; skills themselves are loaded from \
             the shared, profile, workspace and plugin directories.",
        ),
        "vision" => Some(
            "How attached images are handled: natively by vision-capable models or described by \
             a separate route; declare that route before selecting it here.",
        ),
        "audio" => Some(
            "Speech-to-text and text-to-speech route assignments, cloud egress gate and clip \
             duration cap; declare the routes before naming them here.",
        ),
        "generation.image" => Some(
            "The image lane's knobs: which template defines the graph, the canvas buckets, the \
             sampler settings and the model files — a new architecture is a new template file.",
        ),
        "generation.video" => Some(
            "The video lane: MiniMax H3 clips on the same ComfyUI, off unless `enabled`. A clip \
             renders its own audio, takes minutes to an hour, and needs the turbo LoRA and the \
             chunked low-VRAM chain the shipped templates already carry.",
        ),
        "generation.gpu" => Some(
            "The evict/hand-back pair around a render: an argv run before it and one after, for a \
             box whose render cards are also home to a resident model; both empty = off.",
        ),
        "generation.music" => Some(
            "The music lane: YuE 2 songs on the same ComfyUI, off unless `enabled`. BPM, key and \
             language go into the style tags rather than a node, `duration_cap_s` caps a song, and \
             `format` picks the saver.",
        ),
        "generation" => Some(
            "Native media generation over a local ComfyUI — pictures, clips and songs. Holds the \
             route, the cloud egress gate, the byte ceiling, the template and output directories.",
        ),
        _ => None,
    }
}

/// The values a key accepts, when the set is closed — the words a control can offer.
///
/// Empty for a key that takes what it takes: a path, a URL, a number. A `select` is only ever built
/// from this list, so the page cannot invent an option the parser would then refuse.
/// Keys whose default is *spelled as a word* while the key itself is a number.
///
/// `agent.max_iterations` serialises `usize::MAX` as `"unlimited"` — right for `config show`, wrong
/// as a description of the type, and it made `config set agent.max_iterations 40` refuse a whole
/// number for being the wrong kind. The word stays legal input; the kind a control reads is the
/// number.
fn word_default(path: &str) -> Option<Kind> {
    match path {
        "agent.max_iterations" => Some(Kind::Integer),
        _ => None,
    }
}

/// The words [`word_default`]'s key accepts instead of a number.
const UNLIMITED: &[&str] = &[
    "unlimited",
    "none",
    "null",
    "inf",
    "infinite",
    "infinity",
    "∞",
];

fn is_unlimited(value: &toml::Value) -> bool {
    value
        .as_str()
        .is_some_and(|w| UNLIMITED.contains(&w.trim().to_ascii_lowercase().as_str()))
}

/// Keys that are a word *or* a list.
///
/// `agent.prompt_blocks` defaults to `auto` and also takes `["task-completion", …]`, so the kind
/// the catalogue reads — from the default — is a string, and a list typed for it compared unequal
/// and was refused (`#545`). The list is written as one; the two words stay legal.
fn takes_a_list(path: &str) -> bool {
    matches!(path, "agent.prompt_blocks")
}

pub fn choices(path: &str) -> &'static [&'static str] {
    const ANY: &[&str] = &["deny", "ask", "allow"];
    match path {
        // A tool's policy, which is the same three words for every tool.
        p if p.starts_with("tools.")
            && matches!(
                p.split_once('.').map(|(_, k)| k),
                Some(
                    "browser"
                        | "delegate"
                        | "diagnostics"
                        | "execute_code"
                        | "fetch"
                        | "memory"
                        | "patch"
                        | "read_file"
                        | "script"
                        | "search"
                        | "search_files"
                        | "shell"
                        | "tool_call"
                        | "tool_describe"
                        | "tool_search"
                        | "write_file"
                )
            ) =>
        {
            ANY
        }
        // Three values, so it gets a list like every other enumeration: without this the settings
        // form and `config set vision.mode <TAB>` offered nothing for a key that only accepts
        // these three words (`#424`).
        "memory.backend" => &["file", "hindsight"],
        "memory.bank_retain" => &["off", "settled"],
        "vision.mode" => &["native", "text", "auto"],
        // The music lane's saver choice: three words, and a form that offered free text for a key
        // that accepts only these three is the `#424` trap again.
        "generation.music.format" => &["flac", "mp3", "opus"],
        // `smart` shipped in #340 and was missing here, so the dashboard's select could not offer
        // the mode the build supports (#546).
        "agent.verify_gate" => &["off", "warn", "block"],
        "cli.approval" => &["ask", "auto", "smart"],
        "cli.clear_on_exit" => &["screen", "all", "off"],
        "cli.mcp_startup" => &["lines", "summary", "off"],
        "cli.reasoning_display" => &["folded", "full", "hidden"],
        "cli.tool_display" => &["folded", "full", "hidden"],
        "web.reasoning_display" => &["folded", "full", "hidden"],
        "web.tool_display" => &["folded", "full", "hidden"],
        "gateway.tool_display" => &["folded", "full", "hidden"],
        "gateway.progress_display" => &["full", "quiet", "off"],
        "tools.fetch_html" => &["text", "raw"],
        // `about()` calls this a closed two-value set, and a form that offered free text for it
        // let a typo through to a load that refuses it (`#2095`).
        "provider.tool_images" => &["followup", "native"],
        // Two words, and a settings form that offers nothing for a key that only accepts them is
        // the trap `#424` was filed about (`#1619`).
        "tools.format" => &["auto", "off"],
        // `#1621`: three words and one word, and a settings form that offers nothing for a closed
        // set is the trap `#424` was filed about.
        "lsp.wait_mode" => &["inline", "deferred", "off"],
        "lsp.install_strategy" => &["none"],
        "tools.shell_ask" => &["dangerous", "always"],
        "tools.shell_isolate" => &["off", "process", "fs"],
        "update.check" => &["daily", "weekly", "off"],
        "update.track" => &["release"],
        _ => &[],
    }
}

/// Whether this key names a provider route, in the shape the checks care about.
#[cfg(test)]
fn names_a_route_path(path: &str) -> bool {
    // `provider.fallback` names routes as surely as `provider.aux` does, and an unchecked write of
    // it broke every later load (#540).
    path.starts_with("provider.route")
        || matches!(
            path,
            "provider.aux"
                | "provider.delegate"
                | "provider.fallback"
                // `validate_routes` rejects these three by name, so a writer that skipped the
                // check saved a typo that broke every later load (`#867`).
                | "provider.approver"
                | "provider.title"
                | "provider.judge"
                | "vision.route"
                | "audio.transcribe"
                | "audio.speak"
                | "generation.comfyui"
                | "flares.routes"
        )
}

/// Comment `path` out of this config text, so the file falls back to its default.
///
/// Commented rather than deleted: the line's neighbours explain it, and a person who unsets
/// `web.port` should still be able to see what the key is called.
pub fn unset_in_text(text: &str, path: &str) -> std::result::Result<String, String> {
    if let Some((name, key)) = route_path(path) {
        return unset_route_in_text(text, name, key);
    }
    let schema = Config::default();
    let Some(setting) = schema.setting(path) else {
        return Err(unknown_setting(&schema, path));
    };
    let edited = super::toml_comment_out(text, &setting.section, &setting.key);
    let checked = super::parse_text(&edited).map_err(|e| {
        format!(
            "that would not load, so nothing was saved: {}",
            one_line(&e.to_string())
        )
    })?;
    match checked.setting(&setting.path()) {
        // "Falls back to its default" is checked against what a `Config::default()` holds for the
        // key, not against the catalogue's `default` column: `provider.reasoning_effort` reports
        // `medium` there (the level the shipped profiles resolve, `#276`) while the config struct
        // leaves the field absent on purpose, so the honest check for "the line is gone and the
        // resolver is in charge" is that the file now reads what a default file reads.
        Some(after) if after.value == setting.value => Ok(edited),
        Some(after) => Err(format!(
            "the file would still read `{}` as {}; nothing was saved",
            setting.path(),
            after.rendered()
        )),
        None => Err(format!(
            "`{}` disappeared from the file when it was edited; nothing was saved",
            setting.path()
        )),
    }
}

/// The refusal for a path this build does not have, naming what does exist and — the mistake that
/// started `config check` — the table that *does* read a key of that name.
fn unknown_setting(schema: &Config, path: &str) -> String {
    let path = path.trim();
    let (section, key) = path.rsplit_once('.').unwrap_or(("", path));
    let settings = schema.settings();
    // The shallowest match wins: `model` is `provider.model`, not `generation.image.model`
    // (`#1854`), because a nested table is the less obvious place for a key that also exists flat.
    if let Some(elsewhere) = settings
        .iter()
        .filter(|s| s.key == key)
        .min_by_key(|s| s.path().matches('.').count())
    {
        return format!(
            "`{path}` is not a setting: `{key}` is read under [{}]. Write `{}`.",
            elsewhere.section,
            elsewhere.path()
        );
    }
    let mut near: Vec<String> = settings
        .iter()
        .filter(|s| s.key.contains(key) || key.contains(&s.key) || s.section == section)
        .map(Setting::path)
        .take(8)
        .collect();
    if near.is_empty() {
        near = settings.iter().take(8).map(Setting::path).collect();
    }
    format!(
        "`{path}` is not a setting in this build. `eclipse config keys` lists all of them; \
         close to what you wrote: {}",
        near.join(", ")
    )
}

pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Vec<String> {
        Config::default()
            .settings()
            .into_iter()
            .map(|s| s.path())
            .collect()
    }

    /// `#1813`: one `[[lsp.server]]` entry without an `initialization` table used to empty the
    /// whole catalogue, because the entry's `serde_json::Value::Null` has no TOML spelling and
    /// `settings()` answers a failed serialisation with no rows at all. The dashboard drew that
    /// empty list as "the config could not be read", on a config that loaded cleanly everywhere
    /// else. The catalogue is read off the file, so a server the file names must not cost a key.
    #[test]
    fn a_language_server_without_initialization_still_lists_every_key() {
        let text = "[lsp]\nenabled = true\n\n[[lsp.server]]\nname = \"ra\"\n\
                    command = [\"rust-analyzer\"]\nextensions = [\".rs\"]\n";
        let cfg = Config::from_toml_str(text).expect("the file loads");
        let settings = cfg.settings();
        assert!(
            !settings.is_empty(),
            "a null `initialization` must not empty the catalogue"
        );
        assert!(
            settings.iter().any(|s| s.path() == "provider.model"),
            "the keys a config leaves at their default are still keys"
        );
    }

    /// `#545`: three spellings the catalogue documents that `set_in_text` refused with a message
    /// about kinds, because it compared the typed value against the type of the stored one.
    #[test]
    fn the_three_spellings_the_catalogue_documents_are_written() {
        let text = crate::config::starter_config().unwrap();

        // `context.compact_at 0` turns compaction off. The key is a float and TOML has no way to
        // spell "zero, as a float" without a decimal point.
        let edited = set_in_text(&text, "context.compact_at", &parse_value("0"))
            .expect("a whole number is a number");
        assert!(
            crate::config::parse_text(&edited)
                .unwrap()
                .context
                .compact_at
                == 0.0,
            "the threshold reads back as off: {edited}"
        );

        // `0` and `-1` are how a person writes "no cap"; the file spells it `unlimited`.
        for raw in ["0", "-1"] {
            let edited = set_in_text(&text, "agent.max_iterations", &parse_value(raw))
                .unwrap_or_else(|e| panic!("`{raw}` is a turn budget: {e}"));
            assert!(
                edited.contains("max_iterations = \"unlimited\""),
                "`{raw}` should be stored as the word: {edited}"
            );
        }

        // A list key typed as `a,b` is a list, not a string that the loader then refuses.
        let edited = set_in_text(
            &text,
            "agent.prompt_blocks",
            &parse_value("task-completion,parallel-tool-calls"),
        )
        .expect("a comma list is a list");
        assert!(
            edited.contains("prompt_blocks = [\"task-completion\", \"parallel-tool-calls\"]"),
            "the list is written as one: {edited}"
        );
    }

    /// `#1989`: the other words for "no cap" passed the kind check and were then written as typed,
    /// so the read-back compared `inf` against the `unlimited` the loader resolves and refused a
    /// value it had already accepted. The file has one spelling, so every synonym is normalised to
    /// it before either check runs.
    #[test]
    fn every_word_for_no_turn_limit_is_stored_as_unlimited() {
        let text = crate::config::starter_config().unwrap();
        for word in [
            "unlimited",
            "none",
            "null",
            "inf",
            "infinite",
            "infinity",
            "∞",
        ] {
            let typed = toml::Value::String(word.to_string());
            let edited = set_in_text(&text, "agent.max_iterations", &typed)
                .unwrap_or_else(|e| panic!("`{word}` means no cap: {e}"));
            assert!(
                edited.contains("max_iterations = \"unlimited\""),
                "`{word}` is stored as the word the file reads: {edited}"
            );
            assert_eq!(
                crate::config::parse_text(&edited)
                    .unwrap()
                    .agent
                    .max_iterations,
                usize::MAX,
                "`{word}` reads back as no cap"
            );
        }
    }

    #[test]
    fn the_catalogue_is_derived_from_the_config_itself() {
        let paths = paths();
        assert!(paths.contains(&"provider.model".to_string()), "{paths:?}");
        assert!(paths.contains(&"tools.shell".to_string()), "{paths:?}");
        assert!(paths.contains(&"web.port".to_string()), "{paths:?}");
        // Structures are not settings.
        assert!(
            !paths.iter().any(|k| k.starts_with("provider.route")),
            "a route is a table to edit, not a value: {paths:?}"
        );
        // A path is `section.key`, and a table *of settings* adds one more segment
        // (`generation.image.model`, `#1854`). Nothing deeper: a bucket map or a hook's options is
        // a structure, and a settings row for one would offer a write that cannot be made.
        assert!(
            paths.iter().all(|k| k.matches('.').count() <= 2),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"generation.image.model".to_string())
                && paths.contains(&"generation.gpu.pre_render".to_string()),
            "a table of settings is walked one level: {paths:?}"
        );
        // Sorted, so three surfaces cannot list them in three orders.
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    /// The catalogue is derived from `Config::default()`, which omits every `Option` that is `None`.
    /// That is how ten provider keys, `web.auth_token`, `cli.color`, `update.remote` and the rest
    /// came to exist without being settable: `config set provider.temperature 0.5` answered
    /// "unknown setting" for a field the agent reads on every request.
    ///
    /// The assignments below are the checklist, and the compiler keeps it honest: a renamed or
    /// deleted field stops this test building, and a field nobody assigns simply does not appear in
    /// the serialised config, so the walk cannot claim it.
    #[test]
    fn every_field_a_default_config_omits_is_still_settable() {
        let mut c = Config::default();
        c.provider.api_key = Some("probe".into());
        c.provider.api_key_env = Some("PROBE_KEY".into());
        c.provider.aux = Some("mmnuc/small".into());
        c.provider.delegate = Some("mmnuc/small".into());
        c.provider.fallback = Some(vec!["local".into()]);
        c.provider.temperature = Some(0.5);
        c.provider.max_tokens = Some(1024);
        c.provider.profile = Some("openai".into());
        c.provider.top_p = Some(0.9);
        c.provider.seed = Some(7);
        c.provider.stop = Some(vec!["</s>".into()]);
        c.provider.reasoning_effort = Some("low".into());
        c.provider.parallel_tool_calls = Some(true);
        c.provider.vision = Some(true);
        c.provider.tool_choice = Some(crate::hooks::ToolChoice::Auto);
        c.provider.extra_body = Some(serde_json::json!({"chat_template_kwargs": {"x": 1}}));
        c.agent.output_schema = Some("{}".into());
        c.tools.workspace_root = Some(std::path::PathBuf::from("/w"));
        c.sessions.dir = Some(std::path::PathBuf::from("/s"));
        c.plugins.dir = Some(std::path::PathBuf::from("/p"));
        c.plugins.mcp_timeout_secs = Some(30);
        c.web.auth_token = Some("probe-token".into());
        c.web.default_profile = Some("work".into());
        c.cli.color = Some(false);
        c.cli.markdown = Some(true);
        c.update.remote = Some("https://mirror.internal/latest".into());
        c.update.releases = Some("https://mirror.internal/releases".into());

        let filled = toml::Value::try_from(&c).expect("a filled config serialises");
        let schema = Config::default();
        let mut checked = 0;
        for (section, table) in filled.as_table().expect("a table").iter() {
            let Some(table) = table.as_table() else {
                continue;
            };
            for key in table.keys() {
                let path = format!("{section}.{key}");
                if NOT_SETTINGS.contains(&path.as_str()) {
                    continue;
                }
                assert!(
                    schema.setting(&path).is_some(),
                    "`{path}` is a real field but not a setting: `config set {path} …` would refuse it"
                );
                checked += 1;
            }
        }
        assert!(
            checked > 60,
            "the walk has to see the whole catalogue, not a corner: {checked}"
        );
    }

    /// `agent.max_iterations` serialises its off value as the word `unlimited`, which made the
    /// catalogue call it a string and refuse `config set agent.max_iterations 40`. Both spellings
    /// are legal input, and the kind a control reads is the number.
    #[test]
    fn a_turn_budget_takes_a_number_and_the_word_for_no_cap() {
        let schema = Config::default();
        let setting = schema.setting("agent.max_iterations").expect("a setting");
        assert_eq!(setting.kind, Kind::Integer, "a number, not a word");

        let edited = set_in_text("", "agent.max_iterations", &toml::Value::Integer(40)).unwrap();
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.agent.max_iterations, 40);

        let edited = set_in_text(
            "",
            "agent.max_iterations",
            &toml::Value::String("unlimited".into()),
        )
        .unwrap();
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.agent.max_iterations, usize::MAX);

        // Something that is neither is still refused, with the field's own sentence.
        let refused = set_in_text(
            "",
            "agent.max_iterations",
            &toml::Value::String("lots".into()),
        )
        .unwrap_err();
        assert!(refused.contains("max_iterations"), "{refused}");
    }

    /// Every key has a line explaining it, and only a closed set has `choices` — the two things a
    /// settings window needs and cannot invent.
    #[test]
    fn every_key_is_explained_and_the_closed_sets_name_their_values() {
        let settings = Config::default().settings();
        assert!(
            settings.len() > 80,
            "the whole catalogue: {}",
            settings.len()
        );
        for s in &settings {
            assert!(
                !s.about.trim().is_empty(),
                "{} has no description — add it to `about`",
                s.path()
            );
            assert!(s.about.len() < 160, "{}: too long for a row", s.path());
            assert!(
                !s.about.ends_with('.'),
                "{}: no trailing full stop",
                s.path()
            );
        }
        // `#537`: the catalogue said a hook that is not named runs *after* the ones that are,
        // while the loader does not run it at all — so `order = ["recall-sessions"]` written from
        // that sentence silently turned `redact-secrets` off.
        assert!(
            about("hooks.order").contains("does not run"),
            "{}",
            about("hooks.order")
        );
        assert_eq!(choices("cli.approval"), &["ask", "auto", "smart"]);
        assert_eq!(choices("tools.read_file"), &["deny", "ask", "allow"]);
        // `#1769`: the browser is one policy like every other tool, and a form that read it as
        // free text let a person type a word nothing honours.
        assert_eq!(choices("tools.browser"), &["deny", "ask", "allow"]);
        assert!(choices("provider.model").is_empty());
    }

    /// The hand-written list earns its place: every entry must be a real field, settable, and
    /// readable back. An entry for a field that does not exist fails here rather than in the
    /// middle of somebody's config edit.
    #[test]
    fn every_key_that_is_absent_by_default_is_real_and_settable() {
        for (section, key, kind) in ABSENT_BY_DEFAULT {
            let path = format!("{section}.{key}");
            let sample = match kind {
                // The three keys that name a route are validated by the command that writes them
                // (`#385`), so the probe has to name a route that exists: `default` is the one
                // `[provider]` itself provides.
                Kind::Str if names_a_route_path(&path) => toml::Value::String("default".into()),
                Kind::Str => toml::Value::String("probe".into()),
                Kind::Integer => toml::Value::Integer(7),
                Kind::Float => toml::Value::Float(0.5),
                Kind::Bool => toml::Value::Boolean(true),
                // `provider.fallback` is a list *of route names*, and since `#540` the writer
                // checks it: a probe that named a route which does not exist would be refused by
                // the very check the entry is here to prove.
                Kind::List if names_a_route_path(&path) => {
                    toml::Value::Array(vec![toml::Value::String("default".into())])
                }
                Kind::List => toml::Value::Array(vec![toml::Value::String("probe".into())]),
                Kind::Datetime => continue,
            };
            let edited = set_in_text("", &path, &sample).unwrap_or_else(|e| panic!("{path}: {e}"));
            let cfg = super::super::parse_text(&edited).unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(
                cfg.setting(&path).and_then(|s| s.value),
                Some(sample),
                "{path} did not read back — is it a real field?"
            );
        }
    }

    #[test]
    fn an_absent_key_reports_itself_as_unset_and_is_not_the_default() {
        let schema = Config::default();
        let key = schema
            .setting("provider.api_key")
            .expect("api_key is a setting");
        assert!(key.secret, "a key by that name is a secret");
        assert_eq!(
            key.rendered(),
            "«redacted»",
            "never printed, even when unset"
        );
        assert_eq!(key.value, None, "absent is not the empty string");
        let plain = schema
            .setting("provider.model")
            .expect("model is a setting");
        assert!(!plain.secret);
    }

    /// `#2261`: a list is one line, its elements included. `Value`'s `Display` wrote an element
    /// holding a newline as a `"""` block, which put a `[Chorus]` line inside a list — and every
    /// reader here reads such a line as a table header.
    #[test]
    fn a_list_holding_a_newline_is_written_on_one_line() {
        let list = toml::Value::Array(vec![toml::Value::String("a\n[Chorus]".into())]);
        let edited = set_in_text(
            "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
            "provider.stop",
            &list,
        )
        .expect("a list holding a newline is settable");
        assert!(
            !edited.contains("\"\"\""),
            "no block string is written:\n{edited}"
        );
        assert!(
            edited.contains("stop = [\"a\\n[Chorus]\"]"),
            "the element stays escaped, on the one line:\n{edited}"
        );
        let cfg = super::super::parse_text(&edited).expect("the result loads");
        assert_eq!(cfg.provider.stop, Some(vec!["a\n[Chorus]".to_string()]));
    }

    /// `#2186`: a secret is never printed, and a write refused on readback is no exception. A
    /// `${VAR}` value reads back resolved, so the mismatch path is exactly where a credential sits
    /// — the message names the key, says nothing was saved, and carries no value.
    #[test]
    fn a_secret_refused_on_readback_is_not_printed() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\n";
        let err = set_in_text(
            text,
            "provider.api_key",
            &toml::Value::String("${PATH}s3cret".into()),
        )
        .expect_err("a value that reads back expanded is not the one that was typed");
        assert!(err.contains("provider.api_key"), "{err}");
        assert!(err.contains("a different value"), "{err}");
        assert!(err.contains("nothing was saved"), "{err}");
        assert!(
            !err.contains("s3cret") && !err.contains("${"),
            "the secret is not printed: {err}"
        );
    }

    /// Found by running `config keys` on a real install: `window_tokens` was `«redacted»`
    /// because it contains "token", which hid a number a person has to be able to set.
    #[test]
    fn a_count_is_not_a_credential() {
        let schema = Config::default();
        let window = schema
            .setting("context.window_tokens")
            .expect("window_tokens is a setting");
        assert!(!window.secret, "a token count is not a token");
        assert_eq!(window.rendered(), "0", "and its value is readable");
        assert!(schema.setting("provider.api_key").unwrap().secret);
        assert!(
            !schema.setting("provider.api_key_env").unwrap().secret,
            "the name of a variable is not the variable"
        );
    }

    #[test]
    fn setting_a_key_edits_one_line_and_everything_else_survives() {
        let text = "# my provider\n[provider]\n# the name the endpoint serves\nmodel = \"old\"\n\n[web]\nport = 8787\n";
        let edited =
            set_in_text(text, "provider.model", &toml::Value::String("new".into())).unwrap();
        assert!(edited.contains("model = \"new\""), "{edited}");
        assert!(
            edited.contains("# my provider") && edited.contains("# the name"),
            "{edited}"
        );
        assert!(edited.contains("port = 8787"), "{edited}");
        assert!(!edited.contains("\"old\""), "{edited}");
    }

    #[test]
    fn a_typed_value_is_written_as_toml_and_read_back() {
        let text = "[web]\nport = 8787\n";
        let edited = set_in_text(text, "web.port", &toml::Value::Integer(9000)).unwrap();
        assert!(edited.contains("port = 9000"), "{edited}");
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.web.port, 9000);
    }

    #[test]
    fn a_value_of_the_wrong_shape_is_refused_with_the_shape_it_wants() {
        let text = "[web]\nport = 8787\n";
        let err = set_in_text(text, "web.port", &toml::Value::String("nine".into())).unwrap_err();
        assert!(err.contains("`web.port` holds an integer"), "{err}");
        assert!(err.contains("\"nine\" is a string"), "{err}");

        let err =
            set_in_text(text, "web.session_ttl_hours", &toml::Value::Boolean(true)).unwrap_err();
        assert!(err.contains("an integer"), "{err}");
    }

    /// `#1854`: a setting inside `[generation.image]` is written through the same one setter, and
    /// read back through the same catalogue — the nested table is not a special surface.
    #[test]
    fn a_setting_inside_a_nested_table_is_set_and_read_back() {
        let starter = crate::config::starter_config().unwrap();
        let edited = set_in_text(
            &starter,
            "generation.image.model",
            &toml::Value::String("flux-2".into()),
        )
        .expect("the image lane's template stem is a setting");
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.generation.image.model, "flux-2");
        assert_eq!(
            cfg.setting("generation.image.model").and_then(|s| s.value),
            Some(toml::Value::String("flux-2".into()))
        );

        // A list key in a nested table round-trips as a list, not a string.
        let edited = set_in_text(
            &starter,
            "generation.gpu.pre_render",
            &toml::Value::Array(vec![
                toml::Value::String("python3".into()),
                toml::Value::String("hook.py".into()),
            ]),
        )
        .expect("the hand-off argv is a setting");
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.generation.gpu.pre_render, ["python3", "hook.py"]);
    }

    #[test]
    fn a_key_this_build_does_not_read_is_refused_and_the_right_table_is_named() {
        let text = "[web]\n";
        let err = set_in_text(text, "web.model", &toml::Value::String("m".into())).unwrap_err();
        assert!(err.contains("`model` is read under [provider]"), "{err}");
        assert!(err.contains("provider.model"), "{err}");

        let err = set_in_text(text, "provider.modl", &toml::Value::String("m".into())).unwrap_err();
        assert!(err.contains("is not a setting"), "{err}");
        assert!(err.contains("config keys"), "where to look: {err}");
    }

    /// `#540`: the keys checked at load are the keys that have to be checked after an edit, or
    /// `config set` writes a file every later command dies on.
    #[test]
    fn a_fallback_naming_a_route_that_does_not_exist_is_refused() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n";
        let err = set_in_text(
            text,
            "provider.fallback",
            &toml::Value::Array(vec![toml::Value::String("ghost".into())]),
        )
        .unwrap_err();
        assert!(err.contains("ghost"), "{err}");
        assert!(err.contains("nothing was saved"), "{err}");
    }

    #[test]
    fn a_context_share_outside_the_window_is_refused() {
        let err = set_in_text("", "context.compact_at", &toml::Value::Float(1.5)).unwrap_err();
        assert!(err.contains("context.compact_at"), "{err}");
        assert!(err.contains("nothing was saved"), "{err}");
        let err = set_in_text("", "context.handoff_chars", &toml::Value::Integer(50)).unwrap_err();
        assert!(err.contains("context.handoff_chars"), "{err}");
    }

    #[test]
    fn a_key_the_config_does_not_have_yet_is_inserted_under_its_section() {
        let text = "[provider]\nbase_url = \"http://x/v1\"\n";
        let edited = set_in_text(
            text,
            "provider.api_key_env",
            &toml::Value::String("MY_KEY".into()),
        )
        .unwrap();
        assert!(edited.contains("api_key_env = \"MY_KEY\""), "{edited}");
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.provider.api_key_env.as_deref(), Some("MY_KEY"));
    }

    #[test]
    fn unsetting_a_key_comments_it_out_and_the_default_comes_back() {
        let text = "[web]\nport = 9000\n";
        let edited = unset_in_text(text, "web.port").unwrap();
        assert!(
            edited.contains("# port = 9000"),
            "the line is kept as documentation: {edited}"
        );
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.web.port, Config::default().web.port);
    }

    /// `#276`: on a fresh install `config keys` reports `provider.reasoning_effort` as `medium`
    /// both as the value and as the default — the file says it, and the resolver would supply the
    /// same answer if the line were deleted — while `ProviderConfig::default()` still leaves the
    /// field off so an undeclared backend is handed nothing.
    #[test]
    fn the_reasoning_key_reports_the_shipped_default_as_value_and_default() {
        let fresh = super::super::parse_text(&super::super::starter_config().unwrap())
            .expect("the starter");
        let row = fresh
            .setting("provider.reasoning_effort")
            .expect("the key is in the catalogue");
        assert_eq!(
            row.rendered(),
            format!("\"{}\"", crate::reasoning::SHIPPED_DEFAULT),
            "a fresh install has the level written down"
        );
        assert!(
            row.is_default(),
            "and the value is the default, so `config keys` marks it (default)"
        );

        // A file that predates the change: no line, and the default is still the answer.
        let older = Config::default();
        let row = older
            .setting("provider.reasoning_effort")
            .expect("the key is in the catalogue");
        assert_eq!(
            row.default,
            Some(toml::Value::String(
                crate::reasoning::SHIPPED_DEFAULT.into()
            )),
            "the resolver's answer is reportable even with no line in the file"
        );
        assert_eq!(row.value, None, "and the file genuinely sets nothing");
        assert_eq!(
            older.provider.reasoning_effort, None,
            "the config struct still sends nothing to a backend that declares no default"
        );
    }

    /// `#278`: the sentinel is a value of a key that already exists, so the catalogue takes it
    /// without knowing the word — which is the whole reason it is spelled there and not as a
    /// second `reasoning = "off"` key with a precedence rule of its own.
    #[test]
    fn the_reasoning_key_takes_the_omit_sentinel_as_a_value() {
        let cfg = super::super::parse_text(
            "[provider]\nbase_url = \"http://h/v1\"\nmodel = \"m\"\nreasoning_effort = \"omit\"\n",
        )
        .expect("the sentinel loads");
        assert_eq!(cfg.provider.reasoning_effort.as_deref(), Some("omit"));
        let row = cfg
            .setting("provider.reasoning_effort")
            .expect("the key is in the catalogue");
        assert_eq!(row.rendered(), "\"omit\"");
        assert!(
            !row.is_default(),
            "an operator's choice, not the shipped default"
        );
    }

    #[test]
    fn a_bare_word_is_a_string_and_toml_literals_keep_their_type() {
        assert_eq!(
            parse_value("gemma-4-12b"),
            toml::Value::String("gemma-4-12b".into())
        );
        assert_eq!(parse_value("3"), toml::Value::Integer(3));
        assert_eq!(parse_value("true"), toml::Value::Boolean(true));
        assert_eq!(parse_value("0.5"), toml::Value::Float(0.5));
        assert_eq!(
            parse_value(r#"["a", "b"]"#),
            toml::Value::Array(vec![
                toml::Value::String("a".into()),
                toml::Value::String("b".into())
            ])
        );
        assert_eq!(parse_value(""), toml::Value::String(String::new()));
    }

    /// `#424`: a three-value enumeration offers its values, like every other one.
    #[test]
    fn vision_mode_offers_its_three_words() {
        assert_eq!(choices("vision.mode"), &["native", "text", "auto"]);
        // The catalogue and the choices agree: a value the form cannot offer is a value nobody
        // can pick, and a choice the config refuses is a form that writes a broken file.
        for word in choices("vision.mode") {
            assert!(
                Config::default().setting("vision.mode").is_some(),
                "the key exists"
            );
            assert!(
                crate::config::Config::from_toml_str(&format!("[vision]\nmode = \"{word}\"\n"))
                    .is_ok(),
                "{word} is a value the config accepts"
            );
        }
    }

    /// `#2095`: `about()` calls `provider.tool_images` a closed two-value set, so the form must
    /// offer exactly those two words — otherwise it renders free text that a typo turns into a
    /// config the loader refuses.
    #[test]
    fn tool_images_offers_its_two_words() {
        assert_eq!(choices("provider.tool_images"), &["followup", "native"]);
        for word in choices("provider.tool_images") {
            assert!(Config::default().setting("provider.tool_images").is_some());
            assert!(
                crate::config::Config::from_toml_str(&format!(
                    "[provider]\ntool_images = \"{word}\"\n"
                ))
                .is_ok(),
                "{word} is a value the config accepts"
            );
        }
        assert!(
            crate::config::Config::from_toml_str("[provider]\ntool_images = \"nativee\"\n")
                .is_err(),
            "one word outside the two is refused"
        );
    }

    /// `#647`: both `reasoning_display` keys carry the same closed set, and the config accepts
    /// every word the form offers.
    #[test]
    fn reasoning_display_offers_its_three_words_on_both_keys() {
        for path in ["cli.reasoning_display", "web.reasoning_display"] {
            assert_eq!(choices(path), &["folded", "full", "hidden"]);
            for word in choices(path) {
                assert!(Config::default().setting(path).is_some(), "the key exists");
                assert!(
                    crate::config::Config::from_toml_str(&format!(
                        "[cli]\nreasoning_display = \"{word}\"\n"
                    ))
                    .is_ok(),
                    "{word} is a value the config accepts"
                );
            }
        }
        // …and a key that names the same words for a different surface parses it too.
        assert!(
            crate::config::Config::from_toml_str("[web]\nreasoning_display = \"hidden\"\n").is_ok()
        );
        // One word outside the three is refused by the command that writes it.
        let err = set_in_text(
            "",
            "cli.reasoning_display",
            &toml::Value::String("hide".into()),
        )
        .unwrap_err();
        assert!(err.contains("reasoning_display"), "{err}");
    }

    /// `#385`: a key that names a route is checked by the command that writes it. It used to be
    /// written, and the *next* load failed — with the valid routes in the error, which is a fine
    /// place to read them but not after the file has already been saved.
    #[test]
    fn a_route_typo_is_refused_by_the_command_that_writes_it() {
        let err =
            set_in_text("", "vision.route", &toml::Value::String("sigth".into())).unwrap_err();
        assert!(
            err.contains("names `sigth`") && err.contains("Routes that exist"),
            "{err}"
        );
        // A route that exists is written.
        assert!(set_in_text("", "vision.route", &toml::Value::String("default".into())).is_ok());
        // And a key that names no route is not held hostage by an unrelated broken one.
        let edited = set_in_text("", "agent.max_iterations", &toml::Value::Integer(40)).unwrap();
        assert!(edited.contains("max_iterations = 40"));
    }

    /// `#2499`: a named route's own settings are writable through the same setter the dashboard
    /// uses, without touching `[provider]` or any other route.
    #[test]
    fn a_route_key_is_set_and_unset_in_that_route_block_only() {
        let text = "[provider]\nbase_url = \"http://127.0.0.1:1/v1\"\nmodel = \"m\"\n\
                    reasoning_effort = \"low\"\n\n\
                    [[provider.route]]\nname = \"ollama-cloud\"\n\
                    base_url = \"https://example.test/v1\"\nmodel = \"cloud\"\n\
                    reasoning_effort = \"medium\"\n\n\
                    [[provider.route]]\nname = \"other\"\n\
                    base_url = \"http://127.0.0.1:2/v1\"\nmodel = \"o\"\n";
        let edited = set_in_text(
            text,
            "provider.route.ollama-cloud.reasoning_effort",
            &toml::Value::String("high".into()),
        )
        .expect("the route's own reasoning_effort is writable");
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(
            cfg.provider.reasoning_effort.as_deref(),
            Some("low"),
            "[provider]'s own value is untouched: {edited}"
        );
        let route = |name: &str| {
            cfg.provider
                .route
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .config
                .reasoning_effort
                .clone()
        };
        assert_eq!(route("ollama-cloud").as_deref(), Some("high"));
        assert_eq!(route("other").as_deref(), None);
        assert_eq!(edited.matches("reasoning_effort = \"high\"").count(), 1);

        // `max_parallel` lives on the route itself, not on ProviderConfig.
        let edited = set_in_text(text, "provider.route.other.max_parallel", &parse_value("3"))
            .expect("max_parallel is a route key");
        let cfg = super::super::parse_text(&edited).unwrap();
        let other = cfg
            .provider
            .route
            .iter()
            .find(|r| r.name == "other")
            .unwrap();
        assert_eq!(other.max_parallel, Some(3));
        assert_eq!(edited.matches("max_parallel = 3").count(), 1);

        // Unsetting removes it from that route only.
        let unset = unset_in_text(text, "provider.route.ollama-cloud.reasoning_effort")
            .expect("the route key unsets");
        let cfg = super::super::parse_text(&unset).unwrap();
        let ollama = cfg
            .provider
            .route
            .iter()
            .find(|r| r.name == "ollama-cloud")
            .unwrap();
        assert_eq!(ollama.config.reasoning_effort, None);
        assert_eq!(cfg.provider.reasoning_effort.as_deref(), Some("low"));
        assert!(!unset.contains("reasoning_effort = \"medium\""));

        // The catalogue row and explain path answer for the same spelling.
        let cfg = super::super::parse_text(&edited).unwrap();
        let row = cfg
            .setting("provider.route.ollama-cloud.reasoning_effort")
            .expect("the route key has a catalogue row");
        assert_eq!(row.value, Some(toml::Value::String("medium".into())));
        assert!(row.about.contains("thinks"), "{row:?}");
        assert!(cfg.setting("provider.route.ollama-cloud.bogus").is_none());

        // Unknown route names the routes the file declares; unknown key names the route's keys.
        let err = set_in_text(
            text,
            "provider.route.nope.reasoning_effort",
            &toml::Value::String("high".into()),
        )
        .unwrap_err();
        assert!(
            err.contains("nope") && err.contains("ollama-cloud") && err.contains("other"),
            "{err}"
        );
        let err = set_in_text(
            text,
            "provider.route.ollama-cloud.timeout_sec",
            &toml::Value::Integer(5),
        )
        .unwrap_err();
        assert!(
            err.contains("timeout_sec") && err.contains("max_parallel"),
            "{err}"
        );
        let err = set_in_text(
            text,
            "provider.route.ollama-cloud.fallback",
            &toml::Value::Array(vec![toml::Value::String("default".into())]),
        )
        .unwrap_err();
        assert!(err.contains("fallback"), "{err}");
        let err = set_in_text(
            text,
            "provider.route.ollama-cloud.max_parallel",
            &toml::Value::String("lots".into()),
        )
        .unwrap_err();
        assert!(
            err.contains("max_parallel") && err.contains("integer"),
            "{err}"
        );
    }

    /// `#735`: the label is written like any other key, but a label that repeats a route's id is
    /// refused before the file is saved — otherwise the next load is the one that says no.
    #[test]
    fn a_label_that_repeats_a_route_name_is_refused_before_it_is_saved() {
        let text =
            "[provider]\nbase_url = \"u\"\nmodel = \"m\"\nfallback = [\"default\", \"cloud\"]\n\n\
                    [[provider.route]]\nname = \"cloud\"\nbase_url = \"v\"\nmodel = \"m\"\n";
        let err =
            set_in_text(text, "provider.name", &toml::Value::String("cloud".into())).unwrap_err();
        assert!(err.contains("label") && err.contains("cloud"), "{err}");
        // A word no route uses is written, and reads back as itself.
        let edited = set_in_text(text, "provider.name", &toml::Value::String("mmnuc".into()))
            .expect("a free label is written");
        let cfg = super::super::parse_text(&edited).unwrap();
        assert_eq!(cfg.provider.name.as_deref(), Some("mmnuc"));
        // And unsetting it puts `default` back on screen.
        let off = unset_in_text(&edited, "provider.name").expect("a comment, not a failure");
        let cfg = super::super::parse_text(&off).unwrap();
        assert_eq!(cfg.declared_routes()[0].label, "default");
    }

    /// `#403`: the gateway reads its intervals once, at startup, so a change to one is not "next
    /// run" — the separate process has to come up again.
    #[test]
    fn a_gateway_key_says_restart_instead_of_next_run() {
        let schema = Config::default();
        for path in [
            "gateway.check_interval_hours",
            "gateway.api_session_ttl_hours",
            "web.port",
        ] {
            let s = schema
                .setting(path)
                .unwrap_or_else(|| panic!("{path} exists"));
            assert_eq!(
                s.applies,
                Applies::RestartProcess,
                "{path} is read once by a process"
            );
        }
        let s = schema.setting("agent.max_iterations").expect("a setting");
        assert_eq!(s.applies, Applies::NextRun, "the agent is rebuilt per run");
        assert_eq!(
            Applies::RestartProcess.as_str(),
            "restart the background process"
        );
    }

    #[test]
    fn config_set_refuses_absurd_shell_resource_ceilings() {
        let starter = crate::config::starter_config().unwrap();
        for (key, bad) in [
            ("tools.shell_memory_max_mb", "0"),
            ("tools.shell_memory_max_mb", "4"),
            ("tools.shell_memory_max_mb", "2000000"),
            ("tools.shell_pids_max", "0"),
            ("tools.shell_pids_max", "2"),
            ("tools.shell_pids_max", "2000000"),
        ] {
            let err = match set_in_text(&starter, key, &parse_value(bad)) {
                Ok(edited) => panic!("must refuse {key} = {bad}: {edited}"),
                Err(err) => err,
            };
            assert!(err.contains(key), "error should name {key}: {err}");
        }
        assert!(set_in_text(&starter, "tools.shell_memory_max_mb", &parse_value("256")).is_ok());
        assert!(set_in_text(&starter, "tools.shell_pids_max", &parse_value("64")).is_ok());
    }

    /// `#998`: `[memory]` refuses at load a bank with no address, and `retain = "settled"` on the
    /// file backend. The writer had no arm for the section, so it saved what the loader then
    /// refused — and the dashboard saved before it loaded.
    #[test]
    fn config_set_refuses_a_memory_section_the_loader_would_reject() {
        let starter = crate::config::starter_config().unwrap();
        let err = match set_in_text(&starter, "memory.backend", &parse_value("hindsight")) {
            Ok(edited) => panic!("must refuse a bank with no address: {edited}"),
            Err(err) => err,
        };
        assert!(err.contains("memory."), "{err}");

        let err = match set_in_text(&starter, "memory.bank_retain", &parse_value("settled")) {
            Ok(edited) => panic!("must refuse retain on the file backend: {edited}"),
            Err(err) => err,
        };
        assert!(err.contains("memory."), "{err}");

        // The order that works is accepted: the address and the id first, then the backend that
        // uses them. The refusal names the key, so the order is discoverable.
        let with_url = set_in_text(
            &starter,
            "memory.bank_url",
            &parse_value("http://192.168.1.120:9177"),
        )
        .expect("a local bank address");
        let with_bank = set_in_text(&with_url, "memory.bank", &parse_value("hermes-default"))
            .expect("a bank id");
        assert!(set_in_text(&with_bank, "memory.backend", &parse_value("hindsight")).is_ok());
    }

    #[test]
    fn every_section_with_keys_has_a_sentence() {
        let deliberately_none: &[&str] = &[];
        let mut sections: Vec<String> = Config::default()
            .settings()
            .into_iter()
            .map(|s| s.section)
            .collect();
        sections.sort();
        sections.dedup();
        assert!(!sections.is_empty());
        for section in &sections {
            if deliberately_none.contains(&section.as_str()) {
                assert!(
                    section_about(section).is_none(),
                    "{section} is listed as omitted but returned Some"
                );
                continue;
            }
            let text = section_about(section)
                .unwrap_or_else(|| panic!("section `{section}` has no section_about"));
            assert!(!text.trim().is_empty(), "{section}: empty sentence");
            assert!(text.len() < 240, "{section}: too long ({})", text.len());
            assert!(
                !text.contains("http://") && !text.contains("https://"),
                "{section}: no literal URL in generated docs"
            );
        }
        assert!(section_about("no_such_section").is_none());
    }

    #[test]
    fn the_roles_say_what_an_unset_role_falls_back_to() {
        for key in ["provider.approver", "provider.title", "provider.judge"] {
            let line = about(key);
            assert!(
                line.contains("aux") && line.contains("falls back"),
                "{key} must name its fallback chain through `aux`: {line}"
            );
            assert!(
                line.contains("run's route"),
                "{key} must name the final fallback to the run's route: {line}"
            );
        }
        let aux = about("provider.aux");
        assert!(
            aux.contains("fallback") && aux.contains("falls back") && aux.contains("run's route"),
            "provider.aux must name its own fallback and the roles that fall back to it: {aux}"
        );
    }

    /// `#1703`: `[[lsp.server]]` ships empty, so it serialises as `[]` — the same value a list of
    /// scalars has. The by-value skip above therefore read it as a `Kind::List` setting, and the
    /// catalogue (and the dashboard's settings page) offered a list input for an array of tables.
    /// No scalar write can set it: `set_in_text` proves an edit by parsing the result, and
    /// `["foo"]` does not deserialise into `Vec<ServerSpec>`.
    #[test]
    fn an_empty_array_of_tables_is_a_structure_not_a_setting() {
        let settings = Config::default().settings();
        assert!(
            !settings.iter().any(|s| s.path() == "lsp.server"),
            "`lsp.server` is a `[[table]]` array; offering it as a scalar list offers a write that \
             can never be made"
        );
        assert!(
            settings.iter().any(|s| s.path() == "tools.compose"),
            "a list of scalars is still a setting: the skip must not swallow every list"
        );
        assert!(
            crate::config::starter_config()
                .expect("the shipped starter")
                .contains("server = []"),
            "the file's shape is unchanged: `[lsp] server = []` is still written, so a person can \
             declare a `[[lsp.server]]` by hand"
        );
        assert!(
            crate::config::settings::NOT_SETTINGS.contains(&"lsp.server"),
            "the walk over `Config`'s fields needs the exemption, or it will demand a setting"
        );
    }
}
