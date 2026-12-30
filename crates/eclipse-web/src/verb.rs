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

use crate::app::{apply_model_for, apply_reasoning_on_target, apply_setting, AppState, Stopped};
use eclipse_core::commands::{self, Command, Front};
use eclipse_core::maintenance;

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
    /// `Some` when the verb changes the machine and must be confirmed first (`#1612`, `#1613`):
    /// the page draws a card, and the press — not the line that was typed — is what queues it.
    pub confirm: Option<Confirm>,
    /// `#2513`: what a `/model` line left the next turn using — the model and the route, through
    /// the same resolver the picker's answer uses. `None` for every verb that moves no pick, so
    /// the page repaints the stats pill from the server's answer instead of waiting for a list
    /// tick to tell it.
    pub model: Option<String>,
    pub route: Option<String>,
}

/// A confirm card's authorisation (`#1612`, `#1613`).
///
/// The token is minted here and spent by `POST /api/maintenance/<token>`, so the request that asks
/// does nothing, and the request that acts is the one the person pressed. Sixteen bytes, like the
/// Telegram lane's press tokens: the token is the only thing between a stranger with the dashboard
/// open and a button that restarts a production gateway.
#[derive(Debug, Clone)]
pub struct Confirm {
    pub token: String,
    /// `restart` or `upgrade` — what the press does, for the page's row.
    pub verb: String,
}

