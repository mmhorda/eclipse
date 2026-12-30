//! The slash commands, in one table.
//!
//! The plain REPL, the full-screen interface, `/help`, and Tab completion all read
//! [`COMMANDS`]. Before this the set lived in three places — the REPL's `match`, the
//! interface's `match`, and two hand-written `/help` strings — and they had already drifted:
//! the REPL's help named four commands and the interface's named seven.
//!
//! What the table does *not* hold is what a command does. Each front end keeps a plain
//! `match` on the canonical name, because the handlers need different things (the REPL prints,
//! the interface posts notes and asks its loop to open pickers, the server answers with events),
//! and a table of closures would need a shared context type that fits none of them. The drift
//! test in each front end closes the gap instead: every command the table says it serves must be
//! handled there.
//!
//! It lives here, in core, because there are four front ends now. The dashboard parses the same
//! lines (`#254`), and a table the server cannot read is a table the browser has to copy. The
//! Telegram lane (`#1095`) reads it too: a message that names a command is answered by the table
//! rather than handed to the model as prose.

/// Which interface has a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Front {
    /// The plain line REPL (`--plain`, or any stdout that is not a terminal).
    Repl,
    /// The full-screen interface.
    Tui,
    /// The dashboard in a browser (`eclipse-web`).
    Web,
    /// A chat lane: a bot answering on Telegram (`eclipse-gateway`). No screen and no keyboard —
    /// the line arrives as a message and the answer is a message back, so a command that needs a
    /// picker to be usable is not served here.
    Telegram,
}

impl Front {
    /// The name this front goes by in a sentence — `/help` never says "Front::Tui".
    pub fn place(self) -> &'static str {
        match self {
            Front::Repl => "the plain REPL",
            Front::Tui => "the full-screen interface",
            Front::Web => "the dashboard",
            Front::Telegram => "the Telegram lane",
        }
    }

    /// How to get to this front from another one: the half of the sentence a person can act on.
    pub fn enter(self) -> &'static str {
        match self {
            Front::Repl => "run eclipse --plain",
            Front::Tui => "run eclipse without --plain",
            Front::Web => "run eclipse-web",
            Front::Telegram => "message the bot",
        }
    }

    /// Whether a person is typing and watching. A `!` line means something only where this is
    /// true — see the `bang` module for what that promise costs.
    pub fn keyboard(self) -> bool {
        matches!(self, Front::Tui | Front::Repl)
    }

    /// The front one word, for the places a sentence would be wrong: the marker a restart leaves
    /// for the gateway that comes up (`maintenance::Marker::front`) and the environment a detached
    /// unit carries. Stable on purpose — it is written into a file a later build reads.
    pub fn word(self) -> &'static str {
        match self {
            Front::Repl => "repl",
            Front::Tui => "tui",
            Front::Web => "web",
            Front::Telegram => "telegram",
        }
    }
}

// The table reads better with the fronts as bare words: `&[Tui, Repl, Web]` is a sentence,
// `&[Front::Repl, Front::Tui, Front::Web]` is a type signature. Named, not globbed, so a new
// vocabulary word has to be added here on purpose.
use Front::{Repl, Telegram, Tui, Web};

/// Whether a command takes an argument, and how `/help` spells it.
///
/// The two are not the same question. `/model 3` still switches a model, but the way in is the
/// picker, and `[number|name]` in the table taught the syntax first — a reader memorised a shape
/// they never need. So a command can take an argument without the table advertising one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Args {
    /// Takes none, and `parse` refuses a trailing word: `/new something` must not start a session
    /// called "something".
    None,
    /// Takes one, and the table spells the shape after the name: `/set <key> <value>`.
    Shown(&'static str),
    /// Takes one, but the table does not spell it: the interactive way in is the one to learn.
    Unshown,
}

