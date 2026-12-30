//! `#2997`: the tools view — one walk of the registry, drawn by the CLI and by the dashboard.
//!
//! `eclipse tools list --json` and `GET /api/tools` answer with the same rows, because both come
//! from here: the walk over [`ToolDescriptor`]s is written once, so the two surfaces cannot grow
//! apart about what a tool is called, who registered it, what it costs or why it is hidden.
//!
//! Two numbers live on a row, and they answer two different questions:
//!
//! * [`schema_bytes`] is what the schema costs **on the wire** — the `json!` envelope serialised,
//!   which is what the `tools` array in a request actually carries. `eclipse tools list`'s BYTES
//!   column and the dashboard's per-row cost are this number.
//! * [`schema_chars`] is the figure `eclipse doctor` prints and splits by source: the name, the
//!   description and the parameter document counted in characters. Doctor's per-source split is
//!   [`source_split`], which is what `check_tool_schemas` calls, so there is one arithmetic and
//!   not two.
//!
//! Neither is re-derived anywhere else (`#2997`): a second copy is how a listing and a doctor
//! start disagreeing about the same install.

use serde::Serialize;

use crate::config::Config;
use crate::tools::ToolDescriptor;

/// What a row's `state` says: the four ways a registered tool can stand in one configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolState {
    /// Described in the request: the model is offered it.
    Offered,
    /// Registered and callable through `tool_call`, withheld from the request to save its tokens.
    Deferred,
    /// Named in `[tools] disabled`: not offered and not callable.
    Disabled,
    /// A `deny` policy: still registered, never run.
    Denied,
}

/// One source's share of the advertised schema block, in characters — the shape
/// [`source_split`] answers with and `doctor` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceCost {
    pub source: String,
    pub tools: usize,
    pub chars: usize,
}

/// One row: the descriptor, plus what it costs and why it is (or is not) in the request.
#[derive(Debug, Clone, Serialize)]
pub struct ToolRow {
    pub name: String,
    pub description: String,
    /// JSON Schema for the arguments object.
    pub parameters: serde_json::Value,
    /// `allow`, `ask` or `deny` — the spelling the file uses.
    pub policy: String,
    /// `builtin`, `plugin:<name>`, `config:mcp:<server>` or `skill:<name>`.
    pub source: String,
    /// Whether the model is offered this tool.
    pub advertised: bool,
    /// Registered, callable through `tool_call`, withheld from the request.
    pub deferred: bool,
    /// Named in `[tools] disabled`.
    pub disabled: bool,
    pub state: ToolState,
    /// This tool's schema as it goes on the wire ([`schema_bytes`]).
    pub bytes: usize,
    /// Doctor's figure for the same tool ([`schema_chars`]).
    pub chars: usize,
    /// Why the row is hidden — empty when the model is offered it.
    pub reason: String,
    /// For a deferred row, the `[tools] deferred` entry that hides it, so the pane can name the
    /// pattern rather than only the tool.
    pub matched_by: Option<String>,
}

/// The whole view: every registered tool, the totals, and doctor's per-source split.
#[derive(Debug, Clone, Serialize)]
pub struct ToolView {
    pub rows: Vec<ToolRow>,
    pub registered: usize,
    pub offered: usize,
    /// Bytes of schema the advertised tools put in every request ([`schema_bytes`], summed).
    pub bytes: usize,
    /// Doctor's number for the same block ([`schema_chars`], summed) — the one
    /// `check_tool_schemas` prints, so the pane and the doctor cannot disagree.
    pub chars: usize,
    pub deferred: usize,
    pub disabled: usize,
    /// `N tools offered · M bytes per request · K deferred`, the line the pane draws.
    pub totals: String,
    pub by_source: Vec<SourceCost>,
}

/// What one tool's schema costs on the wire: the `type`/`function` envelope serialised, counted in
/// bytes — the block a request carries, not an estimate in characters (`#2714`).
pub fn schema_bytes(name: &str, description: &str, parameters: &serde_json::Value) -> usize {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        }
    })
    .to_string()
    .len()
}

/// Doctor's figure for one tool: the name, the description and the arguments document, counted in
/// characters. Close enough to the token cost to compare one source with another, which is the
/// question `doctor` answers.
pub fn schema_chars(d: &ToolDescriptor) -> usize {
    d.name.chars().count()
        + d.description.chars().count()
        + d.parameters.to_string().chars().count()
}

