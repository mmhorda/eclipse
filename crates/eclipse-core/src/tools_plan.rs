//! `#657`: the `plan` tool — one list of steps, kept in the session, read back by every surface.
//!
//! The registry is every kind of act and not one of them held a plan, so compaction's only option
//! was to guess at one: `THREAD_WORDS` harvested lines that happened to contain "todo" or "still
//! need" into *Open Threads*, and the order was rebuilt from the last few messages each turn. On a
//! job with eight steps that is the difference between a list and a sample of sentences.
//!
//! This tool is deliberately the smallest thing that fixes that. It writes one row in the store the
//! session already owns — no file, no network, no process — which is also why it has no `Policy`
//! key in `ToolsConfig` and is registered unconditionally: a gate would have nothing to refuse, and
//! a new policy field is exactly what `#586`'s family of preset bugs invites. Hermes's todo tool is
//! registered the same way, and for the same reason.
//!
//! The rules live in [`crate::plans`], not here: this file parses arguments and renders the answer.
//! What it does *not* do is decide what a merge means or how many steps may be in progress, so
//! those two questions have one answer that a test can reach.

use crate::plans::{self, Plan, Status};
use crate::session::SessionStore;
use crate::tools::{CallScope, Tool, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};

/// The bytes a trimmed list of demoted ids spends saying how many were left out
/// (`, … 999 more)`), reserved before the ids are measured (`#2176`).
const DEMOTED_NOTICE_BYTES: usize = 16;

pub struct PlanTool {
    store: SessionStore,
    /// How many bytes of the list this tool will build (`#2014`). Set by the runtime from
    /// `tools.max_output_bytes`; the default keeps a tool built without one bounded.
    max_bytes: usize,
}

impl PlanTool {
    pub fn new(store: SessionStore) -> Self {
        Self {
            store,
            max_bytes: crate::tools::DEFAULT_OUTPUT_CAP,
        }
    }

    /// The answer's own byte cap, handed in by whoever knows the configured one (`#2014`).
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// The steps in an argument, or `None` when the caller wants to read.
    ///
    /// `items` absent is a read; `items: []` is a write that clears the plan. The two look alike in
    /// a diff of the arguments and are opposite in effect, so they are decided here once.
    fn parse_items(&self, args: &Value) -> Result<Option<Vec<crate::plans::Item>>, ToolError> {
        let Some(raw) = args.get("items") else {
            return Ok(None);
        };
        let list = raw.as_array().ok_or_else(|| {
            ToolError::InvalidArgs(
                "`items` must be a list of steps, or left out to read".to_string(),
            )
        })?;
        let mut items = Vec::with_capacity(list.len());
        for (index, entry) in list.iter().enumerate() {
            let position = index + 1;
            let object = entry.as_object().ok_or_else(|| {
                ToolError::InvalidArgs(format!("item {position} is not an object"))
            })?;
            let text = |key: &str| -> Result<String, ToolError> {
                match object.get(key) {
                    Some(Value::String(s)) => Ok(s.clone()),
                    Some(_) => Err(ToolError::InvalidArgs(format!(
                        "item {position}: `{key}` must be a string"
                    ))),
                    None if key == "content" => Ok(String::new()),
                    None => Ok(String::new()),
                }
            };
            let id = text("id")?;
            let content = text("content")?;
            let status = match object.get("status") {
                None | Some(Value::Null) => Status::Pending,
                Some(Value::String(word)) => Status::parse(word).ok_or_else(|| {
                    ToolError::InvalidArgs(format!(
                        "item {position} (`{id}`): `{word}` is not a status; use `pending`, \
                         `in_progress`, `done` or `cancelled`"
                    ))
                })?,
                Some(_) => {
                    return Err(ToolError::InvalidArgs(format!(
                        "item {position}: `status` must be a word"
                    )))
                }
            };
            let parent = match object.get("parent") {
                None | Some(Value::Null) => None,
                Some(Value::String(p)) if p.trim().is_empty() => None,
                Some(Value::String(p)) => Some(p.clone()),
                Some(_) => {
                    return Err(ToolError::InvalidArgs(format!(
                        "item {position}: `parent` must be the id of another step"
                    )))
                }
            };
            items.push(crate::plans::Item {
                id,
                content,
                status,
                parent,
            });
        }
        Ok(Some(items))
    }

