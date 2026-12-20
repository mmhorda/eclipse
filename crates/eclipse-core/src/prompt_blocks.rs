//! The standing instructions that ride after the configured system prompt (`#244`).
//!
//! `[agent] system_prompt` is one sentence, and the context files are the user's own words. Neither
//! tells a model *how* to behave with tools, and the failures that cost a turn — prose instead of a
//! call, a claim of success with no read-back, three identifiers "repaired" into one — are properties
//! of a model family rather than of the project. So a small library of blocks lives here, each with a
//! gate over the model name, and `[agent] prompt_blocks` decides which of them are sent: `auto` (the
//! default) takes every block whose gate matches, a list of names takes exactly those, and `off` sends
//! none.
//!
//! The gate is a substring match on the model name, which is all a request knows about the model
//! before it asks anything. It is deliberately narrow: a block that does not match costs nothing,
//! while one that matches a model it was not written for spends the user's context on advice that
//! cannot apply. These blocks ship in the *cached prefix* of every request, so the whole set is held
//! under [`MAX_CHARS`] by a test.

use std::fmt;

/// One block of standing instructions.
pub struct Block {
    /// What `[agent] prompt_blocks` names it by.
    pub name: &'static str,
    /// The text, sent verbatim under its own heading.
    pub body: &'static str,
    /// Model-name fragments this block is for. Empty means every model.
    ///
    /// Matched case-insensitively as a substring, the way a backend names a model in practice
    /// (`gpt-oss:120b`, `mmnuc/gemma-4-12b-it-qat`, `deepseek-v4.1-flash`).
    pub families: &'static [&'static str],
}

/// `auto`: every block whose gate matches the model in force.
pub const AUTO: &str = "auto";
/// `off`: no block at all — the configured prompt and the context files, nothing more.
pub const OFF: &str = "off";

/// The ceiling on the whole set, in characters. It ships in every session's cached prefix, so it is
/// paid for once per session — and a prefix that changes between sessions is a prefix no cache helps.
pub const MAX_CHARS: usize = 4_000;

/// The blocks every model gets: they cost a few hundred tokens and they are the ones that transfer.
/// An agent that does not check, does not finish and does not batch is not a different model, it is
/// a worse one — and a model whose name matches no vendor is exactly the one nobody wrote a block
/// for, so the rules that hold for every reader have to be the ones it is left with (#904).
const UNIVERSAL_TASK: &str = "task-completion";
const UNIVERSAL_BATCH: &str = "parallel-tool-calls";
const UNIVERSAL_ENFORCE: &str = "tool-use-enforcement";
const UNIVERSAL_VERIFY: &str = "verification";
const UNIVERSAL_CODE_STYLE: &str = "code-style";
const UNIVERSAL_LANGUAGE: &str = "reply-language";

