//! The composer's verbs, executed on the server (`#254`).
//!
//! A line the table serves for `Front::Web` never reaches the model. `chat()` parses it first and
//! this module answers it: one row in the transcript, no turn, no tokens, and nothing written to
//! the session store except the one column a verb names (`/archive`'s flag).
//!
//! Three rules hold it together. **One implementation.** A verb that changes something calls the
//! same `apply_*` function its API route calls — `/model` and the picker are one function, so a
//! pick in one shows in the other. **The table decides what exists.** Nothing here names a command
//! that `COMMANDS` does not mark `Web`; a word this module has no arm for is a bug the table's own
//! test cannot see, so the `other` arm says so instead of guessing. **A refusal is a row too.**
//! `/resume` in the browser says where it lives rather than becoming a question about resuming.

use crate::app::{apply_model, apply_reasoning, apply_setting, AppState, Stopped};
use eclipse_core::commands::{self, Command, Front};

/// What a served command answers with: the row, whether it is a refusal, and whether the page
/// should forget the session it is holding (only `/new` does).
#[derive(Debug, Clone)]
pub struct Answer {
    pub text: String,
    pub refused: bool,
    pub clear_session: bool,
    /// `Some` when the answer changed `/yolo`, so the page can paint the state the server is in
    /// rather than remembering what was typed (#285). `None` is "nothing to say about it".
    pub yolo: Option<bool>,
}

impl Answer {
    fn said(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            refused: false,
            clear_session: false,
            yolo: None,
        }
    }

    pub(crate) fn refused(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            refused: true,
            clear_session: false,
            yolo: None,
        }
    }
}

/// The composer's `!` lines, refused (`#283`).
///
/// **The decision, taken on the issue and not to be re-opened by a patch: there is no `!command` in
/// the browser.** `bang::Surface` has no `Web` variant for this reason — a bang exists on the
/// promise that a person is typing *and watching*, and this surface is one shared token, one
/// machine, and whoever holds the token. So the line is not run.
///
/// It is not forwarded either, which is what an unhandled line does today. Forwarding quietly
/// redefines the keystroke: `!ls` would become a prompt the model may answer by calling `shell`,
/// so the person would be approving a command they thought they had already typed. Refusing says
/// what happened, in one row, and runs nothing.
///
/// The rule is `bang::parse`'s: a leading `!` after indentation. `!!x` is a bang too — the terminal
/// hands `!x` to the shell, because `!!` is history expansion and the extra bang is what the typist
/// meant. Anything else (`fix it!`, `a ! b`) is prose and reaches the model as it always did.
///
/// `#813`: the page has a terminal of its own now, so the refusal can name it — but only when
/// `[web] terminal` turned it on. A sentence that points at a `>_` button the row does not
/// carry sends the reader looking for the wrong thing, which is how a correct refusal gets
/// read as a bug.
pub fn bang_refusal(line: &str, terminal: bool) -> Option<Answer> {
    if !line.trim_start().starts_with('!') {
        return None;
    }
    let tail = if terminal {
        "Type it in the terminal below the composer (the `>_` button), or send it without the \
         `!` to ask about it."
    } else {
        "Type it in the terminal, or send it without the `!` to ask about it. This dashboard \
         draws no terminal: `web.terminal = true` turns it on."
    };
    Some(Answer::refused(format!(
        "`!command` runs a shell in a terminal and nowhere else — nothing was run here. A `!` line \
         is refused rather than sent on, because sending it would turn \"run this\" into \"ask the \
         model about this\". {tail}"
    )))
}

/// The provider step of a front's model menu (`#1095`): `(id, what the row says)`.
///
/// `providers_all` is what the dashboard's menu and the terminal's `/model` draw (`#959`,
/// `#718`): one row per **endpoint**, named after the route a person would call the server,
/// with every lane on that box folded into the row's label. A list of route names instead
/// turned `aux` and `pc1` — two lanes on the endpoint `default` already serves — into
/// providers of their own, with the same model list under each: a question with one answer.
pub fn providers_on(agent: &eclipse_core::runtime::Agent) -> Vec<(String, String)> {
    agent
        .providers_all()
        .into_iter()
        .map(|p| {
            let said = p.lanes_line();
            (p.name, said)
        })
        .collect()
}