/// The advertised tools split by the loader that contributed them, biggest first: the reader wants
/// to know which one to defer, not a table.
pub fn source_split(described: &[ToolDescriptor]) -> Vec<SourceCost> {
    let mut by_source: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();
    for d in described.iter().filter(|d| d.advertised) {
        let entry = by_source.entry(d.source.label()).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += schema_chars(d);
    }
    let mut rows: Vec<SourceCost> = by_source
        .into_iter()
        .map(|(source, (tools, chars))| SourceCost {
            source,
            tools,
            chars,
        })
        .collect();
    rows.sort_by(|a, b| b.chars.cmp(&a.chars).then(a.source.cmp(&b.source)));
    rows
}

/// The `[tools] deferred` entry that hides `d`, if one does: matched against the tool's name and
/// against its source label, the same two strings [`ToolRegistry::defer`] matches.
///
/// [`ToolRegistry::defer`]: crate::tools::ToolRegistry::defer
fn deferred_by(cfg: &Config, d: &ToolDescriptor) -> Option<String> {
    let label = d.source.label();
    cfg.tools
        .deferred
        .iter()
        .find(|p| {
            crate::tools_defer::matches_pattern(p, &d.name)
                || crate::tools_defer::matches_pattern(p, &label)
        })
        .cloned()
}

/// One row for one descriptor, given the configuration it was built for.
pub fn row(cfg: &Config, d: &ToolDescriptor) -> ToolRow {
    let bytes = schema_bytes(&d.name, &d.description, &d.parameters);
    let chars = schema_chars(d);
    let (state, reason, matched_by) = if d.advertised {
        (ToolState::Offered, String::new(), None)
    } else if d.disabled {
        // The key is named, because the tool is off by a line somebody can go and find
        // (`#2997`'s acceptance: "a tool hidden by `[tools] disabled` says so, naming the key").
        (
            ToolState::Disabled,
            "hidden by `[tools] disabled` — it is neither offered nor callable".to_string(),
            None,
        )
    } else if d.policy == crate::config::Policy::Deny {
        (
            ToolState::Denied,
            "`deny` policy — registered, and a call naming it is refused".to_string(),
            None,
        )
    } else {
        let pattern = deferred_by(cfg, d);
        let reason = match &pattern {
            Some(p) => format!(
                "deferred by `[tools] deferred` — `{p}` matches it, so it costs no tokens until \
                 `tool_search` finds it"
            ),
            None => "deferred — withheld from the request until `tool_search` finds it".to_string(),
        };
        (ToolState::Deferred, reason, pattern)
    };
    ToolRow {
        name: d.name.clone(),
        description: d.description.clone(),
        parameters: d.parameters.clone(),
        policy: format!("{:?}", d.policy).to_lowercase(),
        source: d.source.label(),
        advertised: d.advertised,
        deferred: d.deferred,
        disabled: d.disabled,
        state,
        bytes,
        chars,
        reason,
        matched_by,
    }
}