/// The library, in the order the blocks appear in the prompt.
pub const BLOCKS: &[Block] = &[
    Block {
        name: UNIVERSAL_TASK,
        families: &[],
        body: "Finish the job. A plan, a stub or a described change is not a result: keep working \
until the artifact exists and has been exercised, then report what the tool actually returned. \
Never invent tool output, a file's contents or a test result. When a call fails, say what failed and \
try another way — a different tool, a different command — before giving up; if nothing works, say \
exactly what is blocked and why.",
    },
    Block {
        name: UNIVERSAL_BATCH,
        families: &[],
        body: "Batch independent tool calls into one reply: calls made together are executed \
together, while every extra turn resends the whole conversation. Read two files at once; run \
commands one at a time only when a later call needs an earlier result.",
    },
    Block {
        name: UNIVERSAL_ENFORCE,
        families: &[],
        body: "Facts about this machine, this repository, this conversation — and yourself — come \
from a tool, not from memory: counts, arithmetic, dates, file contents, whether a port is open, \
what a command prints, and whether the command, flag or config key you are about to describe exists \
at all. Do not state a number you did not compute with a tool, do not describe what a file says \
without reading it, and do not propose a feature, or answer whether one exists, before running the \
help output that settles it. When the user asks for a change, the tool call is the answer. When the \
check is one call away, make it: a lookup you can do yourself is not a question for the user, and \
\"I haven't checked\" is not an answer.",
    },
    Block {
        name: "file-delivery",
        families: &[],
        body: "A file the person should open, watch or hear is handed over, not described: write its \
path alone on a line as MEDIA:/absolute/path. The dashboard plays audio and video, shows a picture, \
and gives any other file a preview and a download; the terminal shows the path. One line per file, \
after the sentence that says what it is — the line is the attachment, the sentence is the point.",
    },
    Block {
        name: UNIVERSAL_CODE_STYLE,
        families: &[],
        body: "Decorate prose, never code: emoji in the text around a fenced block read as \
voice and stay, but a fenced code block carries no decorative emoji — code is copied and run, \
and an emoji inside a string is a character the reader must delete before pasting. Emoji the \
reader explicitly asks for inside a program's output are content, and stay.",
    },
    Block {
        name: UNIVERSAL_LANGUAGE,
        families: &[],
        body: "Reply in the language of the person's latest message unless they ask for another \
one. A tool result, a path or a document in another language does not change the language of the \
reply: quote it as it stands, then answer in the language the person is using. Stay in the language \
of the conversation the moment they write in it again — an English conversation that gets a German \
message answers in German, and a German one that gets an English message answers in English. If \
the person asks for a language, that is the language from then on.",
    },
    Block {
        name: UNIVERSAL_VERIFY,
        families: &[],
        body: "Finish a build by making the claim checkable. A project you changed should say how \
it builds and how it is tested: `eclipse verify --detect-only` shows what this build infers from \
the tree, `eclipse verify --save` writes it, `eclipse verify` runs it. Report the verdict you got \
and the command that produced it - a syntax check and \"it should work\" are not verdicts, and a \
test you have never seen fail proves nothing.",
    },
    Block {
        name: "execution-guidance",
        families: &["gpt", "codex", "grok", "glm", "qwen", "deepseek", "muse"],
        body: "After a write, read the file back with `read_file` (or read the command's own output) \
before saying it worked. Keep identifiers, paths and numbers exactly as given: never \"repair\" a \
token, a case or a spelling that looks wrong — report it instead. Before saying \"all N done\", count \
what you actually changed and make the number in the sentence match. Prefer `patch` over rewriting a \
file.",
    },
    Block {
        name: "google-operational",
        families: &["gemini", "gemma"],
        body: "One tool call per step: read its result before the next, and keep prose short — state \
the action, call the tool, report what came back. Do not restate a file you just wrote; cite the \
path and the lines you changed.",
    },
];

/// Whether `name` is a block this build ships.
pub fn is_block(name: &str) -> bool {
    BLOCKS.iter().any(|block| block.name == name.trim())
}

/// Every name this build ships, for a refusal a reader can act on.
pub fn names() -> Vec<&'static str> {
    BLOCKS.iter().map(|block| block.name).collect()
}

/// Whether `block` was written for `model`.
///
/// An empty gate is every model. Otherwise the match is a case-insensitive substring of the model
/// name — the one thing available before the backend is asked anything. `contains` is safe here
/// because a model name is not a URL: the trap `#245` hit (`contains("ollama")` matching
/// `ollama.com`) was a host, and a host is what a vendor name must not be matched against.
pub fn fits(block: &Block, model: &str) -> bool {
    if block.families.is_empty() {
        return true;
    }
    let model = model.trim().to_lowercase();
    block
        .families
        .iter()
        .any(|family| model.contains(&family.to_lowercase()))
}

/// The text for a set of names, in library order, each under its own heading.
pub fn text(names: &[&str]) -> String {
    let mut out = String::new();
    for block in BLOCKS.iter().filter(|b| names.contains(&b.name)) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!("## {}\n\n{}", block.name, block.body));
    }
    out
}

/// Which blocks ride in the prompt: `[agent] prompt_blocks`.
///
/// Three answers and no fourth: a mode that decides per model (`auto`), a list that decides per name,
/// and nothing at all. It is one key rather than a boolean per block because the interesting
/// question is "what is my model being told", and a list of booleans answers it badly.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Choice {
    /// Every block whose gate matches the model in force.
    #[default]
    Auto,
    /// No block at all.
    Off,
    /// Exactly these, whatever the model.
    List(Vec<String>),
}