/// What `route`'s endpoint says it serves, for a front drawing a `models` step (`#1095`).
///
/// `agent` rather than `st`: a bot lane changes the model of *its own* agent, never the
/// dashboard's, and taking the agent as a parameter is what makes that impossible to get
/// wrong (`/model` used to move the human's agent from a chat).
pub async fn models_on(
    agent: &eclipse_core::runtime::Agent,
    route: Option<&str>,
) -> Result<Vec<String>, String> {
    agent
        .list_models_for(route)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Choose `model` (and, before it, the route that will serve it) on `agent` (`#1095`).
///
/// The route goes first because a model name is validated against the endpoint that will
/// serve it — `apply_model`'s order (`#641`), stated here for a front that draws the two
/// steps itself.
pub async fn pick_model(
    agent: &eclipse_core::runtime::Agent,
    model: &str,
    route: Option<&str>,
) -> Result<String, String> {
    let model = model.trim();
    if model.is_empty() {
        return Err("model is empty".to_string());
    }
    if let Some(name) = route.filter(|n| !n.trim().is_empty()) {
        agent.set_route(Some(name)).map_err(|e| e.to_string())?;
    }
    agent
        .set_model(Some(model.to_string()))
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "model: {model} — the next turn uses it; config.toml is not touched"
    ))
}

/// The agent a conversation's turns run on: the bot's when it has one, the dashboard's otherwise.
///
/// The same resolution `/compress` and every run use (`#573`), asked here by the one verb that used
/// to skip it (`#1437`).
fn conversation_agent(
    st: &AppState,
    session: Option<&str>,
) -> Result<std::sync::Arc<eclipse_core::runtime::Agent>, String> {
    match session.filter(|id| !id.is_empty()) {
        Some(id) => st
            .agent_for(id)?
            .ok_or_else(|| crate::app::unconfigured(st)),
        None => st.agent().ok_or_else(|| crate::app::unconfigured(st)),
    }
}

/// Whether this is the dashboard's own agent rather than a bot's — the one `/model` always meant.
fn is_dashboards_own(st: &AppState, agent: &std::sync::Arc<eclipse_core::runtime::Agent>) -> bool {
    st.agent()
        .map(|own| std::sync::Arc::ptr_eq(&own, agent))
        .unwrap_or(false)
}

