//! `/reasoning`: how much the model thinks, and how much of it you see.
//!
//! Two dials, and the issue that asked for them says why they are separate. **Effort** is a
//! request: `[provider] reasoning_effort` until `/reasoning high` overrides it for this process.
//! That half lives in [`eclipse_core::reasoning`] — the ladder, the clamp, and the per-backend
//! policy a manifest declares — because the provider is what puts the number on the wire.
//!
//! **Display** is a screen: whether a reasoning block appears at all, whether it is folded, and how
//! much of it a folded block previews. The file's own default (`[cli] reasoning_display`,
//! `[web] reasoning_display`) is what a process starts with; `/reasoning hide|full|fold` overrides
//! it for the process and is never written back — a keypress is still not a write, and the file is
//! edited by `eclipse config set` or by hand.
//!
//! The words are one table for both fronts, so `/help`, Tab completion and the two `match` arms
//! cannot drift.

use eclipse_core::config::ReasoningDisplay;
use eclipse_core::reasoning::{self, InForce};

/// Map the config's `reasoning_display` word to this interface's dial. The words are the same in
/// both places on purpose (`[cli] reasoning_display` and `/reasoning`), so the two can never drift.
pub fn mode_from_display(display: ReasoningDisplay) -> Mode {
    match display {
        ReasoningDisplay::Folded => Mode::Folded,
        ReasoningDisplay::Full => Mode::Full,
        ReasoningDisplay::Hidden => Mode::Hidden,
    }
}

/// Where the display in force comes from: the file, or this process's own override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaySource {
    /// `[cli] reasoning_display` (`[web] reasoning_display`, on the page) — the file speaks.
    File,
    /// A `/reasoning` display change made this process.
    Session,
}

/// What a `/reasoning <word>` changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The effort from the next request on, in this process.
    Effort(String),
    /// The effort written to `config.toml` as well: the next process starts with it.
    Global(String),
    /// Forget the session override: the configuration is in force again.
    Reset,
    /// How much of a reasoning block is drawn.
    Display(Mode),
    /// `/reasoning` with nothing after it.
    Report,
}

/// How reasoning is drawn, for this process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Folded to a preview with a count, which is what the interface has always done.
    #[default]
    Folded,
    /// Never folded: the whole block, always.
    Full,
    /// No block at all. The text is still stored in the session — hiding a display is not
    /// discarding what the model said.
    Hidden,
    /// Folded, previewing at most this many characters and one ellipsis.
    Clamp(usize),
}

impl Mode {
    /// One word for the report.
    pub fn word(self) -> String {
        match self {
            Mode::Folded => "folded".to_string(),
            Mode::Full => "full".to_string(),
            Mode::Hidden => "hidden".to_string(),
            Mode::Clamp(n) => format!("clamped at {n} chars"),
        }
    }

    /// Whether a reasoning block is drawn at all.
    pub fn hidden(self) -> bool {
        self == Mode::Hidden
    }

    /// Whether a block that would be folded is drawn whole instead.
    pub fn unfolded(self) -> bool {
        self == Mode::Full
    }

    /// The character cap of a folded block's preview, when one was asked for.
    pub fn clamp(self) -> Option<usize> {
        match self {
            Mode::Clamp(n) => Some(n),
            _ => None,
        }
    }
}

/// Parse the argument of `/reasoning`.
///
/// Accepts one word (`high`), two (`--global high`, `clamp 200`), and the display words. Anything
/// else is `Err` with the word that was not understood, because a typo that silently does nothing
/// is the worst outcome for a knob.
pub fn parse(arg: &str) -> Result<Change, String> {
    let words: Vec<&str> = arg.split_whitespace().collect();
    match words.as_slice() {
        [] => Ok(Change::Report),
        ["show"] | ["full"] => Ok(Change::Display(Mode::Full)),
        ["hide"] => Ok(Change::Display(Mode::Hidden)),
        ["fold"] | ["folded"] => Ok(Change::Display(Mode::Folded)),
        ["default"] | ["reset"] | ["auto"] => Ok(Change::Reset),
        ["clamp", n] => match n.parse::<usize>() {
            Ok(0) => Err("clamp needs a positive number of characters".to_string()),
            Ok(chars) => Ok(Change::Display(Mode::Clamp(chars))),
            Err(_) => Err(format!("{n:?} is not a number of characters")),
        },
        ["clamp"] => Err("clamp needs a number: `/reasoning clamp 200`".to_string()),
        ["--global", level] | ["global", level] => match checked_level(level) {
            Ok(level) => Ok(Change::Global(level)),
            Err(why) => Err(why),
        },
        ["--global"] | ["global"] => {
            Err("--global needs a level: `/reasoning --global high`".to_string())
        }
        [level] => Ok(Change::Effort(checked_level(level)?)),
        [first, ..] => Err(format!("{first:?} is not something /reasoning does")),
    }
}