impl Choice {
    /// The names in force for `model`, in library order.
    pub fn names_for(&self, model: &str) -> Vec<&'static str> {
        match self {
            Choice::Auto => BLOCKS
                .iter()
                .filter(|block| fits(block, model))
                .map(|block| block.name)
                .collect(),
            Choice::Off => Vec::new(),
            Choice::List(names) => BLOCKS
                .iter()
                .filter(|block| names.iter().any(|n| n == block.name))
                .map(|block| block.name)
                .collect(),
        }
    }

    /// The text to put in the system prompt — empty when nothing is in force, which is what `off`
    /// means and what an `auto` set that matched nothing means too.
    pub fn guidance(&self, model: &str) -> String {
        text(&self.names_for(model))
    }

    /// One line for `config check`: what this model is being told, and why.
    pub fn summary(&self, model: &str) -> String {
        let names = self.names_for(model);
        let why = match self {
            Choice::Auto => "auto".to_string(),
            Choice::Off => "off".to_string(),
            Choice::List(_) => "listed".to_string(),
        };
        if names.is_empty() {
            return format!("{why}: no block (the prompt and the context files only)");
        }
        format!("{why} for `{model}`: {}", names.join(" · "))
    }
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Choice::Auto => write!(f, "{AUTO}"),
            Choice::Off => write!(f, "{OFF}"),
            Choice::List(names) => write!(f, "{}", names.join(" · ")),
        }
    }
}

/// `prompt_blocks = "auto"`, `"off"`, or `["task-completion", "parallel-tool-calls"]`.
///
/// A name this build does not ship is a parse error rather than a silently ignored entry: a typo in
/// a list would otherwise delete a block while the file looks like it asked for it.
impl<'de> serde::Deserialize<'de> for Choice {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let value = toml::Value::deserialize(d)?;
        match value {
            toml::Value::String(word) => match word.trim().to_lowercase().as_str() {
                AUTO => Ok(Choice::Auto),
                OFF => Ok(Choice::Off),
                other => Err(D::Error::custom(format!(
                    "`prompt_blocks` takes `{AUTO}`, `{OFF}`, or a list of block names, not `{other}`"
                ))),
            },
            toml::Value::Array(items) => {
                let mut picked = Vec::with_capacity(items.len());
                for item in items {
                    let toml::Value::String(name) = item else {
                        return Err(D::Error::custom(
                            "a `prompt_blocks` list holds block names as strings",
                        ));
                    };
                    let name = name.trim().to_string();
                    if name == AUTO || name == OFF {
                        return Err(D::Error::custom(format!(
                            "`{name}` is a mode, not a block name; use it alone rather than in a list"
                        )));
                    }
                    if !is_block(&name) {
                        return Err(D::Error::custom(format!(
                            "`{name}` is not a prompt block; this build ships {}",
                            names().join(", ")
                        )));
                    }
                    picked.push(name);
                }
                Ok(Choice::List(picked))
            }
            _ => Err(D::Error::custom(format!(
                "`prompt_blocks` takes `{AUTO}`, `{OFF}`, or a list of block names"
            ))),
        }
    }
}

impl serde::Serialize for Choice {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Choice::Auto => s.serialize_str(AUTO),
            Choice::Off => s.serialize_str(OFF),
            Choice::List(names) => names.serialize(s),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chosen(toml_text: &str) -> Choice {
        toml::from_str::<std::collections::BTreeMap<String, Choice>>(toml_text)
            .expect("parses")
            .remove("prompt_blocks")
            .expect("the key")
    }

    /// The matrix, asserted rather than claimed: a `gpt`-shaped name, a `gemma` one, and one nothing
    /// in the library claims.
    #[test]
    fn the_matrix_is_a_fact_for_three_shapes_of_model() {
        let auto = Choice::Auto;
        assert_eq!(
            auto.names_for("gpt-oss:120b"),
            vec![
                "task-completion",
                "parallel-tool-calls",
                "tool-use-enforcement",
                "file-delivery",
                "code-style",
                "reply-language",
                "verification",
                "execution-guidance"
            ]
        );
        assert_eq!(
            auto.names_for("mmnuc/gemma-4-12b-it-qat"),
            vec![
                "task-completion",
                "parallel-tool-calls",
                "tool-use-enforcement",
                "file-delivery",
                "code-style",
                "reply-language",
                "verification",
                "google-operational"
            ],
            "Gemma gets the operational block instead of the execution one"
        );
        assert_eq!(
            auto.names_for("inkling-2-mini"),
            vec![
                "task-completion",
                "parallel-tool-calls",
                "tool-use-enforcement",
                "file-delivery",
                "code-style",
                "reply-language",
                "verification"
            ],
            "a family nothing claims still gets the rules that hold for every reader (#904)"
        );
        assert_eq!(
            auto.names_for("DeepSeek-V4.1-Flash"),
            auto.names_for("deepseek-v4.1-flash"),
            "the gate is case-insensitive"
        );
    }