    fn render(&self, plan: &Plan, demoted: &[String]) -> String {
        let counts = plan.counts();
        let (finished, total) = plan.progress();
        let mut header = format!("plan {finished}/{total}");
        match plan.current() {
            Some(current) => header.push_str(&format!(" · next {}", current.id)),
            None if total > 0 => header.push_str(" · none in progress"),
            None => {}
        }
        if plan.items.is_empty() {
            header.push_str("\n(no steps)");
        }
        let revision = format!(
            "\nrevision {} · {} pending, {} in progress, {} done, {} cancelled",
            plan.revision, counts.pending, counts.in_progress, counts.done, counts.cancelled
        );
        // `#2176`: what the steps must not eat is measured, not guessed. The header, the demoted
        // ids and the revision line are added *after* the steps, so their real bytes come out of
        // the budget first; `PLAN_TAIL_BYTES` reserved a flat 512, which a long demoted list and a
        // small `max_bytes` both overflowed, and the registry then cut the revision line off.
        let mut tail = String::new();
        if !demoted.is_empty() {
            let lead = format!(
                "\nonly one step can be `in_progress`: {} demoted to `pending` (",
                if demoted.len() == 1 {
                    "it was"
                } else {
                    "they were"
                }
            );
            // The ids are the unbounded half of this notice, so the notice may take a quarter of
            // the answer at most: the step list is what the tool is for, and the ids that do not
            // fit are counted instead of printed (`#2176`).
            let room = (self.max_bytes / 4).saturating_sub(lead.len() + DEMOTED_NOTICE_BYTES);
            let mut listed = String::new();
            let mut kept = 0;
            for id in demoted {
                let extra = id.len() + usize::from(!listed.is_empty()) * 2;
                if listed.len() + extra > room {
                    break;
                }
                if !listed.is_empty() {
                    listed.push_str(", ");
                }
                listed.push_str(id);
                kept += 1;
            }
            if kept < demoted.len() {
                listed.push_str(&format!(", … {} more", demoted.len() - kept));
            }
            tail.push_str(&lead);
            tail.push_str(&listed);
            tail.push(')');
        }
        // The panel a surface draws is its own business; this is the list a model reads back,
        // so it is one line per step with the status in one column.
        let room = self
            .max_bytes
            .saturating_sub(header.len() + tail.len() + revision.len());
        let mut steps = String::new();
        for item in &plan.items {
            let mut line = format!("\n{} {} {}", item.status.mark(), item.id, item.content);
            if let Some(parent) = &item.parent {
                line.push_str(&format!(" (in {parent})"));
            }
            steps.push_str(&line);
            // `#2014`/`#2176`: stop formatting at the room the header and the tail leave, so a
            // plan of two hundred long items is never built in full to be cut afterwards.
            if steps.len() > room {
                crate::tools::cap_lines(&mut steps, room);
                break;
            }
        }
        let mut out = header;
        out.push_str(&steps);
        out.push_str(&tail);
        out.push_str(&revision);
        out
    }
}

#[async_trait]
impl Tool for PlanTool {
    fn name(&self) -> &str {
        "plan"
    }