/// The whole view over one registry walk: every registered tool as a row, the totals, and the
/// per-source split. The one function the CLI and the dashboard both call (`#2997`).
pub fn view(cfg: &Config, described: &[ToolDescriptor]) -> ToolView {
    let rows: Vec<ToolRow> = described.iter().map(|d| row(cfg, d)).collect();
    let offered = rows.iter().filter(|r| r.advertised).count();
    let bytes: usize = rows.iter().filter(|r| r.advertised).map(|r| r.bytes).sum();
    let chars: usize = rows.iter().filter(|r| r.advertised).map(|r| r.chars).sum();
    let deferred = rows.iter().filter(|r| r.deferred).count();
    let disabled = rows.iter().filter(|r| r.disabled).count();
    let totals =
        format!("{offered} tools offered · {bytes} bytes per request · {deferred} deferred");
    ToolView {
        registered: rows.len(),
        rows,
        offered,
        bytes,
        chars,
        deferred,
        disabled,
        totals,
        by_source: source_split(described),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Policy;
    use crate::tools::{ToolRegistry, ToolSource};

    fn descriptor(
        name: &str,
        description: &str,
        policy: Policy,
        advertised: bool,
    ) -> ToolDescriptor {
        ToolDescriptor {
            name: name.to_string(),
            description: description.to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            policy,
            source: ToolSource::Builtin,
            advertised,
            deferred: !advertised && policy != Policy::Deny,
            disabled: false,
        }
    }

    /// `#2997`: the row carries what the pane has to draw — name, source, policy, state and the
    /// byte cost — and a deferred row names the `[tools] deferred` entry that hides it.
    #[test]
    fn a_row_names_the_tool_its_source_its_policy_and_the_pattern_that_hides_it() {
        let mut cfg = Config::default();
        cfg.tools.deferred = vec!["plugin:mcp:*".to_string(), "shell".to_string()];
        let mut from_mcp = descriptor("fs_read", "Read a file", Policy::Allow, false);
        from_mcp.source = ToolSource::Plugin("mcp:fs".to_string());
        let described = vec![
            descriptor("read_file", "Read a file", Policy::Allow, true),
            descriptor("shell", "Run a command", Policy::Ask, false),
            from_mcp,
        ];
        let v = view(&cfg, &described);
        let shell = v.rows.iter().find(|r| r.name == "shell").unwrap();
        assert_eq!(shell.state, ToolState::Deferred);
        assert_eq!(shell.policy, "ask");
        assert_eq!(shell.matched_by.as_deref(), Some("shell"));
        assert!(
            shell.reason.contains("`[tools] deferred`"),
            "{}",
            shell.reason
        );
        // The source pattern hides the mcp row, and the reason names *that* entry, not the name.
        let source_hidden = v.rows.iter().find(|r| r.name == "fs_read").unwrap();
        assert_eq!(source_hidden.matched_by.as_deref(), Some("plugin:mcp:*"));
        // The offered row costs bytes and says nothing about why it is hidden.
        let read = v.rows.iter().find(|r| r.name == "read_file").unwrap();
        assert_eq!(read.state, ToolState::Offered);
        assert!(read.bytes > 0, "a row carries its wire cost");
        assert!(
            read.reason.is_empty(),
            "an offered tool is not hidden: {}",
            read.reason
        );
    }

    /// `#2997`: the totals line is the model's bill — offered, bytes per request, deferred — and a
    /// tool hidden by `[tools] disabled` says so naming the key.
    #[test]
    fn the_totals_line_adds_up_and_a_disabled_tool_names_the_key_that_hid_it() {
        let cfg = Config::default();
        let mut off = descriptor("shell", "Run a command", Policy::Ask, false);
        off.disabled = true;
        off.deferred = false;
        let described = vec![
            descriptor("read_file", "Read a file", Policy::Allow, true),
            descriptor("write_file", "Write a file", Policy::Ask, true),
            off,
            descriptor("deferred_one", "Later", Policy::Allow, false),
        ];
        let v = view(&cfg, &described);
        assert_eq!(v.registered, 4);
        assert_eq!(v.offered, 2);
        assert_eq!(v.deferred, 1);
        assert_eq!(v.disabled, 1);
        let expected: usize = v
            .rows
            .iter()
            .filter(|r| r.advertised)
            .map(|r| r.bytes)
            .sum();
        assert_eq!(v.bytes, expected);
        assert_eq!(
            v.totals,
            format!("2 tools offered · {expected} bytes per request · 1 deferred")
        );
        let shell = v.rows.iter().find(|r| r.name == "shell").unwrap();
        assert_eq!(shell.state, ToolState::Disabled);
        assert!(
            shell.reason.contains("`[tools] disabled`"),
            "a disabled tool names the key: {}",
            shell.reason
        );
    }

    /// `#2997`: doctor's per-source split is this module's arithmetic, so the number the pane's
    /// totals carry and the number `eclipse doctor` prints come from one function.
    #[test]
    fn the_per_source_split_is_one_arithmetic_shared_with_doctor() {
        let cfg = Config::default();
        let described = vec![
            descriptor("a", "first", Policy::Allow, true),
            descriptor("b", "second", Policy::Allow, true),
            descriptor("c", "hidden", Policy::Allow, false),
        ];
        let split = source_split(&described);
        assert_eq!(split.len(), 1, "one source: {split:?}");
        assert_eq!(split[0].source, "builtin");
        assert_eq!(split[0].tools, 2, "only the advertised tools are counted");
        let v = view(&cfg, &described);
        let total: usize = split.iter().map(|s| s.chars).sum();
        assert_eq!(split[0].chars, total);
        assert_eq!(
            v.chars, total,
            "the view's chars total is the sum doctor prints"
        );
    }

    /// The walk is over the registry's own descriptors, so a real registry's view names every tool
    /// exactly once — no row dropped or doubled.
    #[test]
    fn the_view_lists_every_descriptor_the_registry_hands_out() {
        let cfg = Config::default();
        let dir = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::from_config(&cfg.tools, dir.path().to_path_buf());
        let described = registry.descriptors();
        let v = view(&cfg, &described);
        let names: Vec<String> = v.rows.iter().map(|r| r.name.clone()).collect();
        assert_eq!(names, registry.names());
        assert_eq!(v.registered, names.len());
        assert_eq!(v.offered, registry.advertised_names().len());
        assert!(
            v.bytes > 0,
            "a built-in registry has schemas to cost: {} offered",
            v.offered
        );
        assert!(
            v.offered > 0 && v.offered <= v.registered,
            "offered {} out of {}",
            v.offered,
            v.registered
        );
    }
}