/// Whether an argument only changes what is *drawn*, for a front end that draws nothing.
pub fn is_display(arg: &str) -> bool {
    matches!(parse(arg), Ok(Change::Display(_)))
}

fn checked_level(word: &str) -> Result<String, String> {
    let level = word.trim().to_lowercase();
    if reasoning::is_level(&level) || reasoning::is_omit(&level) {
        return Ok(level);
    }
    Err(format!(
        "{word:?} is not a level; the ladder is {}, or {} for no field at all",
        reasoning::LADDER.join(" · "),
        reasoning::OMIT
    ))
}

/// The report `/reasoning` prints: what is in force, and what it becomes on this backend.
///
/// Built from [`InForce`] rather than from the dial plus a sentence: the level, its origin and the
/// backend's answer are one report (`#264`, `#276`), and `/reasoning` is the third surface that
/// describes the same dial — a second formatter here is how the terminal and the read-out start
/// disagreeing about one session.
/// The report, with the file's own value beside the source: the file is the standing answer, and
/// a session override is a one-process correction to it. The effort report already separates the
/// file's level from the session override; the display report does the same.
pub fn report_with_default(
    in_force: &InForce,
    display: Mode,
    source: DisplaySource,
    default: Mode,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("effort: {}\n", in_force.in_force));
    out.push_str(&format!(
        "  on this backend  {}\n",
        if in_force.resolved.is_empty() {
            "(unknown)"
        } else {
            &in_force.resolved
        }
    ));
    let origin = match source {
        DisplaySource::File => format!(" (from [cli] reasoning_display: {})", default.word()),
        DisplaySource::Session if display != default => format!(
            " (this session; [cli] reasoning_display: {})",
            default.word()
        ),
        DisplaySource::Session => " (this session)".to_string(),
    };
    out.push_str(&format!(
        "  display          {}{}\n",
        display.word(),
        origin
    ));
    out.push('\n');
    out.push_str("levels: ");
    out.push_str(&reasoning::LADDER.join(" · "));
    out.push('\n');
    out.push_str(&format!(
        "{}: send no reasoning field at all (not the same as `none`, which turns thinking off)\n",
        reasoning::OMIT
    ));
    out.push_str(
        "note: `/reasoning high` is this session; `--global high` writes config.toml; `default` \n\
         drops the session override; `show` · `hide` · `clamp <n>` change what is drawn",
    );
    out
}

/// Everything `/reasoning` needs and keeps between calls.
///
/// The backend sentence is **not** stored here: it is passed to [`Live::apply`] as a closure, so one
/// implementation serves the plain REPL (which borrows the agent for one call) and the full-screen
/// interface (which owns it for the whole loop) without either of them owning a `'static` copy of
/// something that can change with `/model`.
pub struct Live {
    pub dial: eclipse_core::reasoning::Shared,
    /// `config.toml`, for `--global`.
    pub config: Option<std::path::PathBuf>,
    pub profile: Option<String>,
    /// The environment a `--global` write resolves its file against — the profile's overlay lives
    /// under `$HOME`/`$ECLIPSE_HOME`, and `config set` proves an overlay edit against the same
    /// environment its caller uses (`#1090`, `#1152`). The process's own unless a test says otherwise.
    pub env: eclipse_core::config::EnvFn<'static>,
    /// What this process draws. The plain REPL has no block to fold, and says so.
    pub display: Mode,
    /// The display `[cli] reasoning_display` names — what the file says, and what this session
    /// would fall back to without a session override.
    pub default_display: Mode,
    /// Whether the session has set a display of its own for this process. A session that has not
    /// is the file's: the report says so, and `/reasoning` may still change it in place.
    pub display_overridden: bool,
}

impl Live {
    pub fn new(
        dial: eclipse_core::reasoning::Shared,
        config: Option<std::path::PathBuf>,
        profile: Option<String>,
        default_display: Mode,
    ) -> Self {
        Self {
            dial,
            config,
            profile,
            env: &eclipse_core::config::process_env,
            display: default_display,
            default_display,
            display_overridden: false,
        }
    }