/// Run one command and answer it. `front` is what to call the interface in a sentence: the
/// dashboard and the Telegram lane run this same function (`#1095`), and `/help` lists what the
/// front that asked actually has. `arg` is the text after the word, trimmed, exactly as `parse`
/// gives it; `session` is the session the front is holding, if any.
pub async fn serve(
    st: &AppState,
    front: Front,
    command: &Command,
    arg: &str,
    session: Option<&str>,
) -> Answer {
    let arg = arg.trim();
    match command.name {
        // The table's own words, for this front: no `!command` line, because the dashboard has no
        // bang.
        "/help" => Answer::said(commands::help(front)),
        // The dashboard has no session until a message arrives, so this is a promise rather than a
        // switch: the page drops the id it holds and the next turn opens a new one.
        "/new" => Answer {
            text: "a new session starts with the next message".to_string(),
            refused: false,
            clear_session: true,
            yolo: None,
        },
        "/id" => Answer::said(match session.filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None => "(none yet — the next message opens one)".to_string(),
        }),
        // No provider is not "no model": the read-out says why, in the refusal colour, the way
        // `/reasoning` does — a dashboard started without a config is exactly when someone is
        // looking for what is missing.
        "/model" if st.agent().is_none() => Answer::refused(crate::app::unconfigured(st)),
        "/model" => match arg.is_empty() {
            true => Answer::said(model_readout(st)),
            // `#1437`: *whose* model this moves is the conversation's question, not the process's.
            // A `/model` typed in a `bot:<name>` tab posts to `/api/chat` with the bot's session id,
            // and `apply_model` takes `st.agent()` — so the person's own model moved while the bot
            // kept its own, and "the next turn uses it" was false in the very conversation it was
            // drawn in. The Telegram lane special-cases this exact line; the bot tab did not.
            false => match conversation_agent(st, session) {
                Ok(agent) if !is_dashboards_own(st, &agent) => {
                    match pick_model(&agent, arg, None).await {
                        Ok(said) => Answer::said(said),
                        Err(why) => Answer::refused(why),
                    }
                }
                Ok(_) => match apply_model(st, Some(arg.to_string()), None).await {
                    Ok(answer) => Answer::said(format!(
                        "model: {} (the next turn uses it; config.toml is not touched)",
                        answer["model"].as_str().unwrap_or("?")
                    )),
                    Err((_, why)) => Answer::refused(why),
                },
                // A bot that is declared and broken, or gone from `[bots]`: nothing here can move,
                // and the refusal is the one `agent_for` wrote. Silently moving the person's agent
                // instead is exactly the bug.
                Err(why) => Answer::refused(why),
            },
        },
        // `#172`: a goal is a row the runtime judges at the end of every turn, so the gateway can
        // carry it with the tab closed — the sweeper starts the next turn when the row says
        // another one is owed.
        "/goal" => match session.filter(|s| !s.is_empty()) {
            Some(id) => {
                let now = eclipse_core::session::now_ms() as i64;
                match eclipse_core::goals::manage(&st.store, id, arg, now) {
                    Ok(said) => Answer::said(said),
                    Err(why) => Answer::refused(format!("{why:#}")),
                }
            }
            None => Answer::said(
                "no session yet — send a message first, then `/goal <text>` sets a standing goal \
                 for it",
            ),
        },
        // `#173`: the gateway owns this timer, and the row says so — a loop started here keeps
        // ticking with the tab closed, which is the opposite of the terminal's rule.
        "/loop" => match crate::loops_gateway::manage(st, session, arg) {
            Ok(said) => Answer::said(said),
            Err(why) => Answer::refused(why),
        },
        "/reasoning" => match arg.is_empty() {
            true => Answer::said(reasoning_readout(st)),
            false => {
                let level = if arg == "default" {
                    None
                } else {
                    Some(arg.to_string())
                };
                match apply_reasoning(st, level).await {
                    Ok(answer) => Answer::said(reasoning_line(&answer)),
                    Err((_, why)) => Answer::refused(why),
                }
            }
        },
        // `#285`: the dashboard owns the switch now, and the answer is `Yolo::apply`'s sentence —
        // the same words the terminal prints, because the wording lives in `eclipse-core` where
        // both fronts read it. The page paints from the flag, not from what was typed.
        "/yolo" => match st.yolo.apply(arg) {
            Ok(mut said) => {
                // The state sentence stays `Yolo::apply`'s, word for word. The count is the extra
                // fact a browser owes the person who was not looking at every card (#285).
                let unasked = st.unasked.load(std::sync::atomic::Ordering::Relaxed);
                if unasked > 0 {
                    said.push_str(&format!(
                        "\n\n{} tool call(s) have run in this dashboard without a card.",
                        unasked
                    ));
                }
                Answer {
                    yolo: Some(st.yolo.on()),
                    ..Answer::said(said)
                }
            }
            Err(why) => Answer::refused(why),
        },
        "/status" => Answer::said(status_readout(st, session)),
        "/settings" => Answer::said(settings_readout(st)),
        "/set" => {
            let Some((key, value)) = split_set(arg) else {
                return Answer::refused("usage: /set <key> <value> — the keys are in /settings");
            };
            match apply_setting(st, key, Some(value)).await {
                Ok(setting) => {
                    let k = setting["key"].as_str().unwrap_or(key);
                    let secret = setting["secret"].as_bool().unwrap_or(false);
                    let shown = if secret {
                        "(set)"
                    } else {
                        setting["value"].as_str().unwrap_or("(not set)")
                    };
                    let applies = setting["applies"].as_str().unwrap_or("next run");
                    let mut text = format!("{k} = {shown} — written; {applies}");
                    if let Some(err) = setting["reload_error"].as_str() {
                        text.push_str(&format!(
                            " (live reload failed; previous runtime kept: {err})"
                        ));
                    }
                    Answer::said(text)
                }
                Err((_, why)) => Answer::refused(why),
            }
        }
        "/cron" => Answer::said(cron_readout(st)),
        // The dashboard has no `/bg`, no registry of its own and no composer to return to: the
        // table refuses it before this module is asked. This arm is what `/compress` is for.
        // `#573`: the session's own agent, so `/compress` in a `bot:<name>` conversation compacts
        // that bot's context rather than setting a flag on the human's agent that never runs it.
        "/compress" => {
            let agent = match session {
                Some(id) => st.agent_for(id),
                // No session yet: nothing to compact, and the dashboard's agent is what the next
                // turn will run on.
                None => Ok(st.agent()),
            };
            match agent {
                Ok(Some(agent)) => {
                    agent.compress_now();
                    Answer::said(
                        "compacting: the older turns are replaced with the handoff on the next request",
                    )
                }
                Ok(None) => Answer::refused(crate::app::unconfigured(st)),
                Err(why) => Answer::refused(why),
            }
        }
        // `#240`: the open session out of the list, `list` for the ones already filed, `off` to
        // put this one back. The store call is the CLI's `set_archived`, and the sentence names
        // what did *not* change — the messages, the search — because that is the difference
        // between this and the `delete` three pixels below it in the menu.
        "/archive" => {
            let store = st.store.clone();
            match arg {
                "list" => match store.list_with_archived() {
                    // A store that cannot answer is not an empty archive. `unwrap_or_default()`
                    // would turn a locked database into "nothing is archived: every session is in
                    // the list" — a claim about the archive made from no data, and the one person
                    // who could tell it was wrong is the one who filed something.
                    Err(e) => Answer::refused(format!("cannot read the archive: {e}")),
                    Ok(listed) => {
                        let filed: Vec<_> = listed.iter().filter(|s| s.archived).collect();
                        if filed.is_empty() {
                            Answer::said("nothing is archived: every session is in the list")
                        } else {
                            let mut out = format!(
                                "{} archived session(s) — out of the list, still in the find box:",
                                filed.len()
                            );
                            for s in filed {
                                out.push_str(&format!("\n{} · {}", s.id, s.label()));
                            }
                            Answer::said(out)
                        }
                    }
                },
                "off" => match session.filter(|id| !id.is_empty()) {
                    None => Answer::refused("no session is open yet: there is nothing to put back"),
                    Some(id) => match store.set_archived(id, false) {
                        Ok(()) => Answer::said(format!(
                            "{id} is back in the list, and a prune may take it again"
                        )),
                        Err(e) => Answer::refused(e.to_string()),
                    },
                },
                "" => match session.filter(|id| !id.is_empty()) {
                    None => Answer::refused("no session is open yet: the next message opens one"),
                    Some(id) => match store.set_archived(id, true) {
                        Ok(()) => Answer::said(format!(
                            "{id} is out of the list and still in the find box — `/archive off` \
                             puts it back"
                        )),
                        Err(e) => Answer::refused(e.to_string()),
                    },
                },
                other => Answer::refused(format!("/archive takes `list` or `off`, not {other:?}")),
            }
        }
        // `#645`: the word the dashboard had no way to say. A run belongs to the server, so the
        // cancellation is the same one `POST /api/runs/:id/cancel` performs on the stream's own
        // token — the composer cannot name a run id, and should not have to.
        "/stop" => {
            let stopped = session
                .filter(|id| !id.is_empty())
                .map_or(Stopped::default(), |id| {
                    crate::app::cancel_session_runs(st, id)
                });
            // `#646`: queued words go with the run they were queued for — a stopped run has no
            // next boundary, and saying so is the difference between "dropped" and "lost".
            let queued = match stopped.steers {
                0 => String::new(),
                1 => ", and the 1 message queued for it was dropped".to_string(),
                n => format!(", and the {n} messages queued for it were dropped"),
            };
            match stopped.runs {
                0 => Answer::said("nothing is running"),
                1 => Answer::said(format!(
                    "stopping the run in flight — the turn ends where it is{queued}"
                )),
                n => Answer::said(format!("stopping {n} runs in flight{queued}")),
            }
        }
        // Unreachable while the table and this module agree: `Front::Web` is only marked on names
        // with an arm above. Said plainly rather than invented, because a silent no is what this
        // change exists to remove.
        other => Answer::refused(format!(
            "{other} has no implementation in {} — that is a bug, not a refusal",
            front.place()
        )),
    }
}