impl Answer {
    fn said(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            refused: false,
            clear_session: false,
            yolo: None,
            confirm: None,
            model: None,
            route: None,
        }
    }

    pub(crate) fn refused(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            refused: true,
            clear_session: false,
            yolo: None,
            confirm: None,
            model: None,
            route: None,
        }
    }

    /// An answer that asks before it acts: the words are the answer, and the card under them is the
    /// question.
    fn asking(text: impl Into<String>, token: String, verb: &str) -> Self {
        Self {
            text: text.into(),
            refused: false,
            clear_session: false,
            yolo: None,
            confirm: Some(Confirm {
                token,
                verb: verb.to_string(),
            }),
            model: None,
            route: None,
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
/// serve it — `apply_model_for`'s order (`#641`), stated here for a front that draws the two
/// steps itself.
///
/// `#2426`: `session` makes the pick *that session's* pin — the row in `sessions.db` that
/// survives a restart and is not inherited by `/new` — instead of the lane's in-memory default.
/// `#2425`: one journal line per pick, naming the front, the session and from→to, so "when did
/// this lane last change routes" is a grep.
pub async fn pick_model(
    agent: &eclipse_core::runtime::Agent,
    model: &str,
    route: Option<&str>,
    session: Option<&str>,
    front: &str,
) -> Result<String, String> {
    let model = model.trim();
    if model.is_empty() {
        return Err("model is empty".to_string());
    }
    let route = route.filter(|n| !n.trim().is_empty());
    match session.filter(|s| !s.trim().is_empty()) {
        Some(id) => {
            // `#2425` audit: the one `route pick:` line comes from `pin_session_from`, which every
            // front shares — the old line lived in this function and only the telegram path
            // reached it, and its "from" was the lane's default rather than the row's.
            agent
                .pin_session_from(front, id, route, Some(model))
                .map_err(|e| e.to_string())?;
        }
        None => {
            let from_route = agent.pinned_route().unwrap_or_else(|| "(default)".into());
            let from_model = agent.model().unwrap_or_else(|| "(none)".into());
            if let Some(name) = route {
                agent.set_route(Some(name)).map_err(|e| e.to_string())?;
            }
            agent
                .set_model(Some(model.to_string()))
                .map_err(|e| e.to_string())?;
            tracing::info!(
                front = %front,
                session = "-",
                from_route = %from_route,
                from_model = %from_model,
                to_route = %route.unwrap_or("(kept)"),
                to_model = %model,
                "route pick: {} {}/{} -> {}/{} (lane default)",
                front,
                from_route,
                from_model,
                route.unwrap_or("(kept)"),
                model,
            );
        }
    }
    // `#2425`: a window belongs to the model, not to the process. The dashboard has always
    // re-probed it after a pick (`app.rs` `apply_model_for`), and this path did not — so a telegram
    // pick to ollama, which serves no window (it answers `/props` with nothing), left the previous
    // model's 327,680 in force and later cost rows kept quoting it. Same probe, both fronts.
    //
    // `#2425` audit: the probe asks about the *pinned* route and model, not the lane's — the pin is
    // a store row outside a run, so `model()` here named the lane and the pinned model kept the
    // lane's window.
    let session_id = session.filter(|s| !s.trim().is_empty());
    let probed = match session_id {
        Some(id) => {
            agent
                .advertised_context_window_for(id, std::time::Duration::from_secs(2))
                .await
        }
        None => {
            agent
                .advertised_context_window(std::time::Duration::from_secs(2))
                .await
        }
    };
    if let Some(window) = probed {
        match session_id {
            Some(id) => agent.set_advertised_window_for(id, window),
            None => agent.set_advertised_window(window),
        }
    }
    Ok(match session_id {
        Some(_) => model_sentence_for_session(model),
        None => model_sentence(model),
    })
}

/// What the chat says when a model is picked (`#1770`).
///
/// The sentence is here, not at the call site, because a card has to draw it *before* the switch
/// happens: the switch is deferred until the card has taken the answer, and a second copy of this
/// text in the lane is a second copy that drifts.
pub fn model_sentence(model: &str) -> String {
    format!("model: {model} — the next turn uses it; config.toml is not touched")
}

/// The same sentence for a pick that belongs to a session (`#2426`): it says where the pick lives,
/// because that is the difference a person needs to know — this conversation keeps it, a fresh one
/// does not inherit it, and it survives a restart.
pub fn model_sentence_for_session(model: &str) -> String {
    format!(
        "model: {model} — this session uses it from the next turn, and keeps it across a restart; \
         a new session starts on the configured default. config.toml is not touched"
    )
}

/// The agent a command acts on: the front's own (`#1494`).
///
/// The lane hands its bot name, because a lane answers on its bot's agent whatever row the
/// transcript lives in. Everything else — the dashboard, which is the only other caller — acts on
/// the dashboard's own agent, whichever `origin` the row has: the row says who *wrote* it, not who
/// may continue it.
fn conversation_agent(
    st: &AppState,
    bot: Option<&str>,
) -> Result<std::sync::Arc<eclipse_core::runtime::Agent>, String> {
    match bot {
        Some(name) => match st.bots().agent(name) {
            Some(Ok(agent)) => Ok(std::sync::Arc::clone(agent)),
            Some(Err(why)) => Err(why.clone()),
            None => Err(format!("bot `{name}` is not declared")),
        },
        None => st.agent().ok_or_else(|| crate::app::unconfigured(st)),
    }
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
    bot: Option<&str>,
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
            confirm: None,
            model: None,
            route: None,
        },
        "/id" => Answer::said(match session.filter(|s| !s.is_empty()) {
            Some(id) => id.to_string(),
            None => "(none yet — the next message opens one)".to_string(),
        }),
        // No provider is not "no model": the read-out says why, in the refusal colour, the way
        // `/reasoning` does — a dashboard started without a config is exactly when someone is
        // looking for what is missing.
        "/model" if st.agent().is_none() => Answer::refused(crate::app::unconfigured(st)),
        // `#2426`: the read-out names the pin when the session has one — an unpinned session
        // answers on the lane default, and the two must not read alike.
        "/model" if arg.is_empty() => Answer::said(model_readout(st, session)),
        "/model" => {
            // `#1494`: the front decides whose model this moves, so there is one answer — the
            // dashboard's own. `#1437`'s bot-tab branch is gone with the flip: a `bot:` row opened
            // in the dashboard is answered by the dashboard's agent, so its model is the one this
            // moves, and the lane does `/model` itself (`lane_command`).
            // `#2426`: a pick in a conversation is that session's pin, the same row the lane and
            // the terminal write — a pick that only moved the lane default would be inherited by
            // every other conversation on the dashboard and lost at the next restart.
            match apply_model_for(st, Some(arg.to_string()), None, session).await {
                // `#2513`: the pick's own target rides the answer, so the page repaints the model
                // pill now rather than at the next list tick (or never, if the row it holds
                // predates the pin).
                Ok(answer) => Answer {
                    model: answer["model"].as_str().map(str::to_string),
                    route: answer["route"].as_str().map(str::to_string),
                    ..Answer::said(match session.filter(|s| !s.trim().is_empty()) {
                        Some(_) => {
                            model_sentence_for_session(answer["model"].as_str().unwrap_or("?"))
                        }
                        None => model_sentence(answer["model"].as_str().unwrap_or("?")),
                    })
                },
                Err((_, why)) => Answer::refused(why),
            }
        }
        // `#1613`: the gateway serving this page. The answer *is* the card — the cost, then what it
        // means here — and nothing is queued by the request that asks: the press is what acts, so
        // the turn that typed the word has already ended by the time the unit starts.
        "/restart" => maintenance_card(st, Front::Web, maintenance::Verb::Restart),
        // `#1612`: the read half takes no card and no lock (`--check` deliberately does not take
        // one), so asking mid-turn is not a conflict. The apply half asks the same question the
        // restart does, with the difference this surface has to say out loud.
        "/upgrade" if arg.trim() == "check" => {
            let bin = maintenance::binary(&eclipse_core::config::process_env);
            match maintenance::check(&bin) {
                Ok(said) => Answer::said(said),
                Err(why) => Answer::refused(format!("{why:#}")),
            }
        }
        "/upgrade" if arg.trim().is_empty() => {
            maintenance_card(st, Front::Web, maintenance::Verb::Upgrade)
        }
        "/upgrade" => Answer::refused("/upgrade takes `check`, or nothing".to_string()),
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
        // `#1525`: the front's own agent, the way `/compress` already was. The lane hands its bot
        // name and this used `st.agent()` — so `/reasoning` on a phone read, and *turned*, the
        // dashboard's dial, and `/status` described a machine the person was not talking to (or
        // refused for want of a provider the lane has). `readout` and `apply` now take the agent
        // they act on; `conversation_agent` is the one place that decides whose it is.
        "/reasoning" => match conversation_agent(st, bot) {
            Err(why) => Answer::refused(why),
            Ok(agent) => {
                let scoped = if bot.is_none() { session } else { None };
                match arg.is_empty() {
                    true => Answer::said(reasoning_readout(&agent, scoped)),
                    false => {
                        let level = if arg == "default" {
                            None
                        } else {
                            Some(arg.to_string())
                        };
                        match apply_reasoning_on_target(&agent, scoped, level) {
                            Ok(answer) => Answer::said(reasoning_line(&answer)),
                            Err((_, why)) => Answer::refused(why),
                        }
                    }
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
        // `#1525`: the front's own agent, as above — `/status` is a question about the machine that
        // will answer *this* chat.
        "/status" => match conversation_agent(st, bot) {
            Ok(agent) => Answer::said(status_readout(st, Some(&agent), session)),
            Err(why) => Answer::refused(why),
        },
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
        // `#1494`: the front's own agent, so `/compress` on the lane compacts the bot's context and
        // `/compress` in the dashboard compacts the dashboard's — whichever row the transcript is.
        "/compress" => {
            let agent = conversation_agent(st, bot);
            match agent {
                Ok(agent) => {
                    // `#3067`: per session. A `/compress` with no session open has nothing to
                    // compact, and refusing is what keeps it from arming the *next* session the
                    // dashboard opens — which is what the process-wide flag did.
                    match session.filter(|s| !s.is_empty()) {
                        Some(id) => {
                            agent.compress_now(id);
                            Answer::said(
                                "compacting: the older turns are replaced with the handoff on the \
                                 next request",
                            )
                        }
                        None => Answer::refused(
                            "nothing to compact yet: no session is open — send a message first, \
                             then /compress compacts that one",
                        ),
                    }
                }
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
                // `#3059`: `{other:?}` put Rust's debug quotes around a word the person typed.
                other => Answer::refused(format!("/archive takes `list` or `off`, not `{other}`")),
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

/// The confirm card for a maintenance verb (`#1612`, `#1613`): what it costs, what it means on this
/// front, and a token the page turns into a button.
///
/// The cost is the dashboard's own live runs — the store this process serves. Counting every
/// profile's would name turns this gateway is not about to drop, which is a worse number than a
/// smaller true one.
fn maintenance_card(st: &AppState, front: Front, verb: eclipse_core::maintenance::Verb) -> Answer {
    let runs = eclipse_core::session::held_locks(st.store.dir());
    let cost = maintenance::cost(verb, &runs);
    let Some(token) = st.ask_maintenance(verb.word()) else {
        return Answer::refused(format!(
            "{cost}\nno token could be minted, so nothing was asked and nothing was queued"
        ));
    };
    Answer::asking(
        format!("{cost}\n{}", maintenance::meaning(front, verb)),
        token,
        verb.word(),
    )
}

/// `/set <key> <value>`: the key, then everything after it. Split at the first space, not the last,
/// because a value may contain one (`/set provider.system_prompt be brief`).
fn split_set(arg: &str) -> Option<(&str, &str)> {
    let (key, value) = arg.split_once(char::is_whitespace)?;
    let value = value.trim();
    (!key.is_empty() && !value.is_empty()).then_some((key, value))
}

fn model_readout(st: &AppState, session: Option<&str>) -> String {
    let configured = st.configured_model().unwrap_or_else(|| "(none)".into());
    let session = session.filter(|s| !s.trim().is_empty());
    // `#2426`: a session that pinned a model answers on that pin, and the line says so; an
    // unpinned session answers on the lane default. Two different facts, two different sentences.
    let pin = session
        .and_then(|id| st.store.session_pin(id).ok().flatten())
        .filter(|p| !p.is_empty());
    // `#2513`: the model named is the resolved target (a pinned route with no model answers on
    // that route's configured model; an unpinned session on the lane's pick), read through the
    // one resolver instead of falling back to the lane's model for a pinned route.
    let (route, model) = match st.agent() {
        Some(agent) => agent.session_target(session),
        None => (None, st.current_model()),
    };
    let current = model
        .or_else(|| st.current_model())
        .unwrap_or_else(|| "(none)".into());
    match pin {
        Some(pin) => format!(
            "model: {} (this session — pinned{pin_route}; a new session starts on the configured \
             default, which is {configured})",
            current,
            pin_route = route
                .as_deref()
                .or(pin.route.as_deref())
                .map(|r| format!(" on route `{r}`"))
                .unwrap_or_default()
        ),
        None => format!(
            "model: {current} (lane default — no pin on this session; configured: {configured}) — \
             the picker in the stats row lists what the endpoint serves"
        ),
    }
}

/// One line for the dial, in the words the submenu and `/reasoning` in a terminal already use.
fn reasoning_line(answer: &serde_json::Value) -> String {
    let effort = answer["effort"].as_str().unwrap_or("?");
    let detail = answer["effort_detail"].as_str().unwrap_or("");
    format!("effort: {effort} — {detail}")
}

/// `#1525`: the agent the front will answer on, not the dashboard's. `conversation_agent` decides
/// which one that is; this only reads it.
fn reasoning_readout(agent: &eclipse_core::runtime::Agent, session: Option<&str>) -> String {
    let report = agent.reasoning_report_for_session(session);
    let (route, model) = agent.session_target(session);
    let control = if session.is_some() {
        agent.reasoning_control_for_target(route.as_deref(), model.as_deref())
    } else {
        agent.reasoning_control()
    };
    let mut out = format!("effort: {} — {}", report.label, report.sentence());
    match control {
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
///
/// `agent` is the front's own (`#1525`) — the lane's bot agent on a phone, the dashboard's here —
/// so the model, the window and the effort are the ones this chat will run with. `None` is the
/// agent a front cannot resolve; `st.current_model()` still names what the config is pointed at.
fn status_readout(
    st: &AppState,
    agent: Option<&eclipse_core::runtime::Agent>,
    session: Option<&str>,
) -> String {
    // `#2647`: the doc above says "the ones this chat will run with", and `agent.model()` is the
    // *lane's* default — a session pinned with `/model` or the picker answers on the pin. Use the
    // same resolver `model_readout` uses (`session_target`), then the older fallbacks.
    let model = agent
        .map(|a| a.session_target(session).1)
        .unwrap_or(None)
        .or_else(|| agent.and_then(|a| a.model()))
        .or_else(|| st.current_model())
        .unwrap_or_else(|| "(none)".into());
    // `#2821`: `agent.context_window()` is the *lane's* window, the same `#2647` gap one field
    // over — a session pinned to a route that states (or advertised) a window read the lane's.
    let window = agent
        .map(|a| a.context_window_for_session(session))
        .unwrap_or(0);
    let mut out = format!(
        "model: {model}\ncontext window: {}",
        match window {
            0 => "not stated by the endpoint".to_string(),
            n => format!("{n} tokens"),
        }
    );
    if let Some(agent) = agent {
        let report = agent.reasoning_report_for_session(session);
        out.push_str(&format!(
            "\neffort: {} — {}",
            report.label,
            report.sentence()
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
    // `#2822`: this card is `/status`'s fields for the same session (`#1463`), and it took the
    // *lane's* model, effort and window — the `#2647` gap `status_readout` closed. Same resolvers,
    // so the two read-outs a person compares cannot disagree.
    let model = agent
        .session_target(session)
        .1
        .or_else(|| agent.model())
        .unwrap_or_else(|| "(none)".to_string());
    let report = agent.reasoning_report_for_session(session);
    let window = agent.context_window_for_session(session);
    vec![
        format!("provider: {} · model: {model}", provider_line(agent)),
        // `0` is not a window: the endpoint stated none, and printing the number would read as one.
        format!(
            "context: {}",
            match window {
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

    /// `#2425`: a `/model` pick leaves one journal line naming the front, the session and both
    /// ends of the move — the line whose absence meant "when did this lane last change routes"
    /// could not be answered at all. A capturing subscriber pins its shape.
    #[tokio::test]
    async fn a_pick_leaves_one_journal_line_with_from_and_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let agent = agent_on("old-model", &store);
        let id = store.new_id();
        store
            .append(&id, &eclipse_core::message::Message::user("hi"))
            .unwrap();

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Writer(sink.clone()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        // `#2425` audit: the line's "from" is the session's previous pin, not the lane default, so
        // the test has to make a first pick for the move to have two honest ends.
        pick_model(&agent, "old-model", None, Some(&id), "telegram")
            .await
            .expect("the first pick lands");
        captured.lock().unwrap().clear();

        pick_model(&agent, "new-model", None, Some(&id), "telegram")
            .await
            .expect("the pick lands");

        let lines = captured.lock().unwrap().join("");
        assert!(
            lines.contains("route pick: telegram") && lines.contains("new-model"),
            "the pick is in the journal: {lines:?}"
        );
        assert!(
            lines.contains("old-model"),
            "from→to, so the move is the sentence: {lines:?}"
        );
        assert!(
            lines.contains(&id),
            "and which session it belongs to: {lines:?}"
        );
    }

    /// A `std::io::Write` that appends to a shared buffer, so a test can read what the subscriber
    /// was handed.
    struct Writer(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl std::io::Write for Writer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap()
                .push(String::from_utf8_lossy(buf).into_owned());
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// `#2425`: the config-write log names the changed key from→to, and a secret key's value is
    /// never printed — the journal keeps a line forever, so a key in it is a rotation.
    #[test]
    fn a_config_write_leaves_a_line_and_never_prints_a_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        eclipse_core::config::save_config_text(
            &path,
            "[provider]\nmodel = \"old\"\napi_key = \"sk-old\"\n",
        )
        .unwrap();

        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || Writer(sink.clone()))
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        eclipse_core::config::save_config_text(
            &path,
            "[provider]\nmodel = \"new\"\napi_key = \"sk-new\"\n",
        )
        .unwrap();

        let lines = captured.lock().unwrap().join("");
        assert!(
            lines.contains("old") && lines.contains("new"),
            "the change is the sentence: {lines:?}"
        );
        assert!(
            !lines.contains("sk-old") && !lines.contains("sk-new"),
            "a secret is never printed: {lines:?}"
        );
        assert!(
            lines.contains("[changed]"),
            "the secret key reports that it changed, not what it holds: {lines:?}"
        );
        // And the write is recoverable: the file as it was is beside it. `#2425` audit — the backup
        // is stamped, so every changing write keeps its own and a secret rotation does not erase
        // the last one; the test looks for the stamp rather than one fixed name.
        let dir_path = dir.path();
        let backup = std::fs::read_dir(dir_path)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("config.toml.bak-config-write"))
            });
        let backup = backup.unwrap_or_else(|| {
            panic!(
                "a backup was written beside the config: {:?}",
                std::fs::read_dir(dir_path)
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect::<Vec<_>>()
            )
        });
        let kept = std::fs::read_to_string(&backup).unwrap();
        assert!(kept.contains("model = \"old\""), "{kept}");
    }

    /// `#1494`, reversing `#1437`: the front decides whose agent a verb acts on. `/model` here moves
    /// the dashboard's own — even when the conversation in hand is one a lane wrote — because the
    /// dashboard is what will answer in it; the lane's `/model` is its own arm.
    ///
    /// `#2426`: the pick is the *session's* pin, so the row that moves is `bot-conv-1`'s pin on the
    /// dashboard's agent — not the bot's agent, and not the lane default either.
    #[tokio::test]
    async fn model_moves_the_fronts_agent_not_the_rows_origin() {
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

        let answer = serve(
            &st,
            Front::Web,
            command,
            "picked-model",
            Some("bot-conv-1"),
            None,
        )
        .await;
        assert!(!answer.refused, "{}", answer.text);
        assert_eq!(
            store
                .session_pin("bot-conv-1")
                .unwrap()
                .and_then(|p| p.model),
            Some("picked-model".to_string()),
            "the pick is the session's pin: {}",
            answer.text
        );
        assert_eq!(
            mine.model().as_deref(),
            Some("my-model"),
            "the lane default is not what a conversation's pick moves"
        );
        assert_eq!(
            bot.model().as_deref(),
            Some("bot-model"),
            "the bot's own agent is its lane's business"
        );

        // And the rule underneath: the front's name resolves to its own agent.
        assert!(std::sync::Arc::ptr_eq(
            &conversation_agent(&st, Some("nox")).unwrap(),
            &bot
        ));
        assert!(std::sync::Arc::ptr_eq(
            &conversation_agent(&st, None).unwrap(),
            &mine
        ));
        assert!(
            conversation_agent(&st, Some("ghost")).is_err(),
            "a bot that is not declared is a refusal, not the dashboard's agent"
        );
    }

    /// `#1525`: `/status` and `/reasoning` answered from the *dashboard's* agent even on the lane,
    /// where `bot` names whose chat it is — so a phone read a machine it was not talking to, got
    /// "no provider" for one the lane has, and `/reasoning <level>` turned the dashboard's dial
    /// instead of the bot's. `#1494` moved `/model` and `/compress`; these two are the same
    /// sentence, and this is the sibling check the audit asked for.
    #[tokio::test]
    async fn status_and_reasoning_read_and_turn_the_fronts_agent() {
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
        let command = |name: &str| {
            commands::COMMANDS
                .iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("`{name}` is in the table"))
        };

        // `/status`: the lane's answer is the bot's machine, the dashboard's is its own.
        let lane = serve(
            &st,
            Front::Telegram,
            command("/status"),
            "",
            Some("bot-conv-1"),
            Some("nox"),
        )
        .await;
        assert!(!lane.refused, "{}", lane.text);
        assert!(
            lane.text.contains("model: bot-model"),
            "the lane described the dashboard's agent: {}",
            lane.text
        );
        let web = serve(
            &st,
            Front::Web,
            command("/status"),
            "",
            Some("bot-conv-1"),
            None,
        )
        .await;
        assert!(
            web.text.contains("model: my-model"),
            "the dashboard described somebody else's agent: {}",
            web.text
        );

        // The two agents differ only by what is set on them, so a level set on one is what tells
        // the two read-outs apart. Compare the *first* line — the effort in force — because the
        // read-out goes on to list every level this route takes, and the other agent's label is
        // one of those words.
        bot.reasoning().set_session(Some("high".into()));
        let first_of = |agent: &eclipse_core::runtime::Agent| {
            reasoning_readout(agent, None)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        let bot_first = first_of(&bot);
        let mine_first = first_of(&mine);
        assert_ne!(
            bot_first, mine_first,
            "the fixture does not tell them apart"
        );

        let lane = serve(
            &st,
            Front::Telegram,
            command("/reasoning"),
            "",
            Some("bot-conv-1"),
            Some("nox"),
        )
        .await;
        assert_eq!(
            lane.text.lines().next(),
            Some(bot_first.as_str()),
            "the lane's `/reasoning` read the dashboard's agent: {}",
            lane.text
        );

        // And the write: turning it on the lane moves the bot's dial, not the dashboard's.
        let mine_before = mine.reasoning_report().label;
        let bot_before = bot.reasoning_report().label;
        let lane = serve(
            &st,
            Front::Telegram,
            command("/reasoning"),
            "low",
            Some("bot-conv-1"),
            Some("nox"),
        )
        .await;
        assert!(!lane.refused, "{}", lane.text);
        assert_ne!(
            bot.reasoning_report().label,
            bot_before,
            "the lane's `/reasoning low` did not reach the bot's agent: {}",
            lane.text
        );
        assert_eq!(
            mine.reasoning_report().label,
            mine_before,
            "the lane turned the dashboard's dial"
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

    /// `#1613`: `/restart` on the dashboard is a card, and the line that draws it does nothing —
    /// no unit is queued by the request, and only the token the card carries can queue one. That is
    /// what "answer first, act second" means where the browser drives: the turn that typed the word
    /// has ended before anything can move.
    #[tokio::test]
    async fn a_restart_from_the_page_is_a_card_and_the_token_is_the_door() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let st = AppState::new(
            None,
            store,
            "small".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        );
        let restart = eclipse_core::commands::lookup("/restart").expect("the table has it");
        let answer = serve(&st, Front::Web, restart, "", None, None).await;
        assert!(!answer.refused, "{}", answer.text);
        let confirm = answer.confirm.expect("a card, not a silent restart");
        assert_eq!(confirm.verb, "restart");
        assert!(
            answer.text.contains("restarting the gateway"),
            "{}",
            answer.text
        );
        assert!(
            answer.text.contains("no turn is live"),
            "it states the cost: {}",
            answer.text
        );
        assert!(
            answer.text.contains("this page reconnects by itself"),
            "it says what this front means: {}",
            answer.text
        );
        assert_eq!(
            confirm.token.len(),
            32,
            "sixteen bytes, like the lane's press tokens"
        );
        // Spent once. A card answerable twice is a card that can restart twice.
        assert!(st.take_maintenance(&confirm.token).is_some());
        assert!(st.take_maintenance(&confirm.token).is_none());
    }

    /// `#1612`: the apply half asks, and says the one thing this surface owes — the page keeps the
    /// build it was served with until it is reloaded.
    #[tokio::test]
    async fn an_upgrade_from_the_page_asks_and_names_what_this_front_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let st = AppState::new(
            None,
            store,
            "small".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        );
        let upgrade = eclipse_core::commands::lookup("/upgrade").expect("the table has it");
        let answer = serve(&st, Front::Web, upgrade, "", None, None).await;
        let confirm = answer.confirm.expect("the apply half asks");
        assert_eq!(confirm.verb, "upgrade");
        assert!(
            answer.text.contains("this page keeps the old build"),
            "{}",
            answer.text
        );
        assert!(
            !answer.text.contains("dropped"),
            "an upgrade waits, it does not drop: {}",
            answer.text
        );
        // A word that is not `check` is refused, and refused by name.
        let refused = serve(&st, Front::Web, upgrade, "now please", None, None).await;
        assert!(refused.refused);
        assert!(refused.confirm.is_none(), "a refusal draws no button");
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

        let status = status_readout(&st, Some(&agent), Some("s-1"));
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

    /// `#2821`, `#2822`: `/status` and the card it repeats read the window, the model and the
    /// effort of the **session's** target, not the lane's defaults. `#2647` closed this for
    /// `/status`'s model; the window beside it and the whole of `session_facts` still read
    /// `agent.context_window()` / `agent.model()` / `agent.reasoning_report()`, so a session
    /// pinned to a route stating a window read the lane's — `"not stated by the endpoint"` here.
    #[test]
    fn a_pinned_session_reads_its_own_window_and_effort_in_status_and_the_card() {
        use eclipse_core::config::{ChainSource, ProviderConfig};
        use eclipse_core::runtime::AgentRoute;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let store = eclipse_core::session::SessionStore::new(dir.path().join("sessions"));
        let route = |name: &str, window_tokens: usize, effort: &str| AgentRoute {
            name: name.into(),
            label: name.into(),
            config: ProviderConfig {
                base_url: format!("http://127.0.0.1:1/{name}"),
                model: format!("{name}-model"),
                window_tokens,
                reasoning_effort: Some(effort.into()),
                ..Default::default()
            },
            provider: Arc::new(Stub),
        };
        // The lane's own route states no window and a low effort; the pinned route states both.
        let agent = Arc::new(
            eclipse_core::runtime::Agent::new(
                Arc::new(Stub),
                Arc::new(eclipse_core::tools::ToolRegistry::default()),
                store.clone(),
                "sys".into(),
                3,
            )
            .with_provider_config(ProviderConfig {
                base_url: "http://127.0.0.1:1/main".into(),
                model: "main-model".into(),
                reasoning_effort: Some("low".into()),
                ..Default::default()
            })
            .with_routes(
                vec![route("main", 0, "low"), route("cloud", 200_000, "high")],
                ChainSource::Fallback,
            )
            .with_route_dials(vec![
                Arc::new(eclipse_core::reasoning::Dial::new(Some("low".into()))),
                Arc::new(eclipse_core::reasoning::Dial::new(Some("high".into()))),
            ]),
        );
        let st = AppState::new(
            Some(Arc::clone(&agent)),
            store.clone(),
            "main-model".into(),
            None,
            "0123456789abcdef0123456789abcdef".into(),
            std::time::Duration::from_secs(3_600),
        );
        let id = store.new_id();
        store
            .append(&id, &eclipse_core::message::Message::user("hi"))
            .unwrap();
        store
            .save_session_pin(
                &id,
                &eclipse_core::session::SessionPin {
                    route: Some("cloud".into()),
                    model: Some("cloud-model".into()),
                    at_ms: 1,
                },
            )
            .unwrap();

        let status = status_readout(&st, Some(&agent), Some(&id));
        assert!(
            status.contains("context window: 200000 tokens"),
            "`/status` reports the pinned route's stated window, not the lane's `not stated`: {status}"
        );
        assert!(status.contains("cloud-model"), "{status}");

        let facts = session_facts(&st, &agent, Some(&id));
        let line = |prefix: &str| {
            facts
                .iter()
                .find(|l| l.starts_with(prefix))
                .cloned()
                .unwrap_or_default()
        };
        assert_eq!(line("context: "), "context: 200000 tokens", "{facts:?}");
        assert!(
            line("provider: ").ends_with(" · model: cloud-model"),
            "the card names the pinned model, not the lane's: {facts:?}"
        );
        assert!(
            line("effort: ").starts_with("effort: high"),
            "and the pinned route's effort: {facts:?}"
        );

        // The lane's target is unchanged: with no session named the window is the lane's none.
        let lane = session_facts(&st, &agent, None);
        assert!(
            lane.iter()
                .any(|l| l == "context: not stated by the endpoint"),
            "an unpinned read is still the lane's: {lane:?}"
        );
    }
}