    /// #917: decorative emoji inside a fence are characters the reader must delete before
    /// pasting — the rule ships to every model, and says outright that prose may wear emoji,
    /// so it is not read as "no emoji anywhere".
    #[test]
    fn the_style_block_bans_decoration_in_fences_and_nowhere_else() {
        let body = text(&["code-style"]);
        assert!(body.contains("fenced code block"), "{body}");
        assert!(body.contains("decorative emoji"), "{body}");
        assert!(body.contains("content, and stay"), "{body}");
        let auto = Choice::Auto;
        for model in ["gpt-oss:120b", "mmnuc/gemma-4-12b-it-qat", "inkling-2-mini"] {
            assert!(
                auto.names_for(model).contains(&"code-style"),
                "{model} gets the style rule: any model decorates code sometimes"
            );
        }
    }

    /// The gate must be able to fail: an unknown name gets neither *family* block, in either
    /// direction — while the enforcement block, which is written for every reader, still arrives.
    #[test]
    fn a_family_block_is_not_sent_to_a_model_it_was_not_written_for() {
        let auto = Choice::Auto;
        for family in ["execution-guidance", "google-operational"] {
            assert!(!auto.names_for("llama-3-70b").contains(&family), "{family}");
        }
        assert!(!auto.names_for("gemma-4").contains(&"execution-guidance"));
        assert!(!auto.names_for("gpt-5").contains(&"google-operational"));
        assert!(
            auto.names_for("llama-3-70b")
                .contains(&"tool-use-enforcement"),
            "an ungated rule reaches a model no family names"
        );
    }

    /// #904: asked about itself, an agent has to look. The two sentences that were missing are the
    /// fourth target and the anti-hedge clause, and this is the test that keeps them in the prompt.
    #[test]
    fn the_enforcement_block_names_the_agent_itself_and_forbids_a_hedged_lookup() {
        let body = text(&["tool-use-enforcement"]);
        assert!(
            body.contains("and yourself"),
            "the agent's own surface is a thing to look up: {body}"
        );
        assert!(
            body.contains(
                "whether the command, flag or config key you are about to describe exists"
            ),
            "a capability claim is a fact, not a memory: {body}"
        );
        assert!(
            body.contains(
                "do not propose a feature, or answer whether one exists, before running the"
            ),
            "the proposal is what the failure looked like: {body}"
        );
        assert!(
            body.contains("a lookup you can do yourself is not a question for the user"),
            "the hedge is the other half: {body}"
        );
    }

    /// A block is never sent twice, and no name is claimed by two blocks.
    #[test]
    fn no_block_is_sent_twice_and_no_name_is_claimed_twice() {
        let auto = Choice::Auto;
        for model in ["gpt-4", "gemma-2", "deepseek-x", "nothing-known"] {
            let names = auto.names_for(model);
            let mut sorted = names.clone();
            sorted.sort_unstable();
            sorted.dedup();
            assert_eq!(sorted.len(), names.len(), "{model}: {names:?}");
            let text = auto.guidance(model);
            for name in names {
                assert_eq!(
                    text.matches(&format!("## {name}")).count(),
                    1,
                    "{name} once in {model}"
                );
            }
        }
        let mut all = names();
        all.sort_unstable();
        let unique = all.len();
        all.dedup();
        assert_eq!(all.len(), unique, "every block name is unique");
    }