/// `/set <key> <value>`: the key, then everything after it. Split at the first space, not the last,
/// because a value may contain one (`/set provider.system_prompt be brief`).
fn split_set(arg: &str) -> Option<(&str, &str)> {
    let (key, value) = arg.split_once(char::is_whitespace)?;
    let value = value.trim();
    (!key.is_empty() && !value.is_empty()).then_some((key, value))
}

fn model_readout(st: &AppState) -> String {
    let current = st.current_model().unwrap_or_else(|| "(none)".into());
    let configured = st.configured_model().unwrap_or_else(|| "(none)".into());
    format!(
        "model: {current} (configured: {configured}) — the picker in the stats row lists what the \
         endpoint serves"
    )
}

/// One line for the dial, in the words the submenu and `/reasoning` in a terminal already use.
fn reasoning_line(answer: &serde_json::Value) -> String {
    let effort = answer["effort"].as_str().unwrap_or("?");
    let detail = answer["effort_detail"].as_str().unwrap_or("");
    format!("effort: {effort} — {detail}")
}

fn reasoning_readout(st: &AppState) -> String {
    let Some(agent) = st.agent() else {
        return crate::app::unconfigured(st);
    };
    let report = agent.reasoning_report();
    let mut out = format!("effort: {} — {}", report.label, report.sentence());
    match agent.reasoning_control() {
        Some(eclipse_core::provider::Reasoning::Policy(policy)) => {
            let words = policy.vocabulary();
            if !words.is_empty() {
                out.push_str(&format!("\nthis route takes: {}", words.join(" · ")));
            }
        }
        Some(eclipse_core::provider::Reasoning::Off) => {
            out.push_str("\nno reasoning control on this model");
        }
        Some(eclipse_core::provider::Reasoning::Undeclared) => {
            out.push_str("\nthis backend declares no reasoning control");
        }
        None => {}
    }
    out
}