    /// Where a `--global` write goes: the same four answers `Config::where_am_i` gives — which
    /// profile, from which file, under which home, with which overlay — worked out from this
    /// session's env. `config set` writes through that answer (`#1063`), so `/reasoning --global`
    /// has to as well or the two verbs name different files (`#1152`).
    fn place(&self) -> eclipse_core::config::Where {
        let home = eclipse_core::config::home_root(self.env);
        let overlay = self
            .profile
            .as_deref()
            .filter(|name| *name != "default")
            .and_then(|name| {
                home.as_ref()
                    .map(|root| root.join("profiles").join(name).join("config.toml"))
            })
            .filter(|path| path.exists());
        eclipse_core::config::Where {
            profile: self.profile.clone(),
            config: self.config.clone(),
            overlay,
            home,
            sessions: None,
        }
    }

    /// A context with no config file: what a test builds, and what a session started without a
    /// config file has.
    #[cfg(test)]
    pub fn bare(dial: eclipse_core::reasoning::Shared) -> Self {
        Self::new(dial, None, None, Mode::Folded)
    }

    /// Where the display in force comes from.
    pub fn source(&self) -> DisplaySource {
        if self.display_overridden {
            DisplaySource::Session
        } else {
            DisplaySource::File
        }
    }

    /// Run one `/reasoning ...` and return what to print.
    ///
    /// `describe` is asked for the level that will be in force *after* this call — which is why it
    /// takes the level rather than reading a field. `now` is the dial's whole report, for the arms
    /// that describe the state rather than change it; both are closures for the same reason
    /// (the backend and the route can change under a live dial, `/model` being the way).
    pub fn apply(
        &mut self,
        arg: &str,
        describe: &dyn Fn(Option<&str>) -> String,
        now: &dyn Fn() -> InForce,
    ) -> Result<String, String> {
        match parse(arg)? {
            Change::Report => Ok(report_with_default(
                &now(),
                self.display,
                self.source(),
                self.default_display,
            )),
            Change::Effort(level) => {
                self.dial.set_session(Some(level.clone()));
                Ok(format!(
                    "effort: {level}\n  {}\nnote: this session only — `--global {level}` writes \
                     config.toml and starts the next process with it",
                    describe(Some(&level))
                ))
            }
            Change::Global(level) => {
                if self.config.is_none() {
                    return Err(
                        "no config file to write: this session was started without one".to_string(),
                    );
                }
                // `#1152`: a `--global` write is a settings write, so it goes through the writer
                // `config set` uses. It used to pass the base file to `set_one` by hand, so under a
                // profile the write landed in the shared base while the reply said the value was in
                // force — the overlay that wins was never touched.
                let said = crate::settings_cli::set_one_in(
                    &self.place(),
                    "provider.reasoning_effort",
                    &level,
                    self.env,
                )?;
                // `#604`: the file now says this level, so the dial has to as well. It kept the
                // value it was loaded with, and every later report — `/reasoning` with no
                // argument, `/reasoning default` — described a file that no longer said that.
                //
                // `#2072`: but "the file" is the merged view. An explicit `--config` base is where
                // the write lands, and the profile's overlay still wins over it — so the level just
                // written is not always the level in force, and recording it made `/reasoning`
                // describe a file that was not in charge. Ask the loader, under the profile and
                // environment the next start uses, and record its answer.
                let effective = match eclipse_core::config::Config::load_with_profile(
                    self.config.as_deref(),
                    self.profile.as_deref(),
                    self.env,
                ) {
                    Ok(cfg) => cfg.provider.reasoning_effort,
                    // The write itself was proved by `set_one_in`, which refuses a config that will
                    // not load; a reload that fails here says nothing about this key, and the level
                    // just written is the better of the two facts.
                    Err(_) => Some(level.clone()),
                };
                self.dial.set_configured(effective.as_deref());
                self.dial.set_session(Some(level.clone()));
                Ok(format!(
                    "effort: {level} — in force here\n  {said}\n  {}",
                    describe(Some(&level))
                ))
            }
            Change::Reset => {
                self.dial.clear_session();
                let now = now();
                let tail = match (self.dial.configured(), now.by_default) {
                    (Some(_), _) => "config.toml is in charge".to_string(),
                    (None, true) => format!(
                        "nothing is configured, so `{}` is what this backend sends by default",
                        now.label
                    ),
                    (None, false) => format!(
                        "nothing is configured and this backend declares no default, so {}",
                        reasoning::NOT_SENT
                    ),
                };
                Ok(format!(
                    "effort: {} — the session override is gone; {tail}",
                    now.label
                ))
            }
            Change::Display(mode) => {
                self.display = mode;
                self.display_overridden = true;
                Ok(match mode {
                    Mode::Hidden => {
                        "reasoning: hidden — no block is drawn; it is still stored in the session"
                            .to_string()
                    }
                    Mode::Full => "reasoning: shown whole — never folded".to_string(),
                    Mode::Folded => "reasoning: folded to a preview with a count".to_string(),
                    Mode::Clamp(n) => {
                        format!("reasoning: folded, previewing {n} characters and an ellipsis")
                    }
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eclipse_core::reasoning::Dial;

    /// `#604`: `--global` writes config.toml, and the dial must learn what it wrote. It kept the
    /// value it was loaded with, so `/reasoning` went on saying "config.toml says low" about a file
    /// that said high, and `default` dropped the session back to the level that was no longer
    /// configured.
    #[test]
    fn a_global_write_is_the_level_the_dial_reports_afterwards() {
        let dir = std::env::temp_dir().join(format!("eclipse-reasoning-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, eclipse_core::config::starter_config().unwrap()).unwrap();

        let dial = std::sync::Arc::new(Dial::new(Some("low".into())));
        let mut live = Live::new(dial.clone(), Some(path.clone()), None, Mode::Folded);
        live.apply("--global high", &|l| l.unwrap_or("-").to_string(), &|| {
            unreachable!("a global change reads no report")
        })
        .expect("the file is written");

        assert_eq!(
            dial.configured().as_deref(),
            Some("high"),
            "the dial learned what the file now says"
        );
        dial.set_session(Some("omit".into()));
        dial.clear_session();
        assert_eq!(
            dial.effort().as_deref(),
            Some("high"),
            "and `default` returns to the configured level, not the one this process started with"
        );

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("reasoning_effort = \"high\""),
            "the file agrees: {written}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `#1152`: under `--profile work`, `--global` wrote the shared base file and left the overlay —
    /// the file that actually wins — untouched, while the reply said the new value was in force. The
    /// write now goes where `config set` puts it, and the reply names the file that received it.
    #[test]
    fn a_global_write_under_a_profile_lands_in_the_overlay_and_names_it() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().to_path_buf();
        let root = home.join(".eclipse");
        std::fs::create_dir_all(root.join("profiles/work")).unwrap();
        let starter = eclipse_core::config::starter_config().unwrap();
        let base = root.join("config.toml");
        std::fs::write(&base, &starter).unwrap();
        let overlay = root.join("profiles/work/config.toml");
        std::fs::write(&overlay, "[provider]\nreasoning_effort = \"low\"\n").unwrap();

        // The overlay is resolved under this HOME, which is the whole reason the write has to go
        // through the writer that takes an environment (`#1090`).
        let env: eclipse_core::config::EnvFn<'static> = Box::leak(Box::new(move |k: &str| {
            (k == "HOME").then(|| home.display().to_string())
        }));
        let dial = std::sync::Arc::new(Dial::new(Some("low".into())));
        let mut live = Live::new(
            dial.clone(),
            Some(base.clone()),
            Some("work".to_string()),
            Mode::Folded,
        );
        live.env = env;

        let said = live
            .apply("--global high", &|l| l.unwrap_or("-").to_string(), &|| {
                unreachable!("a global change reads no report")
            })
            .expect("the overlay is written");

        assert!(
            std::fs::read_to_string(&overlay)
                .unwrap()
                .contains("reasoning_effort = \"high\""),
            "the file that wins holds the write"
        );
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            starter,
            "the shared base file is untouched"
        );
        assert!(
            said.contains(&overlay.display().to_string())
                && !said.contains(&base.display().to_string()),
            "the reply names the file that received it: {said}"
        );
        assert_eq!(
            dial.configured().as_deref(),
            Some("high"),
            "and the dial learned what that file says"
        );
    }

    /// `#2072`: an explicit `--config` base is where the write lands, but the profile's overlay
    /// still wins the merge. Recording the level that was *written* made `/reasoning` and
    /// `/reasoning default` describe a file that was not in charge; the dial now takes the level
    /// the loader answers, which is the one the next start reads.
    #[test]
    fn a_global_write_the_profile_overlay_shadows_reports_the_overlays_level() {
        let scratch = tempfile::tempdir().unwrap();
        let home = scratch.path().to_path_buf();
        let overlay = home.join(".eclipse/profiles/work/config.toml");
        std::fs::create_dir_all(overlay.parent().unwrap()).unwrap();
        std::fs::write(&overlay, "[provider]\nreasoning_effort = \"low\"\n").unwrap();
        // The base the session was started with — deliberately *not* the shared file the overlay
        // sits on, which is the whole point: `--config` names the target, the overlay still wins.
        let base = scratch.path().join("explicit.toml");
        std::fs::write(&base, eclipse_core::config::starter_config().unwrap()).unwrap();

        let env: eclipse_core::config::EnvFn<'static> = Box::leak(Box::new(move |k: &str| {
            (k == "HOME").then(|| home.display().to_string())
        }));
        let dial = std::sync::Arc::new(Dial::new(Some("low".into())));
        let mut live = Live::new(
            dial.clone(),
            Some(base.clone()),
            Some("work".to_string()),
            Mode::Folded,
        );
        live.env = env;

        live.apply("--global high", &|l| l.unwrap_or("-").to_string(), &|| {
            unreachable!("a global change reads no report")
        })
        .expect("the base file is written");

        let written = std::fs::read_to_string(&base).unwrap();
        assert!(
            written.contains("reasoning_effort = \"high\""),
            "the write still lands in the file `--config` named: {written}"
        );
        assert_eq!(
            dial.configured().as_deref(),
            Some("low"),
            "the overlay wins, so that is the level the dial has to report"
        );
    }