impl Args {
    /// Whether a trailing word is accepted at all. `Shown` and `Unshown` both say yes; they differ
    /// only in whether `/help` teaches the shape.
    pub fn takes(self) -> bool {
        !matches!(self, Args::None)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Command {
    /// The canonical word, with its slash: `/new`.
    pub name: &'static str,
    /// Other words that run the same command; `/resume` is also `/sessions`.
    pub aliases: &'static [&'static str],
    /// Whether an argument is accepted, and whether the table spells it. See [`Args`].
    pub args: Args,
    /// One line, no trailing full stop.
    pub help: &'static str,
    /// Every front end that has it, widest first. A list rather than a "both" shorthand: with three
    /// fronts the shorthand would mean "not the web", which is a reading nobody would guess and a
    /// bug waiting for the next front end. The order is only ever read by
    /// [`Command::unavailable_in`]'s sentence — `/help` and completion walk [`COMMANDS`].
    pub fronts: &'static [Front],
}

/// Every slash command, in the order `/help` and the menu list them.
///
/// `/clear`, `/resume` and `/model` have plain-text versions in the REPL (`#3009`): the REPL has
/// no screen to clear and no picker to open, but `/clear` is "new session" there, `/resume` is
/// the lane's numbered list, and `/model` lists then takes a number or a name.
pub const COMMANDS: &[Command] = &[
    Command {
        name: "/new",
        aliases: &[],
        args: Args::None,
        help: "start a new session",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/resume",
        aliases: &["/sessions"],
        // The TUI's way in is the picker, so the table does not teach a positional form there;
        // the lane and the plain REPL have no screen to open one, so they take `/resume <n|id>`
        // and say so in the answer (`#1494`, `#3009`). The argument is `Unshown` rather than
        // `Shown` for the picker's sake.
        args: Args::Unshown,
        help: "open a stored session",
        fronts: &[Tui, Repl, Telegram],
    },
    Command {
        name: "/retry",
        aliases: &[],
        args: Args::None,
        help: "run the last question again, without asking it twice",
        // `#2995`: every front that has a composer, not just the two terminal ones. A session that
        // ended on `interrupted` or `failed` needs a typed way back, and a front that cannot type
        // the word is one where the only way out is to rephrase the question. Telegram has no
        // Continue button for those two endings — the card exists for `budget` alone — so this is
        // the fallback there too.
        fronts: &[Tui, Repl, Web, Telegram],
    },
    // `#645`: stopping was three gestures (esc, ctrl+c, a button that relabels itself) and no
    // word. The dashboard has no keyboard at all, so the word is the only way to say it there —
    // and a run is the front end's own continuation as often as it is something a person started.
    Command {
        name: "/stop",
        aliases: &[],
        args: Args::None,
        help: "stop the run in flight",
        fronts: &[Tui, Web, Telegram],
    },
    Command {
        name: "/bg",
        aliases: &[],
        args: Args::Shown("<prompt>"),
        help: "start it as a task that keeps running after this prompt returns",
        fronts: &[Tui, Repl],
    },
    Command {
        name: "/tasks",
        aliases: &[],
        args: Args::Unshown,
        help: "the background runs: what each is doing, and how it ended",
        fronts: &[Tui, Repl],
    },
    // `#2701` follow-on: the feed of what this install has to tell you without being asked. Read
    // only here — `eclipse notices --ack` is the write, so one command owns it.
    Command {
        name: "/notices",
        aliases: &[],
        args: Args::Unshown,
        help: "what this install has to tell you: failed jobs, turns that died",
        fronts: &[Tui],
    },
    // `#723`: the region above the composer is the read-out; this is the word that expands one of
    // its sections, and, for the one section whose rows are sessions, the list `enter` acts in.
    Command {
        name: "/activity",
        aliases: &[],
        args: Args::Unshown,
        help: "everything the run is doing: plan, background, flares, queued, delegates",
        fronts: &[Tui],
    },
    // `#1166`: the terminal's half of the stop control the page puts on a panel row. One word for
    // both kinds of fired work — a flare run and a background session — because the person asking
    // is asking the same question either way: stop that.
    Command {
        name: "/cancel",
        aliases: &[],
        args: Args::Shown("<run|session>"),
        help: "stop a row of the panel: a flare run or a background session",
        fronts: &[Tui],
    },
    Command {
        name: "/model",
        aliases: &[],
        args: Args::Unshown,
        help: "pick a model (↑↓, enter)",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/route",
        aliases: &[],
        args: Args::Unshown,
        help: "pin this run to a lane (/route <name>), or say which one it is on",
        fronts: &[Tui],
    },
    Command {
        name: "/id",
        aliases: &[],
        args: Args::None,
        help: "show the current session id",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/profile",
        aliases: &[],
        args: Args::Unshown,
        help: "which profile, from which file, under which home (/profile list for all)",
        fronts: &[Tui, Repl],
    },
    Command {
        name: "/gateway",
        aliases: &["/platforms"],
        args: Args::None,
        help: "what the gateway is doing: its state, its age, its port and its jobs",
        fronts: &[Tui, Repl],
    },
    // `#1613`: a lane that can restart its own gateway instead of finding a shell. The reply has to
    // outlive the process that would send it, so the work is queued *after* the answer — see the
    // `maintenance` module. All four fronts, and the sentence says what it means on each.
    Command {
        name: "/restart",
        aliases: &[],
        args: Args::None,
        help: "restart the gateway (it says what that drops, then does it)",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    // `#1612`: `eclipse upgrade` as a command. `check` is the read half and takes no card — it
    // deliberately does not take the session lock, so asking mid-turn is not a conflict. The apply
    // half queues the binary outside the gateway's cgroup and reports back when it is up.
    Command {
        name: "/upgrade",
        aliases: &[],
        args: Args::Shown("[check]"),
        help: "move to the newest build (check asks whether there is one)",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/goal",
        aliases: &[],
        args: Args::Shown("<text>"),
        help: "a standing goal, worked on turn by turn until the judge says it is done",
        // All three: a goal is a row in the session store, so whichever process is running the
        // session can carry it — and the dashboard's gateway carries on with the tab closed.
        fronts: &[Tui, Repl, Web, Telegram],
    },
    // `#657`: the list of steps, read back. The same rows the panel above the prompt is drawn
    // from and the same rows the handoff quotes; `--all` is the one thing the panel leaves out.
    Command {
        name: "/plan",
        aliases: &[],
        args: Args::Shown("[--all]"),
        help: "the steps of the job in hand: what is left, in order, and which one is being done",
        fronts: &[Tui, Repl],
    },
    Command {
        name: "/loop",
        aliases: &[],
        args: Args::Shown("<interval> <prompt>"),
        help: "send this prompt back into this session every interval (status|pause|resume|stop)",
        // All three, and `Web` because the dashboard's gateway owns the timer there: a loop is the
        // one command whose meaning depends on which process is holding it, and every front has a
        // process. The line `/loop` answers with says which one.
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/cron",
        aliases: &[],
        args: Args::Unshown,
        help: "the scheduled jobs: the table, run <name> and logs <name> [n]",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/reasoning",
        aliases: &[],
        args: Args::Unshown,
        help: "how much it thinks, and how much of it is drawn (/reasoning high)",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/settings",
        aliases: &[],
        args: Args::None,
        help: "the keys this build reads, and what each is set to",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/set",
        aliases: &[],
        args: Args::Shown("<key> <value>"),
        help: "write one setting; the next run uses it",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/yolo",
        aliases: &[],
        args: Args::Unshown,
        help: "stop asking before every tool call, until /yolo off (this session only)",
        // The dashboard gets it too (#285), and only because it can now show it: a `yolo` word in
        // the stats row, in the alert colour, painted from the server's state. The switch lived on
        // the terminal's bar and nowhere else while the browser had no strip to put it on, and a
        // verb that turns the cards off and says nothing is worse than one that says where it
        // lives. `WebApprover` reads it per call and counts what it ran unasked.
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/status",
        aliases: &[],
        args: Args::None,
        help: "tokens, cache, timings for this process",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/compress",
        aliases: &["/compact"],
        args: Args::None,
        help: "replace this session's older turns with the compiled handoff now",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/archive",
        aliases: &[],
        args: Args::Unshown,
        help: "file this session away — out of the list, still in the search (list, off)",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/clear",
        aliases: &[],
        args: Args::None,
        help: "clear the transcript",
        fronts: &[Tui, Repl],
    },
    Command {
        name: "/help",
        aliases: &[],
        args: Args::None,
        help: "list the commands",
        fronts: &[Tui, Repl, Web, Telegram],
    },
    Command {
        name: "/exit",
        aliases: &["/quit"],
        args: Args::None,
        help: "quit",
        fronts: &[Tui, Repl],
    },
];

impl Command {
    /// `/set <key> <value>`: the name and its argument, as `/help` and the menu show it. A command
    /// whose arguments are `Unshown` is just its name — the table does not teach that syntax.
    pub fn label(&self) -> String {
        match self.args {
            Args::Shown(args) => format!("{} {args}", self.name),
            Args::None | Args::Unshown => self.name.to_string(),
        }
    }

    /// The word to put in the line for someone who has typed `prefix`: the name, unless only
    /// an alias starts with it — `/qu` completes to `/quit`, not to a command they did not type.
    pub fn spelling(&self, prefix: &str) -> &'static str {
        if self.name.starts_with(prefix) {
            return self.name;
        }
        self.aliases
            .iter()
            .copied()
            .find(|a| a.starts_with(prefix))
            .unwrap_or(self.name)
    }

    /// What completing `prefix` to this command leaves in the line. A command that takes an
    /// argument gets a space after it, so the next key is the argument.
    pub fn fill(&self, prefix: &str) -> String {
        let word = self.spelling(prefix);
        if self.args.takes() {
            format!("{word} ")
        } else {
            word.to_string()
        }
    }

    /// Whether `viewer` has this command.
    pub fn serves(&self, viewer: Front) -> bool {
        self.fronts.contains(&viewer)
    }

    /// Why this command does nothing in `here`, for the front end that was asked for it.
    ///
    /// Names every front that *does* have it, because a command can live in two of the three and
    /// naming one of them would send a person looking in the wrong place. The "how" half is the
    /// nearest way in: what to type after they have read it.
    pub fn unavailable_in(&self, here: Front) -> String {
        let elsewhere: Vec<Front> = self.fronts.iter().copied().filter(|f| *f != here).collect();
        let places: Vec<&str> = elsewhere.iter().map(|f| f.place()).collect();
        let how = elsewhere
            .iter()
            .find(|f| f.keyboard())
            .or_else(|| elsewhere.first())
            .map_or("", |f| f.enter());
        let list = match places.split_last() {
            Some((last, [])) => (*last).to_string(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
            None => "no interface".to_string(),
        };
        if how.is_empty() {
            format!("{} is only in {list}", self.name)
        } else {
            format!("{} is only in {list} ({how})", self.name)
        }
    }
}

/// The command a word names, by canonical name or alias, exactly.
pub fn lookup(word: &str) -> Option<&'static Command> {
    COMMANDS
        .iter()
        .find(|c| c.name == word || c.aliases.contains(&word))
}

/// The commands whose name or an alias starts with `prefix`, in table order, that `front` has.
pub fn matching(prefix: &str, front: Front) -> Vec<&'static Command> {
    COMMANDS
        .iter()
        .filter(|c| c.serves(front))
        .filter(|c| c.name.starts_with(prefix) || c.aliases.iter().any(|a| a.starts_with(prefix)))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Completion {
    Unique(&'static Command),
    Several(Vec<&'static Command>),
    None,
}

/// Whether `line` is a command word being typed: a leading `/` and no whitespace yet.
///
/// `complete` answers `None` for three different situations — prose, an argument, and a command
/// word with no match — and the menu has to tell them apart: the first two close it for good, the
/// third stays on screen saying so (#253).
pub fn is_command_word(line: &str) -> bool {
    line.starts_with('/') && !line.contains(char::is_whitespace)
}

/// What Tab does to `line`. Only while the command word is being typed: the line starts with
/// `/` and has no whitespace yet. Anything else — prose, or an argument — is `None`, so Tab
/// stays whatever the editor already made it.
pub fn complete(line: &str, front: Front) -> Completion {
    if !line.starts_with('/') || line.contains(char::is_whitespace) {
        return Completion::None;
    }
    let mut found = matching(line, front);
    match found.len() {
        0 => Completion::None,
        1 => Completion::Unique(found.remove(0)),
        _ => Completion::Several(found),
    }
}

/// A line that starts with `/`, resolved against what `front` has.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed<'a> {
    /// A command this interface has, with the text after the word (trimmed, maybe empty).
    Run(&'static Command, &'a str),
    /// A real command that only the other interface has.
    Elsewhere(&'static Command),
    /// No such command, or an argument given to one that takes none. Carries the line.
    Unknown(&'a str),
}

pub fn parse(line: &str, front: Front) -> Parsed<'_> {
    let line = line.trim();
    let (word, rest) = match line.split_once(char::is_whitespace) {
        Some((word, rest)) => (word, rest.trim()),
        None => (line, ""),
    };
    match lookup(word) {
        None => Parsed::Unknown(line),
        Some(c) if !c.serves(front) => Parsed::Elsewhere(c),
        Some(c) if !rest.is_empty() && !c.args.takes() => Parsed::Unknown(line),
        Some(c) => Parsed::Run(c, rest),
    }
}

/// The `/help` body for `front`: one line per command, in table order.
pub fn help(front: Front) -> String {
    let shown: Vec<&Command> = COMMANDS.iter().filter(|c| c.serves(front)).collect();
    let width = shown
        .iter()
        .map(|c| c.label().chars().count())
        .max()
        .unwrap_or(0)
        .max("!command".len());
    let mut lines: Vec<String> = shown
        .iter()
        .map(|c| {
            let also = if c.aliases.is_empty() {
                String::new()
            } else {
                format!(" (also {})", c.aliases.join(", "))
            };
            format!("{:<width$}  {}{also}", c.label(), c.help)
        })
        .collect();
    // Not a slash command — it has no name to complete and no menu entry — so it is named here,
    // where someone reads what the composer will accept. A leading bang changes what Enter does,
    // and something that changes what Enter does is not discoverable enough on its own.
    //
    // Only where `!` means something: the dashboard has no bang (`#283`), so naming a leading bang
    // there would teach a syntax that is prose.
    if front.keyboard() {
        lines.push(format!(
            "{:<width$}  run a shell command here: no turn, no tokens, nothing added to the session",
            "!command"
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(found: &[&Command]) -> Vec<&'static str> {
        found.iter().map(|c| c.name).collect()
    }

    /// An argument a command accepts but the table does not advertise still parses.
    ///
    /// `/model 3` is kept because a name is not always easy to type; what changed is the *hint*,
    /// so `/help` no longer teaches the positional form as the way to switch a model.
    #[test]
    fn an_unshown_argument_still_parses_but_is_not_in_the_table() {
        let help = help(Front::Tui);
        let model_row = help
            .lines()
            .find(|l| l.starts_with("/model"))
            .unwrap_or_default();
        assert!(
            model_row.contains("pick a model (↑↓, enter)"),
            "the row says what happens, in /resume's shape: {model_row:?}"
        );
        assert!(
            !help.contains("[number|name]"),
            "and no longer teaches the syntax the picker replaced:\n{help}"
        );
        assert!(
            help.contains("/set <key> <value>"),
            "a command whose arguments are the way in still spells them:\n{help}"
        );

        // Behaviour is untouched: a number or a name still resolves, and a command that takes no
        // argument still refuses one.
        match parse("/model 3", Front::Tui) {
            Parsed::Run(c, rest) => {
                assert_eq!(c.name, "/model");
                assert_eq!(rest, "3");
            }
            other => panic!("/model 3 must still run: {other:?}"),
        }
        assert!(matches!(
            parse("/new something", Front::Tui),
            Parsed::Unknown(_)
        ));
        assert!(matches!(parse("/model", Front::Tui), Parsed::Run(..)));
        // Completing it leaves a space, because the picker is not the only way in.
        let model = lookup("/model").expect("in the table");
        assert_eq!(model.fill("/mo"), "/model ");
        assert_eq!(model.label(), "/model", "and the label is just its name");
    }

    /// The three `None`s are not the same `None` (#253).
    #[test]
    fn a_command_word_is_told_apart_from_prose_and_from_an_argument() {
        assert!(is_command_word("/"));
        assert!(is_command_word("/cr"));
        assert!(
            is_command_word("/zzz"),
            "a word with no match is still a word"
        );
        assert!(!is_command_word(""));
        assert!(!is_command_word("hello"));
        assert!(!is_command_word("/cron brief"), "an argument is not a word");
        assert!(!is_command_word("/cron "), "a trailing space ends the word");
        // The menu's list for a word with no match is empty rather than `None`.
        assert!(matching("/zzz", Front::Tui).is_empty());
        let served = COMMANDS.iter().filter(|c| c.serves(Front::Tui)).count();
        assert_eq!(matching("/", Front::Tui).len(), served);
    }

    #[test]
    fn every_word_in_the_table_is_unique() {
        let mut words: Vec<&str> = COMMANDS
            .iter()
            .flat_map(|c| std::iter::once(c.name).chain(c.aliases.iter().copied()))
            .collect();
        let all = words.len();
        words.sort_unstable();
        words.dedup();
        assert_eq!(words.len(), all, "a name or alias is listed twice");
        assert!(words.iter().all(|w| w.starts_with('/')));
    }

    #[test]
    fn lookup_finds_a_name_or_an_alias_exactly() {
        assert_eq!(lookup("/resume").map(|c| c.name), Some("/resume"));
        assert_eq!(lookup("/sessions").map(|c| c.name), Some("/resume"));
        assert_eq!(lookup("/quit").map(|c| c.name), Some("/exit"));
        assert!(lookup("/re").is_none(), "a prefix is not a command");
        assert!(lookup("/NEW").is_none());
        assert!(lookup("new").is_none());
    }

    /// `#3041`: the `/route` help named one person's lane (`/route pc1`) as the example, so the
    /// table taught a route name that exists on one box and nowhere else.
    #[test]
    fn route_help_names_a_placeholder_not_a_personal_lane() {
        let route = lookup("/route").expect("in the table");
        assert!(!route.help.contains("pc1"), "{}", route.help);
        assert!(route.help.contains("/route <name>"), "{}", route.help);
    }

    /// `#1095`, `#1494`: the lane answers with the dashboard's own implementation, so it serves
    /// every command the dashboard serves; and it serves one more — `/resume` — which it answers
    /// itself, in the lane's own grammar, because a chat has no screen to open a picker on. A row
    /// that gains `Telegram` without gaining one of the two would be a command that answers "no
    /// implementation — that is a bug", so the difference between the two lists is pinned here.
    #[test]
    fn the_telegram_lane_serves_the_dashboard_s_commands_and_resume() {
        let web: Vec<&str> = names(&matching("/", Front::Web));
        let lane: Vec<&str> = names(&matching("/", Front::Telegram));
        for name in &web {
            assert!(
                lane.contains(name),
                "the lane lost a dashboard command: {name} ({lane:?})"
            );
        }
        let own: Vec<&str> = lane.iter().copied().filter(|n| !web.contains(n)).collect();
        assert_eq!(
            own,
            ["/resume"],
            "the lane's one command of its own: a numbered list, not a picker"
        );
        // `#3009`: the REPL also takes `/resume` (and `/model`, `/clear`) in plain-text form,
        // but that is the terminal's business, not the lane's.
        assert!(lookup("/resume").unwrap().serves(Front::Repl));
        // The lane's way in is an argument the table does not advertise, because the TUI's way
        // in is the picker (`commands.rs`: no screen, no picker — the row is not a picker here).
        let resume = lookup("/resume").expect("in the table");
        assert!(resume.args.takes(), "the lane answers `/resume <n|id>`");
        assert!(
            resume.serves(Front::Telegram) && resume.serves(Front::Tui),
            "both fronts, neither alone"
        );
        // `/clear` lives on the two terminals now (`#3009`), and the lane's refusal says so.
        let said = lookup("/clear")
            .expect("in the table")
            .unavailable_in(Front::Telegram);
        assert!(said.contains("the full-screen interface"), "{said}");
        assert!(said.contains("the plain REPL"), "{said}");
        assert!(
            !said.contains("Telegram lane"),
            "it is not offered here: {said}"
        );
        // No bang on a message lane: a `!command` there is prose, and `/help` must not teach it.
        assert!(!help(Front::Telegram).contains("!command"));
        assert!(help(Front::Telegram).contains("/help"));
        assert!(help(Front::Telegram).contains("/resume"));
    }

    #[test]
    fn matching_lists_names_and_aliases_in_table_order() {
        assert_eq!(
            names(&matching("/s", Front::Tui)),
            ["/resume", "/stop", "/settings", "/set", "/status"]
        );
        assert_eq!(names(&matching("/ses", Front::Tui)), ["/resume"]);
        assert_eq!(names(&matching("/qu", Front::Tui)), ["/exit"]);
        assert_eq!(
            names(&matching("/", Front::Tui)),
            [
                "/new",
                "/resume",
                "/retry",
                "/stop",
                "/bg",
                "/tasks",
                "/notices",
                "/activity",
                "/cancel",
                "/model",
                "/route",
                "/id",
                "/profile",
                "/gateway",
                "/restart",
                "/upgrade",
                "/goal",
                "/plan",
                "/loop",
                "/cron",
                "/reasoning",
                "/settings",
                "/set",
                "/yolo",
                "/status",
                "/compress",
                "/archive",
                "/clear",
                "/help",
                "/exit"
            ]
        );
        assert!(matching("/zzz", Front::Tui).is_empty());
    }

    #[test]
    fn matching_only_offers_what_the_front_end_has() {
        assert_eq!(
            names(&matching("/s", Front::Repl)),
            ["/resume", "/settings", "/set", "/status"]
        );
        assert_eq!(
            names(&matching("/", Front::Repl)),
            [
                "/new",
                "/resume",
                "/retry",
                "/bg",
                "/tasks",
                "/model",
                "/id",
                "/profile",
                "/gateway",
                "/restart",
                "/upgrade",
                "/goal",
                "/plan",
                "/loop",
                "/cron",
                "/reasoning",
                "/settings",
                "/set",
                "/yolo",
                "/status",
                "/compress",
                "/archive",
                "/clear",
                "/help",
                "/exit"
            ]
        );
        assert_eq!(names(&matching("/cl", Front::Repl)), ["/clear"]);
        assert_eq!(names(&matching("/cl", Front::Tui)), ["/clear"]);
    }

    #[test]
    fn complete_is_unique_several_or_none_by_how_many_match() {
        assert_eq!(
            complete("/ne", Front::Repl),
            Completion::Unique(&COMMANDS[0])
        );
        match complete("/s", Front::Tui) {
            Completion::Several(found) => {
                assert_eq!(
                    names(&found),
                    ["/resume", "/stop", "/settings", "/set", "/status"]
                )
            }
            other => panic!("expected several, got {other:?}"),
        }
        assert_eq!(complete("/zzz", Front::Tui), Completion::None);
        assert!(matches!(complete("/", Front::Tui), Completion::Several(_)));
    }

    #[test]
    fn complete_only_answers_while_the_command_word_is_being_typed() {
        for line in [
            "",
            "hello",
            "hello /ne",
            " /ne",
            "/new ",
            "/model gem",
            "/ne w",
        ] {
            assert_eq!(complete(line, Front::Tui), Completion::None, "{line:?}");
        }
    }

    #[test]
    fn an_alias_completes_to_the_alias_and_an_argument_command_gets_a_space() {
        // `/resume` takes an argument on the lane (`#1494`: `/resume <n|id>`), so the completion
        // leaves the space that argument goes in — the same shape `/model` has, and the picker
        // still opens on Enter with nothing typed after it.
        let resume = lookup("/resume").unwrap();
        assert_eq!(resume.fill("/ses"), "/sessions ");
        assert_eq!(resume.fill("/re"), "/resume ");
        assert_eq!(resume.fill("/"), "/resume ");
        assert_eq!(lookup("/model").unwrap().fill("/mo"), "/model ");
        assert_eq!(lookup("/exit").unwrap().fill("/qu"), "/quit");
        assert_eq!(lookup("/new").unwrap().fill("/ne"), "/new");
    }

    #[test]
    fn help_has_one_aligned_line_per_command_the_front_end_has() {
        let tui = help(Front::Tui);
        // One line per command, plus `!command`, which is not a command but does change what Enter
        // does and so has to be named where the commands are named.
        assert_eq!(tui.lines().count(), COMMANDS.len() + 1);
        assert!(tui.contains("!command"), "{tui}");
        assert!(
            tui.lines().last().unwrap().starts_with("!command"),
            "named last, where it is not mistaken for something completable: {tui}"
        );
        assert!(tui.contains("/resume"), "{tui}");
        assert!(tui.contains("(also /sessions)"), "{tui}");
        assert!(tui.contains("(also /quit)"), "{tui}");
        assert!(
            !tui.contains('`'),
            "no markdown in a plain-text table: {tui}"
        );
        // The help column starts at the same place on every line.
        let col = |l: &str, needle: &str| l.find(needle);
        assert_eq!(
            col(tui.lines().nth(1).unwrap_or(""), "open a stored"),
            // `/model` sits one more line down since `/cancel` joined the table (`#1166`), and one
            // more again since `/notices` did.
            col(tui.lines().nth(9).unwrap_or(""), "pick a model")
        );
        assert!(tui.lines().all(|l| l == l.trim_end()));

        let repl = help(Front::Repl);
        assert_eq!(
            repl.lines()
                .map(|l| l.split_whitespace().next().unwrap_or(""))
                .collect::<Vec<_>>(),
            [
                "/new",
                "/resume",
                "/retry",
                "/bg",
                "/tasks",
                "/model",
                "/id",
                "/profile",
                "/gateway",
                "/restart",
                "/upgrade",
                "/goal",
                "/plan",
                "/loop",
                "/cron",
                "/reasoning",
                "/settings",
                "/set",
                "/yolo",
                "/status",
                "/compress",
                "/archive",
                "/clear",
                "/help",
                "/exit",
                // Not a command — the one accepted line here that does not start with a slash —
                // but the REPL takes it, so it belongs where the accepted lines are listed.
                "!command"
            ]
        );
        // `#3009`: the four the plain REPL still does not have — a panel and a route header,
        // neither of which the plain REPL draws.
        for tui_only in ["/notices", "/activity", "/cancel", "/route"] {
            assert!(!repl.contains(tui_only), "{repl}");
        }
    }

    #[test]
    fn parse_resolves_aliases_and_separates_the_other_front_ends_commands() {
        assert_eq!(
            parse("/sessions", Front::Tui),
            Parsed::Run(lookup("/resume").unwrap(), "")
        );
        assert_eq!(
            parse("  /model  gemma ", Front::Tui),
            Parsed::Run(lookup("/model").unwrap(), "gemma")
        );
        assert_eq!(
            parse("/clear", Front::Repl),
            Parsed::Run(lookup("/clear").unwrap(), "")
        );
        assert_eq!(
            parse("/resume 3", Front::Repl),
            Parsed::Run(lookup("/resume").unwrap(), "3")
        );
        assert_eq!(
            parse("/model", Front::Repl),
            Parsed::Run(lookup("/model").unwrap(), "")
        );
        assert_eq!(parse("/nope", Front::Tui), Parsed::Unknown("/nope"));
        assert_eq!(parse("/new now", Front::Tui), Parsed::Unknown("/new now"));
        assert_eq!(parse("/", Front::Tui), Parsed::Unknown("/"));
    }

    /// Every row has to be reachable from somewhere, or it is a line in `/help` nobody can type.
    #[test]
    fn every_command_is_served_somewhere_and_listed_once() {
        for c in COMMANDS {
            assert!(
                !c.fronts.is_empty(),
                "{} is in the table with no front end to type it in",
                c.name
            );
            let mut seen = c.fronts.to_vec();
            seen.sort_by_key(|f| format!("{f:?}"));
            let before = seen.len();
            seen.dedup();
            assert_eq!(before, seen.len(), "{} names a front twice", c.name);
        }
    }

    /// `#254`: the dashboard reads this table too, and it may only ever be given what a terminal
    /// already has. Strict, not equal — a verb that exists in the browser and nowhere else would
    /// mean the table had grown a fourth opinion about what a command is.
    #[test]
    fn the_dashboards_verbs_are_a_strict_subset_of_the_terminals() {
        let web: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| c.serves(Front::Web))
            .map(|c| c.name)
            .collect();
        let terminal: Vec<&str> = COMMANDS
            .iter()
            .filter(|c| c.serves(Front::Repl) || c.serves(Front::Tui))
            .map(|c| c.name)
            .collect();
        assert!(
            web.iter().all(|n| terminal.contains(n)),
            "a command only the dashboard has: {web:?}"
        );
        assert!(
            web.len() < terminal.len(),
            "the web set is not a subset anyone has to think about: {web:?}"
        );
        // Named, so a verb cannot gain or lose the dashboard by accident: this is the list the
        // composer gives words to. Two deliberate absences — `/resume`, because opening a stored
        // session in the browser is the sidebar rather than a line to type, and `/yolo`, because
        // approvals off has to be *visible* and this surface has nowhere to show it (#285).
        // `/stop` is here because a keyboard is not how that surface says anything (#645).
        // `/retry` is here since `#2995`: the dashboard draws `▶ Continue` for a `budget` verdict,
        // and this is the typed way back for the two endings that have no card (`interrupted`,
        // `failed`). The model then reads *why* it is being asked again, which `/new` cannot say.
        // `/route` is the interface's alone: the page's model menu chooses a route together with a
        // model, which is the one front where "where the next turn goes" is part of picking what
        // answers, and the REPL takes `--route` when it starts (`#718`).
        assert_eq!(
            web,
            [
                "/new",
                "/retry",
                "/stop",
                "/model",
                "/id",
                "/restart",
                "/upgrade",
                "/goal",
                "/loop",
                "/cron",
                "/reasoning",
                "/settings",
                "/set",
                "/yolo",
                "/status",
                "/compress",
                "/archive",
                "/help"
            ]
        );
        assert!(
            !lookup("/resume").unwrap().serves(Front::Web),
            "opening a stored session is the sidebar, not a line to type"
        );
        // `#285`: the dashboard has the switch now, because it has a word to show it with. The
        // assertion that used to hold the absence is gone on purpose — it was there so a verb
        // could not be added to the browser by accident before the page could say it was on.
        assert!(lookup("/yolo").unwrap().serves(Front::Web));
    }

    #[test]
    fn an_unavailable_command_says_where_it_is() {
        // `#3009`: `/clear` is on both terminals now, so the dashboard is the front that hears
        // the sentence — and it names both, not one of them.
        let said = lookup("/clear").unwrap().unavailable_in(Front::Web);
        assert!(
            said.contains("only in the full-screen interface and the plain REPL"),
            "{said}"
        );
        assert!(said.contains("run eclipse without --plain"), "{said}");
        // Two fronts have `/bg`, so both are named: a sentence that picked one would send the
        // reader to the interface they may not be able to run.
        let bg = lookup("/bg").unwrap().unavailable_in(Front::Web);
        assert!(
            bg.contains("only in the full-screen interface and the plain REPL"),
            "{bg}"
        );
        assert!(bg.contains("run eclipse without --plain"), "{bg}");
        // And the other way round: a terminal-only verb asked for from the dashboard says so in
        // the dashboard's own words.
        let resume = lookup("/resume").unwrap().unavailable_in(Front::Web);
        assert!(
            resume.contains(
                "only in the full-screen interface, the plain REPL and the Telegram lane"
            ),
            "{resume}"
        );
        assert!(resume.contains("run eclipse without --plain"), "{resume}");
    }
}