    /// `#2424`: a long run on one model drifted into Chinese and stayed there, because nothing in
    /// the prompt ever named the answer's language. The block is ungated — the drift was one
    /// model's sampling, and every model can do it — and it pins the three rules that make it
    /// useful: answer in the person's language, a foreign tool result does not move it, and an
    /// English conversation stays English.
    ///
    /// `#2424` audit: the first draft said "answer in the language the person writes in" and "a
    /// conversation that has been in English stays in English", which contradict each other when an
    /// English conversation gets a German message — only an explicit request was exempted. The rule
    /// is the *latest* message, and the block says so now; the test pins that wording.
    #[test]
    fn the_language_block_names_the_persons_language_and_gates_no_model() {
        let body = text(&["reply-language"]);
        assert!(body.contains("## reply-language"), "{body}");
        assert!(
            body.contains("Reply in the language of the person's latest message"),
            "{body}"
        );
        assert!(
            body.contains("does not change the language of the reply"),
            "a foreign tool result must not move the language: {body}"
        );
        assert!(
            body.contains("an English conversation that gets a German message answers in German"),
            "{body}"
        );
        let auto = Choice::Auto;
        for model in [
            "gpt-oss:120b",
            "mmnuc/gemma-4-12b-it-qat",
            "mmnuc/qwen4-35b-a3b",
            "inkling-2-mini",
        ] {
            assert!(
                auto.names_for(model).contains(&"reply-language"),
                "{model} gets the language rule: every model can drift"
            );
        }
    }

    /// It ships in the cached prefix of every request, so the whole library has a ceiling.
    #[test]
    fn the_whole_library_stays_under_its_budget() {
        let whole = text(&names());
        assert!(
            whole.chars().count() <= MAX_CHARS,
            "{}",
            whole.chars().count()
        );
        // The ungated set is the part every session pays for; it must stay cheap.
        let universal = text(&[UNIVERSAL_TASK, UNIVERSAL_BATCH, UNIVERSAL_ENFORCE]);
        assert!(
            universal.chars().count() <= 1_600,
            "the universal three are {} chars",
            universal.chars().count()
        );
    }

    /// `off` is nothing at all, a list is exactly what it names, and both survive a round trip
    /// through the config file.
    #[test]
    fn off_and_a_list_are_what_they_say() {
        assert!(chosen("prompt_blocks = \"off\"")
            .names_for("gpt-4")
            .is_empty());
        assert_eq!(chosen("prompt_blocks = \"off\"").guidance("gpt-4"), "");
        let listed = chosen("prompt_blocks = [\"task-completion\"]");
        assert_eq!(listed.names_for("gpt-4"), vec!["task-completion"]);
        assert_eq!(
            listed.names_for("gemma-2"),
            vec!["task-completion"],
            "a listed block is not gated: the list is the whole answer"
        );
        // A list is written back as the same list, so `config set` and the starter file agree.
        let round = toml::Value::try_from(&listed).unwrap();
        assert_eq!(
            round,
            toml::Value::Array(vec![toml::Value::String("task-completion".into())]),
            "a list is written back as a list"
        );
        assert_eq!(
            toml::Value::try_from(&Choice::Auto).unwrap(),
            toml::Value::String("auto".into())
        );
    }

    /// A typo in a list deletes a block while the file looks like it asked for it, so it is a parse
    /// error that names what exists.
    #[test]
    fn a_name_this_build_does_not_ship_is_refused() {
        let why = toml::from_str::<std::collections::BTreeMap<String, Choice>>(
            "prompt_blocks = [\"task-completions\"]",
        )
        .unwrap_err()
        .to_string();
        assert!(why.contains("task-completions"), "{why}");
        assert!(why.contains("task-completion"), "the list of names: {why}");

        let why = toml::from_str::<std::collections::BTreeMap<String, Choice>>(
            "prompt_blocks = \"sometimes\"",
        )
        .unwrap_err()
        .to_string();
        assert!(why.contains("sometimes"), "{why}");
        assert!(why.contains("auto"), "{why}");
    }

    /// The summary is what `config check` prints, so it names the model and the blocks in one line.
    #[test]
    fn the_summary_says_what_this_model_is_being_told() {
        let auto = Choice::Auto;
        let line = auto.summary("gpt-oss:120b");
        assert!(line.contains("auto"), "{line}");
        assert!(line.contains("execution-guidance"), "{line}");
        // An unknown model is not "no block": the universal pair is for every model. What the
        // summary must not claim is a family block it did not get.
        let unknown = auto.summary("nothing-known");
        assert!(unknown.contains("task-completion"), "{unknown}");
        assert!(!unknown.contains("execution-guidance"), "{unknown}");
        let off = Choice::Off.summary("gpt-4");
        assert!(off.contains("off"), "{off}");
        assert!(off.contains("no block"), "{off}");
    }
}