    #[test]
    fn one_word_is_a_level_and_the_display_words_are_their_own() {
        assert_eq!(parse("high"), Ok(Change::Effort("high".into())));
        assert_eq!(parse("  HIGH  "), Ok(Change::Effort("high".into())));
        assert_eq!(parse(""), Ok(Change::Report));
        for (word, mode) in [
            ("show", Mode::Full),
            ("full", Mode::Full),
            ("hide", Mode::Hidden),
            ("fold", Mode::Folded),
            ("folded", Mode::Folded),
            ("clamp 200", Mode::Clamp(200)),
        ] {
            assert_eq!(parse(word), Ok(Change::Display(mode)), "{word}");
        }
        assert_eq!(parse("default"), Ok(Change::Reset));
        assert_eq!(parse("--global high"), Ok(Change::Global("high".into())));
    }

    /// `#278`: `omit` is accepted where a level goes, in both forms, and the report says what it
    /// separates it from.
    #[test]
    fn omit_is_a_word_slash_reasoning_accepts() {
        assert_eq!(parse("omit"), Ok(Change::Effort("omit".into())));
        assert_eq!(parse("  OMIT "), Ok(Change::Effort("omit".into())));
        assert_eq!(parse("--global omit"), Ok(Change::Global("omit".into())));
        let shown = report_with_default(
            &InForce {
                label: "not sent".into(),
                in_force: "not sent (this session; config.toml says medium)".into(),
                session: true,
                by_default: false,
                resolved: "not sent: asked for no field on this route".into(),
            },
            Mode::Folded,
            DisplaySource::File,
            Mode::Folded,
        );
        assert!(shown.contains("omit"), "{shown}");
        assert!(
            shown.contains("not the same as `none`"),
            "the two words are told apart where a person picks one: {shown}"
        );
    }