/// The numbers a person asks `/status` for, from what this process knows outside a turn: the ones
/// a *turn* reports (tokens, cache, wall) belong to the run, and the strip under the composer
/// already carries them.
fn status_readout(st: &AppState, session: Option<&str>) -> String {
    let model = st.current_model().unwrap_or_else(|| "(none)".into());
    let agent = st.agent();
    let window = agent.as_ref().map(|a| a.context_window()).unwrap_or(0);
    let mut out = format!(
        "model: {model}\ncontext window: {}",
        match window {
            0 => "not stated by the endpoint".to_string(),
            n => format!("{n} tokens"),
        }
    );
    if let Some(agent) = agent.as_ref() {
        out.push_str(&format!(
            "\neffort: {} — {}",
            agent.reasoning_report().label,
            agent.reasoning_report().sentence()
        ));
        out.push_str(&format!("\nmax iterations: {}", agent.max_iterations()));
    }
    out.push_str(&format!(
        "\nsession: {}",
        session.filter(|s| !s.is_empty()).unwrap_or("(none yet)")
    ));
    out
}

/// The provider the agent's chain starts on, in the words the picker's rows use (`#1463`).
///
/// `providers_on` is the list `/model` draws (`#1095`), so a card and the picker cannot name the
/// same endpoint two ways. The route in force is the chain's first hop; an agent built without a
/// chain names no route, and then the only row there is *is* what will answer.
pub fn provider_line(agent: &eclipse_core::runtime::Agent) -> String {
    let providers = providers_on(agent);
    let first = agent
        .route_infos()
        .into_iter()
        .next()
        .map(|route| route.name);
    let row = first
        .and_then(|name| providers.iter().find(|(id, _)| *id == name))
        .or_else(|| providers.first());
    match row {
        Some((_, label)) => label.clone(),
        None => "(no provider)".to_string(),
    }
}