    fn description(&self) -> &str {
        "Keep the list of steps for the job in hand: what is left, in what order, and which step \
         is being done now. Call it with `items` to write, or omit `items` to read the list back. \
         List order is priority; exactly one step may be `in_progress` (a second is demoted to \
         `pending` and the result says which); `merge: true` patches steps by `id` instead of \
         replacing the whole list; `parent` puts a step inside a phase. Statuses: pending, \
         in_progress, done, cancelled. On a job with many parts, write one item per part so none \
         is silently dropped, and keep the list current as you go — it is what survives a \
         compaction."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "items":{"type":"array","description":"The whole list, in priority order. Omit to read. An empty list clears the plan.","items":{"type":"object","properties":{
                "id":{"type":"string","description":"A short unique id for the step, for example `#550` or `tests`. A merge patches by this."},
                "content":{"type":"string","description":"What the step is, in one line."},
                "status":{"type":"string","description":"pending, in_progress, done or cancelled. Default pending."},
                "parent":{"type":"string","description":"The id of the phase this step belongs to, if any."}
            },"required":["id","content"]}},
            "merge":{"type":"boolean","description":"Patch the steps named by `id` and append the new ones, instead of replacing the list. Default false."}
        }})
    }

    /// A plan writes one row in the session's own store and nothing else, so there is nothing to
    /// ask about. The policy is `allow` for the same reason; this makes the answer explicit.
    fn needs_approval(&self, _args: &Value) -> bool {
        false
    }

    fn describe_call(&self, args: &Value) -> String {
        match args.get("items").and_then(Value::as_array) {
            Some(items) => format!("plan · {} step(s)", items.len()),
            None => "plan · read".to_string(),
        }
    }

    /// A plan belongs to a session and only a run knows which one, so every dispatch arrives
    /// through [`Self::call_scoped`]. This form exists because the trait requires it: answering the
    /// question with an empty session would write a plan nobody can find.
    async fn call(&self, _args: Value) -> Result<String, ToolError> {
        Err(ToolError::Failed(
            "`plan` keeps a list per session, and this call names none".to_string(),
        ))
    }

    async fn call_scoped(&self, args: Value, scope: &CallScope<'_>) -> Result<String, ToolError> {
        let session = scope.run.session.clone();
        let Some(incoming) = self.parse_items(&args)? else {
            return match self.store.plan(&session).map_err(failed)? {
                Some(plan) => Ok(self.render(&plan, &[])),
                None => Ok(
                    "no plan in this session yet — call `plan` with `items` to write the steps"
                        .to_string(),
                ),
            };
        };
        // Refused before anything is written: a list with an empty step is a list that cannot be
        // worked, and a write that half-landed would leave the previous plan gone.
        plans::validate(&incoming).map_err(ToolError::InvalidArgs)?;
        // `#1371`: `as_bool().unwrap_or(false)` read every wrong type as `false`, so `"merge":
        // "true"` — a string a model writes as readily as a boolean — replaced the plan instead of
        // patching it, and said nothing. Present-and-not-a-boolean is a refused argument now;
        // absent and `null` both still mean "not given".
        let merge = match args.get("merge") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(merge)) => *merge,
            Some(_) => {
                return Err(ToolError::InvalidArgs(
                    "`merge` is `true` or `false`, not a string or a number — and left out it \
                     defaults to false, replacing the whole list"
                        .to_string(),
                ))
            }
        };
        let written = {
            // `#2017`: the read and the write are two locked calls of their own, so a second merge
            // could read the plan as it was before the first one wrote and drop its steps. The lock
            // is held across both, and dropped before the answer is built.
            let lock = self.store.plan_lock(&session);
            let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
            let existing = self.store.plan(&session).map_err(failed)?;
            let mut items = match (merge, existing) {
                (true, Some(plan)) => plans::merge(&plan.items, &incoming),
                // A merge against no plan is a write: there is nothing to patch.
                _ => incoming,
            };
            let demoted = plans::one_in_progress(&mut items);
            let revision = self.store.set_plan(&session, &items).map_err(failed)?;
            (Plan { revision, items }, demoted)
        };
        let (plan, demoted) = written;
        Ok(self.render(&plan, &demoted))
    }
}