    /// A typo that silently does nothing is the worst outcome for a knob, so every refusal names
    /// the word and, for a level, the ladder.
    #[test]
    fn a_word_it_does_not_know_is_refused_with_the_ladder() {
        let why = parse("turbo").unwrap_err();
        assert!(why.contains("turbo"), "{why}");
        assert!(why.contains("xhigh"), "the ladder is spelled: {why}");
        assert!(
            parse("").is_ok(),
            "no argument is the report, not a refusal"
        );
        assert!(parse("clamp").unwrap_err().contains("clamp 200"));
        assert!(parse("clamp 0").unwrap_err().contains("positive"));
        assert!(parse("clamp lots").unwrap_err().contains("lots"));
        assert!(parse("--global").unwrap_err().contains("needs a level"));
    }

    /// A report built the way the live session builds one: the dial plus the route's declared
    /// default, which is what `/reasoning` and the read-out share.
    fn report_of(dial: &Dial, default: Option<&str>) -> InForce {
        dial.in_force_report(default)
    }

    #[test]
    fn the_report_names_the_session_override_only_when_there_is_one() {
        let dial = Dial::new(Some("low".into()));
        let mut quiet = report_of(&dial, None);
        quiet.resolved = "sends low".into();
        let quiet = report_with_default(&quiet, Mode::Folded, DisplaySource::File, Mode::Folded);
        assert!(quiet.contains("effort: low\n"), "{quiet}");
        assert!(
            !quiet.contains("(this session"),
            "the steady state stays quiet — the note at the bottom is instructions, not state: \
             {quiet}"
        );
        dial.set_session(Some("high".into()));
        let loud = report_with_default(
            &report_of(&dial, None),
            Mode::Folded,
            DisplaySource::File,
            Mode::Folded,
        );
        assert!(
            loud.contains("effort: high (this session; config.toml says low)"),
            "{loud}"
        );
        assert!(loud.contains("display          folded"), "{loud}");
        assert!(loud.contains("clamp <n>"), "{loud}");
    }