/// Who answers a tool call that asks (`#1463`): the posture in force, in one word, and the scope
/// `/yolo` has widened it to.
///
/// `/status` reports the numbers a turn ran with, and this is the one fact neither it nor the model
/// picker states — while in a chat it is the fact a person has no way to see at all. `judge` is the
/// aux route (`#340`), which the agent itself knows; `auto` was decided by the config before the
/// session started, and `ask` is everything else. `/yolo` is the process switch (`#285`), so it is
/// named beside the word rather than replacing it: the config still says what the *next* process
/// will do.
pub fn approval_posture(st: &AppState, agent: &eclipse_core::runtime::Agent) -> String {
    let mut out = if agent.approval_judge() {
        "judge".to_string()
    } else if st
        .reload_config()
        .map(|cfg| cfg.cli.approval == eclipse_core::config::Approval::Auto)
        .unwrap_or(false)
    {
        "auto".to_string()
    } else {
        "ask".to_string()
    };
    if st.yolo.on() {
        out.push_str(" · every tool call runs without a card (/yolo)");
    }
    out
}

/// The facts a new conversation answers on, one per line (`#1463`): what `/status` reports, in the
/// order it reports it, plus the two the lane could never say — the provider, and the posture.
///
/// `agent` is the *bot's*, not the dashboard's: a chat answers on its own agent, and a card that
/// described the dashboard's model would be describing a machine the person is not talking to.
pub fn session_facts(
    st: &AppState,
    agent: &eclipse_core::runtime::Agent,
    session: Option<&str>,
) -> Vec<String> {
    let model = agent.model().unwrap_or_else(|| "(none)".to_string());
    let report = agent.reasoning_report();
    vec![
        format!("provider: {} · model: {model}", provider_line(agent)),
        // `0` is not a window: the endpoint stated none, and printing the number would read as one.
        format!(
            "context: {}",
            match agent.context_window() {
                0 => "not stated by the endpoint".to_string(),
                n => format!("{n} tokens"),
            }
        ),
        format!("effort: {} — {}", report.label, report.sentence()),
        format!("approvals: {}", approval_posture(st, agent)),
        format!("max iterations: {}", agent.max_iterations()),
        format!(
            "session: {}",
            session.filter(|s| !s.is_empty()).unwrap_or("(none yet)")
        ),
    ]
}

/// `/settings`: every key, its value and whether it is the default — the same rows
/// `GET /api/settings` serves, in the shape `eclipse config keys` prints.
fn settings_readout(st: &AppState) -> String {
    let cfg = match st.reload_config() {
        Ok(cfg) => cfg,
        Err(why) => return why,
    };
    let mut out = format!(
        "{} key(s), profile {}\n",
        cfg.settings().len(),
        cfg.profile_name()
    );
    for s in cfg.settings() {
        let shown = if s.secret {
            if s.value.is_some() {
                "(set)".to_string()
            } else {
                "(not set)".to_string()
            }
        } else {
            s.rendered()
        };
        out.push_str(&format!(
            "{} = {}{}\n",
            s.path(),
            shown,
            if s.is_default() { "  (default)" } else { "" }
        ));
    }
    out.push_str("\n/set <key> <value> writes one");
    out
}