fn failed(error: crate::error::Error) -> ToolError {
    ToolError::Failed(format!("{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{AllowAll, RunScope, ToolRegistry};

    struct Fixture {
        _dir: tempfile::TempDir,
        store: SessionStore,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        Fixture { _dir: dir, store }
    }

    async fn call(store: SessionStore, args: Value) -> Result<String, ToolError> {
        let tool = PlanTool::new(store);
        let registry = ToolRegistry::new(4096);
        let run = RunScope::new("s1");
        let scope = CallScope {
            approver: &AllowAll,
            run: &run,
            registry: &registry,
            call_id: None,
            authority: Default::default(),
        };
        tool.call_scoped(args, &scope).await
    }

    #[tokio::test]
    async fn a_write_then_a_read_gives_the_same_list_back() {
        let f = fixture();
        let out = call(
            f.store.clone(),
            json!({"items":[
                {"id":"a","content":"read the audit","status":"done"},
                {"id":"b","content":"fix the writer","status":"in_progress"},
                {"id":"c","content":"release"}
            ]}),
        )
        .await
        .unwrap();
        assert!(out.starts_with("plan 1/3 · next b"), "{out}");
        assert!(out.contains("[x] a read the audit"), "{out}");
        assert!(out.contains("[~] b fix the writer"), "{out}");
        assert!(out.contains("[ ] c release"), "{out}");
        assert!(
            out.contains("revision 1 · 1 pending, 1 in progress, 1 done, 0 cancelled"),
            "{out}"
        );

        let read = call(f.store.clone(), json!({})).await.unwrap();
        assert_eq!(
            read, out,
            "a read must be the same list a write answered with, revision included"
        );
    }

    /// `#1371`: a `merge` that is present and is not a boolean is refused, not read as `false`.
    ///
    /// A model writes `"merge": "true"` as readily as `true`, and the coercion silently turned that
    /// into a replace — the plan the caller meant to patch was gone, and the answer said nothing
    /// about it.
    #[tokio::test]
    async fn a_merge_that_is_not_a_boolean_is_refused_instead_of_read_as_false() {
        let f = fixture();
        call(
            f.store.clone(),
            json!({"items":[{"id":"a","content":"one"},{"id":"b","content":"two"}]}),
        )
        .await
        .unwrap();
        for wrong in [
            json!({"items":[{"id":"c","content":"three"}],"merge":"true"}),
            json!({"items":[{"id":"c","content":"three"}],"merge":1}),
        ] {
            let err = call(f.store.clone(), wrong.clone())
                .await
                .expect_err("a wrong type is a wrong argument");
            assert!(err.to_string().contains("`merge`"), "{err}");
        }
        let read = call(f.store.clone(), json!({})).await.unwrap();
        assert!(
            read.contains("a one") && read.contains("b two"),
            "a refused call writes nothing: {read}"
        );

        // The two forms that do mean something still do: `true` patches, `null` is not given.
        let patched = call(
            f.store.clone(),
            json!({"items":[{"id":"b","content":"two","status":"done"}], "merge": true}),
        )
        .await
        .unwrap();
        assert!(
            patched.contains("a one"),
            "a patch keeps its siblings: {patched}"
        );
        assert!(patched.contains("[x] b two"), "{patched}");

        let replaced = call(
            f.store.clone(),
            json!({"items":[{"id":"z","content":"zed"}], "merge": null}),
        )
        .await
        .unwrap();
        assert!(
            !replaced.contains("a one"),
            "`null` is an argument that was not given: {replaced}"
        );
    }

    #[tokio::test]
    async fn every_write_bumps_the_revision_so_two_surfaces_can_tell() {
        let f = fixture();
        call(
            f.store.clone(),
            json!({"items":[{"id":"a","content":"one"}]}),
        )
        .await
        .unwrap();
        let second = call(
            f.store.clone(),
            json!({"items":[{"id":"a","content":"one","status":"done"}]}),
        )
        .await
        .unwrap();
        assert!(second.contains("revision 2"), "{second}");
    }

    #[tokio::test]
    async fn a_merge_patches_by_id_and_keeps_the_order() {
        let f = fixture();
        call(
            f.store.clone(),
            json!({"items":[
                {"id":"a","content":"first"},
                {"id":"b","content":"second"},
                {"id":"c","content":"third"}
            ]}),
        )
        .await
        .unwrap();
        let out = call(
            f.store.clone(),
            json!({"merge":true,"items":[{"id":"b","content":"second, done","status":"done"}]}),
        )
        .await
        .unwrap();
        assert!(out.contains("[x] b second, done"), "{out}");
        let order: Vec<&str> = out
            .lines()
            .filter(|l| l.starts_with('['))
            // `[x] id content` — the mark is three characters and a space, so the id starts at 4.
            .map(|l| l[4..].split_whitespace().next().unwrap())
            .collect();
        assert_eq!(order, ["a", "b", "c"], "b is still second: {out}");
        assert!(out.contains("plan 1/3"), "{out}");
    }

    #[tokio::test]
    async fn two_steps_in_progress_are_normalised_and_the_result_says_so() {
        let f = fixture();
        let out = call(
            f.store.clone(),
            json!({"items":[
                {"id":"a","content":"first","status":"in_progress"},
                {"id":"b","content":"second","status":"in_progress"}
            ]}),
        )
        .await
        .unwrap();
        assert!(out.contains("only one step can be `in_progress`"), "{out}");
        assert!(out.contains("demoted to `pending` (b)"), "{out}");
        assert!(out.contains("[ ] b second"), "{out}");
        assert!(out.contains("1 pending, 1 in progress"), "{out}");
    }

    #[tokio::test]
    async fn a_step_with_no_content_is_refused_and_the_list_is_untouched() {
        let f = fixture();
        call(
            f.store.clone(),
            json!({"items":[{"id":"a","content":"the real plan"}]}),
        )
        .await
        .unwrap();
        let refused = call(
            f.store.clone(),
            json!({"items":[{"id":"x","content":"ok"},{"id":"y","content":"   "}]}),
        )
        .await
        .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "invalid arguments: item 2 (`y`) has no `content`; a step with nothing to do cannot be \
             done or dropped"
        );
        let read = call(f.store.clone(), json!({})).await.unwrap();
        assert!(read.contains("a the real plan"), "{read}");
        assert!(!read.contains(" x "), "nothing was written: {read}");
        assert!(
            read.contains("revision 1"),
            "and the revision did not move: {read}"
        );
    }

    #[tokio::test]
    async fn an_unknown_status_names_the_word_and_the_ones_to_use() {
        let f = fixture();
        let refused = call(
            f.store.clone(),
            json!({"items":[{"id":"a","content":"x","status":"blocked"}]}),
        )
        .await
        .unwrap_err();
        assert!(
            refused.to_string().contains("`blocked` is not a status"),
            "{refused}"
        );
        assert!(
            refused
                .to_string()
                .contains("`pending`, `in_progress`, `done` or `cancelled`"),
            "{refused}"
        );
    }

    #[tokio::test]
    async fn an_empty_list_clears_the_plan() {
        let f = fixture();
        call(
            f.store.clone(),
            json!({"items":[{"id":"a","content":"one"}]}),
        )
        .await
        .unwrap();
        let out = call(f.store.clone(), json!({"items":[]})).await.unwrap();
        assert!(out.starts_with("plan 0/0"), "{out}");
        assert!(out.contains("(no steps)"), "{out}");
        assert!(out.contains("revision 2"), "{out}");
    }

    #[tokio::test]
    async fn a_session_with_no_plan_says_so_rather_than_inventing_one() {
        let f = fixture();
        let out = call(f.store.clone(), json!({})).await.unwrap();
        assert_eq!(
            out,
            "no plan in this session yet — call `plan` with `items` to write the steps"
        );
    }

    #[tokio::test]
    async fn a_phase_is_a_step_and_its_children_name_it() {
        let f = fixture();
        let out = call(
            f.store.clone(),
            json!({"items":[
                {"id":"writer","content":"the writer cluster","status":"in_progress"},
                {"id":"#535","content":"array header ends a section","parent":"writer"}
            ]}),
        )
        .await
        .unwrap();
        assert!(
            out.contains("#535 array header ends a section (in writer)"),
            "{out}"
        );
    }

    /// `#2014`: a plan of many long steps used to be built in full and then cut by the caller's cap,
    /// mid-line. The cap is the tool's own now, on a line boundary, and the summary survives it.
    #[tokio::test]
    async fn a_long_plan_is_capped_where_it_is_built() {
        let f = fixture();
        let tool = PlanTool::new(f.store.clone()).with_max_bytes(2048);
        let registry = ToolRegistry::new(4096);
        let run = RunScope::new("s1");
        let scope = CallScope {
            approver: &AllowAll,
            run: &run,
            registry: &registry,
            call_id: None,
            authority: Default::default(),
        };
        let items: Vec<Value> = (0..40)
            .map(|i| json!({"id": format!("s{i}"), "content": "x".repeat(60)}))
            .collect();
        let out = tool
            .call_scoped(json!({ "items": items }), &scope)
            .await
            .unwrap();
        assert!(out.len() <= 2048, "{} bytes: {out}", out.len());
        assert!(
            out.contains("\n[output truncated]\n"),
            "the cut is named, on its own line: {out}"
        );
        assert!(
            out.contains("revision 1 · 40 pending"),
            "the summary is not the part that gets cut: {out}"
        );
        assert!(out.contains("[ ] s0 "), "the first steps are kept: {out}");
    }

    /// `#2176`: the header, the demoted ids and the revision line are appended after the steps, so
    /// a flat reservation for them let a long demoted list push the answer past `max_bytes` and the
    /// registry then cut the revision line off. Their real bytes come out of the budget now, and
    /// the ids that do not fit are counted instead of printed.
    #[tokio::test]
    async fn a_plan_with_a_long_demoted_list_still_fits_the_cap() {
        let f = fixture();
        let tool = PlanTool::new(f.store.clone()).with_max_bytes(700);
        let registry = ToolRegistry::new(4096);
        let run = RunScope::new("s1");
        let scope = CallScope {
            approver: &AllowAll,
            run: &run,
            registry: &registry,
            call_id: None,
            authority: Default::default(),
        };
        let items: Vec<Value> = (0..40)
            .map(|i| {
                json!({
                    "id": format!("demoted-step-{i:02}"),
                    "content": "y".repeat(40),
                    "status": "in_progress"
                })
            })
            .collect();
        let out = tool
            .call_scoped(json!({ "items": items }), &scope)
            .await
            .unwrap();
        assert!(out.len() <= 700, "{} bytes: {out}", out.len());
        assert!(
            out.contains("revision 1 ·"),
            "the revision line is not the part that gets cut: {out}"
        );
        assert!(
            out.contains("more)"),
            "the ids that did not fit are counted, not dropped silently: {out}"
        );
    }

    /// `#2017`: two merges at once must both land. `plan` and `set_plan` are two locked calls of the
    /// store, so without a lock across them the second merge read the plan as it was before the first
    /// wrote and dropped the steps it had just added.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_merges_at_once_keep_both_sets_of_steps() {
        let f = fixture();
        call(
            f.store.clone(),
            json!({"items":[{"id":"alpha","content":"the plan that exists"}]}),
        )
        .await
        .unwrap();
        let one = tokio::spawn(call(
            f.store.clone(),
            json!({"merge":true,"items":[{"id":"bravo","content":"merged once"}]}),
        ));
        let two = tokio::spawn(call(
            f.store.clone(),
            json!({"merge":true,"items":[{"id":"charlie","content":"merged twice"}]}),
        ));
        one.await.unwrap().unwrap();
        two.await.unwrap().unwrap();
        let read = call(f.store.clone(), json!({})).await.unwrap();
        for id in ["alpha", "bravo", "charlie"] {
            assert!(read.contains(id), "step `{id}` was lost: {read}");
        }
        assert!(read.contains("3 pending"), "{read}");
    }
}