    /// The backend sentence is the policy's, not this module's: a level the wire clamps is reported
    /// as clamped, and a backend with no dial says so.
    #[test]
    fn the_backend_sentence_comes_from_the_policy() {
        // The two closures `/reasoning` is handed: the sentence for a level, and the dial's whole
        // report. Both read the same route, which is the point of a session that can `/model`.
        fn say(
            policy: Option<reasoning::Policy>,
        ) -> (impl Fn(Option<&str>) -> String, impl Fn() -> InForce) {
            let policy = std::sync::Arc::new(policy);
            let describe = {
                let policy = policy.clone();
                move |level: Option<&str>| match policy.as_ref() {
                    Some(policy) => policy.describe(level),
                    None => "sent as-is (this backend declares no reasoning control)".to_string(),
                }
            };
            let now = move || InForce {
                resolved: match policy.as_ref() {
                    Some(policy) => policy.describe(None),
                    None => "sent as-is (this backend declares no reasoning control)".to_string(),
                },
                ..InForce::default()
            };
            (describe, now)
        }

        let policy = reasoning::Policy::custom();
        let mut clamped = Live::bare(std::sync::Arc::new(Dial::new(None)));
        let (describe, now) = say(Some(policy));
        let said = clamped.apply("xhigh", &describe, &now).unwrap();
        assert!(said.contains("effort: xhigh"), "{said}");
        assert!(said.contains("xhigh → sends high"), "{said}");
        assert!(said.contains("--global xhigh"), "{said}");

        let off_only = reasoning::Policy {
            field: "reasoning_effort".into(),
            levels: Vec::new(),
            off: Some("none".into()),
            ..Default::default()
        };
        let (describe, now) = say(Some(off_only));
        let mut said = Live::bare(std::sync::Arc::new(Dial::new(None)))
            .apply("high", &describe, &now)
            .unwrap();
        assert!(said.contains("no levels"), "{said}");
        let (describe, now) = say(None);
        said = Live::bare(std::sync::Arc::new(Dial::new(None)))
            .apply("high", &describe, &now)
            .unwrap();
        assert!(said.contains("sent as-is"), "{said}");
    }
    /// A route that declares no default and a file that sets nothing: the report says nothing goes
    /// on the wire — the same answer the request body gives — instead of inventing the shipped
    /// level or leaving a bare `(unset)` to mean two different things (`#276`).
    #[test]
    fn an_unset_effort_says_nothing_is_sent_rather_than_naming_a_default() {
        let dial = Dial::new(None);
        let mut report = dial.in_force_report(None);
        report.resolved = "not sent: nothing asked and this backend declares no default".into();
        let said =
            super::report_with_default(&report, Mode::Hidden, DisplaySource::File, Mode::Folded);
        assert!(said.contains("effort: not sent\n"), "{said}");
        assert!(
            said.contains("not sent: nothing asked and this backend declares no default"),
            "the backend's reason is the sentence: {said}"
        );
        assert!(said.contains("display          hidden"), "{said}");

        // The shipped case: the file says nothing and the backend declares medium.
        let shipped = dial.in_force_report(Some(reasoning::SHIPPED_DEFAULT));
        let said =
            super::report_with_default(&shipped, Mode::Hidden, DisplaySource::File, Mode::Folded);
        assert!(
            said.contains("effort: medium (this backend's default; config.toml sets nothing)"),
            "{said}"
        );
    }
}