/// `/cron`: the jobs the pane lists, in the shape `eclipse cron list` prints — name, schedule, next
/// fire, and how the last run ended.
///
/// The clock face comes from `cron::local_parts`, the same call the terminal's table makes; the
/// relative "in 3h 10m" the terminal adds is left out rather than reimplemented here, because a
/// second humaniser is a second thing that can say a different time.
fn cron_readout(st: &AppState) -> String {
    let Some(root) = st.cron_root.as_ref() else {
        return "this dashboard was started without an install root, so it has no cron state"
            .to_string();
    };
    let now = eclipse_core::session::now_ms() as i64;
    let jobs = match eclipse_core::cron::views(root, now) {
        Ok(jobs) => jobs,
        Err(e) => {
            return format!(
                "{} could not be read: {e}",
                eclipse_core::cron::jobs_path(root).display()
            )
        }
    };
    if jobs.is_empty() {
        return format!(
            "nothing scheduled — {} holds no jobs",
            eclipse_core::cron::jobs_path(root).display()
        );
    }
    let width = jobs.iter().map(|j| j.name.len()).max().unwrap_or(4).max(4);
    let mut out = format!("{:<width$}  {:<18}  next", "job", "schedule");
    for job in &jobs {
        let next = match (job.enabled, job.next_ms) {
            (false, _) => "— (disabled)".to_string(),
            (true, Some(ms)) => {
                let (_, _, _, h, m) = eclipse_core::cron::local_parts(ms);
                format!("{h:02}:{m:02}")
            }
            (true, None) => "—".to_string(),
        };
        out.push_str(&format!(
            "\n{:<width$}  {:<18}  {next}",
            job.name, job.schedule
        ));
        if let Some(outcome) = &job.last_outcome {
            out.push_str(&format!(", last {outcome}"));
        }
    }
    out.push_str("\nthe cron pane runs, edits and removes them");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `#813`: the refusal names the pane when there is one to name, and the key that would give it
    /// one when there is not.
    #[test]
    fn the_bang_refusal_points_at_the_terminal_only_when_the_config_has_one() {
        let on = bang_refusal("!ls", true).expect("a bang is refused").text;
        assert!(on.contains("terminal and nowhere else"), "{on}");
        assert!(on.contains("below the composer"), "it says where: {on}");
        assert!(on.contains("`>_` button"), "it says which control: {on}");
        assert!(!on.contains("web.terminal"), "{on}");

        let off = bang_refusal("  !rm -rf /", false)
            .expect("a bang is refused")
            .text;
        assert!(off.contains("terminal and nowhere else"), "{off}");
        assert!(
            off.contains("web.terminal = true"),
            "no pane is drawn, so the sentence names the key: {off}"
        );
        assert!(
            !off.contains("button"),
            "nothing on the row is that button while the pane is off: {off}"
        );

        assert!(
            bang_refusal("fix it!", true).is_none(),
            "prose is not a bang"
        );
        assert!(
            bang_refusal("a ! b", false).is_none(),
            "nor is an inner one"
        );
    }

    /// A never-answered provider: nothing in these tests runs a turn, and a `/model` that reached
    /// one would be testing something else.
    struct Stub;

    #[async_trait::async_trait]
    impl eclipse_core::provider::ChatProvider for Stub {
        async fn chat(
            &self,
            _: &[eclipse_core::message::Message],
            _: &[eclipse_core::tools::ToolSpec],
        ) -> eclipse_core::Result<eclipse_core::message::Message> {
            Ok(eclipse_core::message::Message::assistant("stub"))
        }
    }

    /// An agent that can actually be switched: `set_model` refuses one built without a provider
    /// configuration, which would turn every `/model` into a refusal for the wrong reason.
    fn agent_on(
        model: &str,
        store: &eclipse_core::session::SessionStore,
    ) -> std::sync::Arc<eclipse_core::runtime::Agent> {
        std::sync::Arc::new(
            eclipse_core::runtime::Agent::new(
                std::sync::Arc::new(Stub),
                std::sync::Arc::new(eclipse_core::tools::ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_provider_config(eclipse_core::config::ProviderConfig {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: model.into(),
                ..Default::default()
            }),
        )
    }

    /// `#1437`: `/model <name>` always called `apply_model`, which takes `st.agent()` — so in a
    /// `bot:<name>` conversation it moved the person's agent and left the bot on its own, while the
    /// answer said "the next turn uses it" in the conversation where it did not.
    #[tokio::test]
    async fn model_in_a_bot_conversation_moves_the_bots_agent_and_not_the_persons() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let mine = agent_on("my-model", &store);
        let bot = agent_on("bot-model", &store);
        let st = AppState::new(
            Some(std::sync::Arc::clone(&mine)),
            store.clone(),
            "my-model".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            Duration::from_secs(3_600),
        );
        st.register_bot(
            "nox",
            eclipse_core::config::BotConfig::default(),
            Ok(std::sync::Arc::clone(&bot)),
        );
        store.begin_bot("bot-conv-1", "nox").unwrap();
        let command = commands::COMMANDS
            .iter()
            .find(|c| c.name == "/model")
            .expect("`/model` is in the table");

        let answer = serve(&st, Front::Web, command, "picked-model", Some("bot-conv-1")).await;
        assert!(!answer.refused, "{}", answer.text);
        assert_eq!(
            bot.model().as_deref(),
            Some("picked-model"),
            "the bot's next turn uses it: {}",
            answer.text
        );
        assert_eq!(
            mine.model().as_deref(),
            Some("my-model"),
            "and the person's own agent is untouched"
        );

        // With no session there is one agent to move, and it is the dashboard's own — that is the
        // case `/model` always meant, and it still has to work.
        let answer = serve(&st, Front::Web, command, "second-model", None).await;
        assert!(!answer.refused, "{}", answer.text);
        assert_eq!(
            mine.model().as_deref(),
            Some("second-model"),
            "{}",
            answer.text
        );
    }

    /// `#1463`: the one fact a chat never stated is who answers a tool call. `judge` is the aux
    /// route deciding for you, `ask` is you, and `/yolo` widens whichever is in force.
    #[test]
    fn the_approvals_line_names_the_judge_and_says_ask_when_nothing_decides_for_you() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let asking = agent_on("small", &store);
        let judging = std::sync::Arc::new(
            eclipse_core::runtime::Agent::new(
                std::sync::Arc::new(Stub),
                std::sync::Arc::new(eclipse_core::tools::ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_approval_judge(true),
        );
        let st = AppState::new(
            Some(std::sync::Arc::clone(&asking)),
            store.clone(),
            "small".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        );

        assert_eq!(
            approval_posture(&st, &judging),
            "judge",
            "the aux route answers the ask-policy calls"
        );
        assert_eq!(approval_posture(&st, &asking), "ask");

        // `#285` is a *process* switch: it is named beside the posture, because the config still
        // says what the next process will do.
        st.yolo.set(true);
        let on = approval_posture(&st, &asking);
        assert!(on.starts_with("ask · "), "{on}");
        assert!(on.contains("/yolo"), "it says which switch: {on}");
        assert_eq!(
            approval_posture(&st, &judging).split(" · ").count(),
            2,
            "the judge is still named with the switch on"
        );
    }

    /// `#1463`: `0` is not a window. The endpoint stated none, and a bare `0` under `context:`
    /// reads as a window of nothing.
    #[test]
    fn a_window_the_endpoint_never_stated_is_said_in_words_and_not_as_zero() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let agent = agent_on("small", &store);
        let st = AppState::new(
            Some(std::sync::Arc::clone(&agent)),
            store.clone(),
            "small".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        );

        let silent = session_facts(&st, &agent, None);
        let context = silent
            .iter()
            .find(|line| line.starts_with("context: "))
            .expect("the card states a context window");
        assert_eq!(context, "context: not stated by the endpoint");
        assert!(
            !context.contains('0'),
            "a number here reads as a window: {context}"
        );
        assert!(
            silent.iter().any(|line| line == "session: (none yet)"),
            "`/status` says the same of an id nobody has: {silent:?}"
        );

        agent.set_advertised_window(327_680);
        let stated = session_facts(&st, &agent, Some("s-1463"));
        assert!(
            stated.iter().any(|line| line == "context: 327680 tokens"),
            "{stated:?}"
        );
        assert!(
            stated.iter().any(|line| line == "session: s-1463"),
            "{stated:?}"
        );
        assert!(
            stated
                .iter()
                .any(|line| line.starts_with("provider: ") && line.ends_with(" · model: small")),
            "the provider row carries the model that answers: {stated:?}"
        );
    }

    /// `#1463`: the card's every field is `/status`'s — the two read-outs a person compares when
    /// they ask a chat what is answering must not disagree, and a card that drifted from the
    /// command would be the second answer.
    #[test]
    fn the_card_repeats_what_status_reports_and_the_picker_names_the_route() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let agent = agent_on("small", &store);
        let st = AppState::new(
            Some(std::sync::Arc::clone(&agent)),
            store.clone(),
            "small".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        );

        let status = status_readout(&st, Some("s-1"));
        let facts = session_facts(&st, &agent, Some("s-1"));
        for line in &facts {
            // `provider:` and `approvals:` are the card's own; everything else is a `/status` row.
            if line.starts_with("provider: ") || line.starts_with("approvals: ") {
                continue;
            }
            assert!(
                status.contains(line.trim_start_matches("context: ")),
                "`{line}` is not in what `/status` reports:\n{status}"
            );
        }
        let rows = providers_on(&agent);
        assert_eq!(
            provider_line(&agent),
            rows.first()
                .map(|(_, label)| label.clone())
                .unwrap_or_default(),
            "the card names the route the picker draws"
        );
    }
}
