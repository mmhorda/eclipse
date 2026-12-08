//! `eclipse verify`: does the thing this run built actually work?
//!
//! `doctor` answers "is each *configured* thing reachable". This answers a different question —
//! "does the artifact in this tree do what it claims" — and it answers it by running the
//! project's own commands rather than by asking a model to be careful. The measured reason is in
//! `#1229`: the same build, model and prompt produced a run that wrote a 48-assertion harness and
//! a run that shipped on `node --check` while reporting "verified", one draw apart. A gate that
//! depends on a model's mood is not a gate.
//!
//! ## Three verdicts, and why two would be a lie
//!
//! [`Verdict::Unverified`] is not [`Verdict::Pass`]. A phase that never ran, a recipe that declares
//! no test command, and a command that could not be started all report `Unverified`, because none
//! of them is evidence that the thing works. With two values the honest answer to "a single-file
//! game, no test harness" is `pass`, which is exactly the sentence `#1229` was filed about.
//!
//! The report's verdict is the **worst** of its phases (`Fail` > `Unverified` > `Pass`), so one
//! empty test phase cannot be averaged away by a green build.
//!
//! ## A recipe is declared, not guessed
//!
//! [`RECIPE_FILE`] in the project root is the source of truth. [`detect`] only *proposes* a recipe
//! for a tree it recognises, and never writes one: a harness that invents a recipe and then reports
//! green against its own invention has verified nothing. What detection can honestly do is narrow —
//! a `Cargo.toml`, a `package.json` with a `test` script, a single-file `index.html` — and where it
//! has no entry it says so ([`detect`] returns `None`) rather than producing a green no-op.
//!
//! A static-HTML tree is the case this module was written for, and detection deliberately gives it
//! a syntax `build` and **no** test command: parsing is all a generic detector can prove, so the
//! honest report is `Unverified` until a project commits a smoke harness of its own.

use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use thiserror::Error;

/// The file a project commits to say how it is verified.
pub const RECIPE_FILE: &str = ".eclipse/environment.json";

/// Per-phase ceiling. A recipe that needs longer than this says so with `--timeout`.
pub const DEFAULT_PHASE_TIMEOUT: Duration = Duration::from_secs(600);

/// How much of a phase's output rides back in the report. The whole point is the failing line,
/// which is at the end; a phase that printed a megabyte should not cost a megabyte of context.
const TAIL_BYTES: usize = 4096;

#[derive(Debug, Error)]
pub enum VerifyError {
    #[error("{path} is not a recipe this build understands: {why}")]
    BadRecipe { path: PathBuf, why: String },
    #[error("cannot write {path}: {why}")]
    Unwritable { path: PathBuf, why: String },
    #[error("no recognizable project at {0}. Write {1} to declare a recipe by hand")]
    NoRecipe(PathBuf, &'static str),
}

/// One step of a recipe. The order here is the order a run takes them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Bootstrap,
    Build,
    Test,
    Start,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Bootstrap => "bootstrap",
            Phase::Build => "build",
            Phase::Test => "test",
            Phase::Start => "start",
        }
    }

    /// Every phase, in run order.
    pub fn all() -> [Phase; 4] {
        [Phase::Bootstrap, Phase::Build, Phase::Test, Phase::Start]
    }

    /// Phases whose result is evidence about the artifact.
    ///
    /// `bootstrap` is setup — installing dependencies says nothing about whether anything works —
    /// so it runs but never moves the verdict. `build` and `test` always count, because a recipe
    /// that declares neither has checked nothing.
    ///
    /// `start` is deliberately **not** here: an undeclared start is a project with no server, not
    /// a missing check, and counting it would make every library and every static tree unverified
    /// forever. A *declared* start is reported where the phase is run, and reports `Unverified`
    /// while this build cannot execute it.
    fn is_evidence(self) -> bool {
        matches!(self, Phase::Build | Phase::Test)
    }

    pub fn parse(s: &str) -> Option<Phase> {
        Phase::all().into_iter().find(|p| p.name() == s.trim())
    }
}

/// The verdict for a phase, or for the run.
///
/// The declaration order is the comparison order, so `Pass < Unverified < Fail` and "the report is
/// the worst phase" is `max()`. Naming it that way is deliberate: a new verdict added above `Fail`
/// becomes the worst case, and one added below `Pass` can never hide a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    Unverified,
    Fail,
}

impl Verdict {
    pub fn name(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Unverified => "unverified",
            Verdict::Fail => "fail",
        }
    }

    /// Whether this verdict is evidence that the artifact works.
    pub fn is_proof(self) -> bool {
        self == Verdict::Pass
    }
}

/// Where a recipe came from.
///
/// A *declared* recipe is a promise the project made, in a file somebody committed. A *detected*
/// one is this build's guess about the shape of a tree. The distinction is not cosmetic: only a
/// declared recipe may stop a run, because blocking on a guess turns a wrong table entry into a
/// broken afternoon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    #[default]
    Declared,
    Detected,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::Declared => "declared",
            Source::Detected => "detected",
        }
    }

    /// Whether a report from this recipe may hold a run open. Only a promise may.
    pub fn may_block(self) -> bool {
        self == Source::Declared
    }
}

/// A project's declared way of being verified.
///
/// Every field but `name` is optional, so a recipe can be three lines for a small project. An
/// empty command list means "this phase does not exist here" and is reported as `Unverified` when
/// it is a phase whose result would have been evidence — see [`Phase::is_evidence`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub bootstrap: Vec<String>,
    #[serde(default)]
    pub build: Vec<String>,
    #[serde(default)]
    pub test: Vec<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub readiness_path: Option<String>,
    /// Why the recipe is shaped the way it is. Carried into the report so the next person does not
    /// re-derive a decision the project already made — `nox-fleet-monitor`'s `uv run pytest` exists
    /// because bare `pytest` resolves to an interpreter without the project's dependencies.
    #[serde(default)]
    pub evidence: Vec<String>,
}

/// The on-disk shape, versioned so a future change can migrate rather than guess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeFile {
    pub version: u32,
    pub recipe: Recipe,
}

impl Recipe {
    /// The commands this recipe declares for a phase; empty means the phase does not exist.
    pub fn commands(&self, phase: Phase) -> Vec<String> {
        match phase {
            Phase::Bootstrap => self.bootstrap.clone(),
            Phase::Build => self.build.clone(),
            Phase::Test => self.test.clone(),
            Phase::Start => self.start.clone().map(|c| vec![c]).unwrap_or_default(),
        }
    }
}

/// Load the recipe a project committed, if it has one.
pub fn load(root: &Path) -> Result<Option<Recipe>, VerifyError> {
    let path = root.join(RECIPE_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VerifyError::BadRecipe {
                path,
                why: e.to_string(),
            })
        }
    };
    let file: RecipeFile = serde_json::from_str(&text).map_err(|e| VerifyError::BadRecipe {
        path: path.clone(),
        why: e.to_string(),
    })?;
    Ok(Some(file.recipe))
}

/// Write a recipe into a project — the only path that ever creates one.
pub fn save(root: &Path, recipe: &Recipe) -> Result<PathBuf, VerifyError> {
    let dir = root.join(".eclipse");
    let path = dir.join("environment.json");
    let body = RecipeFile {
        version: 1,
        recipe: recipe.clone(),
    };
    let text = serde_json::to_string_pretty(&body).unwrap_or_default();
    let unwritable = |why: String| VerifyError::Unwritable {
        path: path.clone(),
        why,
    };
    std::fs::create_dir_all(&dir).map_err(|e| unwritable(e.to_string()))?;
    std::fs::write(&path, text + "\n").map_err(|e| unwritable(e.to_string()))?;
    Ok(path)
}

/// Propose a recipe for a tree, or `None`.
///
/// Detection is deliberately small and never writes. Each arm below is a shape that can be
/// verified without inventing what a good test is; a tree that matches none of them gets a plain
/// "no recognizable project" instead of a recipe that would report green while checking nothing.
pub fn detect(root: &Path) -> Option<Recipe> {
    if root.join("Cargo.toml").exists() {
        return Some(Recipe {
            name: "Cargo workspace".into(),
            kind: "rust".into(),
            build: vec!["cargo build --workspace".into()],
            test: vec!["cargo test --workspace".into()],
            evidence: vec![
                "Cargo.toml in the project root".into(),
                "`cargo test` builds what it tests, so the build phase proves the tree compiles \
                 on its own terms rather than through a test harness"
                    .into(),
            ],
            ..Recipe::default()
        });
    }
    if root.join("package.json").exists() {
        let test = std::fs::read_to_string(root.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| {
                v.get("scripts")
                    .and_then(|s| s.get("test"))
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string())
            });
        return Some(match test {
            Some(script) => Recipe {
                name: "Node package".into(),
                kind: "node".into(),
                build: vec!["npm run --if-present build".into()],
                test: vec![script],
                evidence: vec!["package.json in the project root, with a `test` script".into()],
                ..Recipe::default()
            },
            None => Recipe {
                name: "Node package (no test script)".into(),
                kind: "node".into(),
                build: vec!["npm run --if-present build".into()],
                evidence: vec![
                    "package.json with no `test` script: there is nothing here to run, so a \
                     green build is not evidence and the report stays unverified"
                        .into(),
                ],
                ..Recipe::default()
            },
        });
    }
    if let Ok(html) = std::fs::read_to_string(root.join("index.html")) {
        // A page with no inline script has nothing to parse. Proposing a build that would fail on
        // `None.group()` reports "does not pass" about a perfectly good document, so this arm
        // proposes nothing and says why.
        if !html.contains("<script") {
            return Some(Recipe {
                name: "Static HTML (no inline script)".into(),
                kind: "static-html".into(),
                evidence: vec![
                    "index.html in the project root, with no inline `<script>`".into(),
                    "There is nothing here for a generic detector to parse, so no phase is \
                     proposed: a document that renders is not a claim anyone can check from a \
                     shell"
                        .into(),
                ],
                ..Recipe::default()
            });
        }
        return Some(Recipe {
            name: "Static HTML app".into(),
            kind: "static-html".into(),
            // Parse the inline script. This is the only syntax gate a single file has, and it is
            // not evidence of behaviour — which is why `test` stays empty and the report says
            // unverified until the project commits a smoke harness.
            build: vec!["python3 -c \"import re;h=open('index.html').read();\
                 m=re.search(r'<script>(.*?)</script>',h,re.S);\
                 open('/tmp/eclipse-verify-app.js','w').write(m.group(1))\" \
                 && node --check /tmp/eclipse-verify-app.js"
                .into()],
            evidence: vec![
                "index.html in the project root".into(),
                "A single-file app has no build: the phase extracts the inline script and parses \
                 it, which proves syntax and nothing else"
                    .into(),
                "No test command is proposed on purpose: a generic detector cannot invent the \
                 assertions a game needs, so the honest verdict is unverified"
                    .into(),
            ],
            ..Recipe::default()
        });
    }
    if root.join("CMakeLists.txt").exists() {
        let cmake = std::fs::read_to_string(root.join("CMakeLists.txt")).unwrap_or_default();
        let ctest = cmake.contains("enable_testing") || cmake.contains("include(CTest)");
        return Some(Recipe {
            name: "CMake project".into(),
            kind: "cmake".into(),
            build: vec!["cmake -S . -B build && cmake --build build".into()],
            test: if ctest {
                vec!["ctest --test-dir build --output-on-failure".into()]
            } else {
                Vec::new()
            },
            evidence: vec![
                "CMakeLists.txt in the project root".into(),
                "The build configures into `build/` and compiles it: for C and C++ a compiler \
                 error is the one unambiguous piece of evidence the toolchain gives"
                    .into(),
                if ctest {
                    "CTest is enabled in the build, so the test phase is `ctest`".to_string()
                } else {
                    "CTest is not enabled, so there is nothing to run: a compile is not a working \
                     program, and the report stays unverified"
                        .to_string()
                },
            ],
            ..Recipe::default()
        });
    }
    if root.join("pyproject.toml").exists() {
        let declared = std::fs::read_to_string(root.join("pyproject.toml")).unwrap_or_default();
        let pytest = root.join("tests").is_dir()
            || root.join("test").is_dir()
            || declared.contains("pytest");
        return Some(Recipe {
            name: "Python project".into(),
            kind: "python".into(),
            build: vec!["python3 -m compileall -q .".into()],
            test: if pytest {
                vec!["python3 -m pytest -q".into()]
            } else {
                Vec::new()
            },
            evidence: vec![
                "pyproject.toml in the project root".into(),
                "The build compiles every module: it catches a syntax error and an import that \
                 cannot be found, and proves nothing about behaviour"
                    .into(),
                if pytest {
                    "pytest is present, so the test phase runs it".to_string()
                } else {
                    "No pytest and no tests directory, so nothing is run and the report stays \
                     unverified"
                        .to_string()
                },
            ],
            ..Recipe::default()
        });
    }
    if root.join("Makefile").exists() {
        // Recognised, and deliberately given no commands. `cargo test` means one thing; `make`
        // means whatever the author typed into the first target. A detector that runs it could
        // deploy, delete or upload on the strength of a file name.
        return Some(Recipe {
            name: "Makefile (nothing proposed)".into(),
            kind: "make".into(),
            evidence: vec![
                "Makefile in the project root".into(),
                "No phase is proposed on purpose: the default target may be a deploy or a delete, \
                 so running it is not this build's decision to make"
                    .into(),
                "Write .eclipse/environment.json naming the target that really builds and the one \
                 that really checks, and the report stops being unverified"
                    .into(),
            ],
            ..Recipe::default()
        });
    }
    None
}

/// What one phase did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseOutcome {
    pub phase: Phase,
    /// `None` when the recipe declares no command for this phase, which is why the phase is
    /// unverified rather than passed.
    pub command: Option<String>,
    pub verdict: Verdict,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// The last [`TAIL_BYTES`] of the phase's combined output.
    pub output_tail: String,
    /// Why this phase is not a pass, in the case where no command was run.
    pub note: Option<String>,
}

impl PhaseOutcome {
    fn not_declared(phase: Phase, why: &str) -> PhaseOutcome {
        PhaseOutcome {
            phase,
            command: None,
            verdict: Verdict::Unverified,
            exit_code: None,
            duration_ms: 0,
            output_tail: String::new(),
            note: Some(why.to_string()),
        }
    }

    fn skipped(phase: Phase, command: String) -> PhaseOutcome {
        PhaseOutcome {
            phase,
            command: Some(command),
            verdict: Verdict::Unverified,
            exit_code: None,
            duration_ms: 0,
            output_tail: String::new(),
            note: Some("not run: another phase was selected".into()),
        }
    }
}

/// The whole result, and the thing `--json` prints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub root: PathBuf,
    pub recipe: String,
    pub verdict: Verdict,
    pub phases: Vec<PhaseOutcome>,
    /// What the verdict is a judgement about: a promise the project made, or a guess this build
    /// made about the shape of the tree.
    pub source: Source,
    /// True when the recipe was written or changed during the run being judged. Such a report can
    /// never be a pass — the run that wrote the exam must not sit it.
    pub written_this_run: bool,
}

impl Report {
    /// The overall verdict is the worst phase's: a red test cannot be averaged away by a green
    /// build, and an unverified test cannot be turned into a pass by one either.
    fn conclude(phases: &[PhaseOutcome]) -> Verdict {
        phases
            .iter()
            .map(|p| p.verdict)
            .max()
            .unwrap_or(Verdict::Unverified)
    }
}

/// How to run a recipe.
#[derive(Debug, Clone)]
pub struct Options {
    /// Run only these phases. Their siblings are reported as unverified, not omitted, so a
    /// narrowed run cannot read as a full pass.
    pub only: Option<Vec<Phase>>,
    pub timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            only: None,
            timeout: DEFAULT_PHASE_TIMEOUT,
        }
    }
}

/// Run a recipe in `root` and report every phase.
///
/// `start` is deliberately not executed in this build: it needs a readiness poll and a teardown
/// that survives a phase which leaves a server behind, and a phase that silently did nothing is
/// worse than one that says so. A recipe that declares `start` therefore reports `Unverified` —
/// which is the three-verdict rule doing its job rather than a special case.
pub fn run(root: &Path, recipe: &Recipe, opts: &Options) -> Report {
    let mut phases = Vec::new();
    for phase in Phase::all() {
        let commands = recipe.commands(phase);
        let selected = opts.only.as_ref().is_none_or(|o| o.contains(&phase));
        if commands.is_empty() {
            if phase.is_evidence() {
                phases.push(PhaseOutcome::not_declared(
                    phase,
                    &format!("the recipe declares no {} commands", phase.name()),
                ));
            }
            continue;
        }
        for command in commands {
            if !selected {
                phases.push(PhaseOutcome::skipped(phase, command));
                continue;
            }
            if phase == Phase::Start {
                phases.push(PhaseOutcome {
                    phase,
                    command: Some(command),
                    verdict: Verdict::Unverified,
                    exit_code: None,
                    duration_ms: 0,
                    output_tail: String::new(),
                    note: Some(
                        "start and its readiness poll are not implemented in this build; a \
                         declared start phase cannot be a pass"
                            .into(),
                    ),
                });
                continue;
            }
            phases.push(execute(root, phase, &command, opts.timeout));
        }
    }
    let verdict = Report::conclude(&phases);
    Report {
        root: root.to_path_buf(),
        recipe: recipe.name.clone(),
        verdict,
        phases,
        source: Source::Declared,
        written_this_run: false,
    }
}

/// Run a recipe this build *proposed* rather than one the project declared.
///
/// The report is identical except for [`Report::source`], which is what stops a proposal from
/// ever blocking a run: see [`Source::may_block`].
pub fn run_detected(root: &Path, recipe: &Recipe, opts: &Options) -> Report {
    let mut report = run(root, recipe, opts);
    report.source = Source::Detected;
    report
}

/// Run one command in the project root, draining both pipes while it runs.
///
/// The drain threads are not an optimisation: reading a child's pipe only after it exits deadlocks
/// on any answer larger than a pipe buffer, and the symptom is a phase that "timed out" while the
/// command returned in milliseconds.
fn execute(root: &Path, phase: Phase, command: &str, timeout: Duration) -> PhaseOutcome {
    let started = Instant::now();
    let mut child = match Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return PhaseOutcome {
                phase,
                command: Some(command.to_string()),
                // A shell that will not start says nothing about the artifact.
                verdict: Verdict::Unverified,
                exit_code: None,
                duration_ms: started.elapsed().as_millis() as u64,
                output_tail: String::new(),
                note: Some(format!("could not start a shell: {e}")),
            };
        }
    };

    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = drain(stdout.map(|s| Box::new(s) as Box<dyn Read + Send>));
    let err = drain(stderr.map(|s| Box::new(s) as Box<dyn Read + Send>));

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                return PhaseOutcome {
                    phase,
                    command: Some(command.to_string()),
                    verdict: Verdict::Unverified,
                    exit_code: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output_tail: String::new(),
                    note: Some(format!("could not wait for the command: {e}")),
                }
            }
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let combined = combine(&stdout, &stderr);

    let (verdict, exit_code, note) = match status {
        Some(s) if s.success() => (Verdict::Pass, s.code(), None),
        Some(s) => (
            Verdict::Fail,
            s.code(),
            Some(match s.code() {
                Some(0) | None => "killed by a signal".to_string(),
                Some(code) => format!("exit code {code}"),
            }),
        ),
        None if timed_out => (
            Verdict::Fail,
            None,
            Some(format!("timed out after {}s", timeout.as_secs())),
        ),
        None => (Verdict::Fail, None, Some("did not finish".to_string())),
    };

    PhaseOutcome {
        phase,
        command: Some(command.to_string()),
        verdict,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        output_tail: combined,
        note,
    }
}

/// stdout then stderr, tail-limited. The failing line is usually the last thing written, and a
/// phase that printed a megabyte should not cost a megabyte of context.
fn combine(stdout: &[u8], stderr: &[u8]) -> String {
    let mut all = Vec::with_capacity(stdout.len() + stderr.len() + 1);
    all.extend_from_slice(stdout);
    if !stderr.is_empty() {
        if !all.is_empty() && !all.ends_with(b"\n") {
            all.push(b'\n');
        }
        all.extend_from_slice(stderr);
    }
    let text = String::from_utf8_lossy(&all).to_string();
    if text.len() <= TAIL_BYTES {
        return text;
    }
    let mut cut = text.len() - TAIL_BYTES;
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    format!("…{}", &text[cut..])
}

impl Report {
    /// The machine-readable shape `--json` prints.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "root": self.root,
            "recipe": self.recipe,
            "verdict": self.verdict.name(),
            "source": self.source.name(),
            "writtenThisRun": self.written_this_run,
            "phases": self.phases.iter().map(|p| serde_json::json!({
                "phase": p.phase.name(),
                "command": p.command,
                "verdict": p.verdict.name(),
                "exitCode": p.exit_code,
                "duration": p.duration_ms as f64 / 1000.0,
                "note": p.note,
                "outputTail": p.output_tail,
            })).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eclipse-verify-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn recipe(build: &[&str], test: &[&str]) -> Recipe {
        Recipe {
            name: "test".into(),
            build: build.iter().map(|s| s.to_string()).collect(),
            test: test.iter().map(|s| s.to_string()).collect(),
            ..Recipe::default()
        }
    }

    /// The whole feature in one assertion: parsing is not proof, so a recipe with a green build
    /// and no test command must not report pass. This is `#1229`'s measured failure — a run that
    /// shipped on `node --check` and called itself verified.
    #[test]
    fn an_empty_test_phase_is_unverified_and_never_a_pass() {
        let root = scratch("empty-test");
        let report = run(&root, &recipe(&["true"], &[]), &Options::default());
        assert_eq!(report.verdict, Verdict::Unverified);
        assert_eq!(report.phases.len(), 2, "build and test are both reported");
        let test = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Test)
            .expect("the test phase is in the report");
        assert_eq!(test.verdict, Verdict::Unverified);
        assert!(test.command.is_none());
    }

    #[test]
    fn a_failed_phase_makes_the_whole_report_fail() {
        let root = scratch("fail");
        let report = run(&root, &recipe(&["true"], &["exit 7"]), &Options::default());
        assert_eq!(report.verdict, Verdict::Fail);
        let test = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Test)
            .unwrap();
        assert_eq!(test.verdict, Verdict::Fail);
        assert_eq!(test.exit_code, Some(7));
        // A green build cannot average a red test away.
        let build = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Build)
            .unwrap();
        assert_eq!(build.verdict, Verdict::Pass);
    }

    #[test]
    fn a_recipe_that_builds_and_tests_is_a_pass() {
        let root = scratch("pass");
        let report = run(&root, &recipe(&["true"], &["true"]), &Options::default());
        assert_eq!(report.verdict, Verdict::Pass);
    }

    #[test]
    fn a_declared_start_phase_that_did_not_run_is_unverified() {
        let root = scratch("start");
        let mut r = recipe(&["true"], &["true"]);
        r.start = Some("exec sleep 60".into());
        let report = run(&root, &r, &Options::default());
        assert_eq!(
            report.verdict,
            Verdict::Unverified,
            "a start phase this build cannot run must not read as a pass"
        );
    }

    #[test]
    fn narrowing_the_phases_reports_the_rest_as_unverified_not_absent() {
        let root = scratch("only");
        let opts = Options {
            only: Some(vec![Phase::Test]),
            ..Options::default()
        };
        let report = run(&root, &recipe(&["true"], &["true"]), &opts);
        let build = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Build)
            .unwrap();
        assert_eq!(build.verdict, Verdict::Unverified);
        assert_eq!(report.verdict, Verdict::Unverified);
    }

    #[test]
    fn the_failing_output_rides_back_in_the_report() {
        let root = scratch("tail");
        let report = run(
            &root,
            &recipe(&[], &["echo 'the line that matters' && exit 1"]),
            &Options::default(),
        );
        let test = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Test)
            .unwrap();
        assert!(test.output_tail.contains("the line that matters"));
    }

    #[test]
    fn a_phase_that_outlives_its_timeout_fails_and_is_killed() {
        let root = scratch("timeout");
        let opts = Options {
            only: Some(vec![Phase::Test]),
            timeout: Duration::from_millis(150),
        };
        let report = run(&root, &recipe(&[], &["sleep 30"]), &opts);
        let test = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Test)
            .unwrap();
        assert_eq!(test.verdict, Verdict::Fail);
        assert!(test.note.as_deref().unwrap_or("").contains("timed out"));
    }

    #[test]
    fn detection_proposes_a_recipe_and_writes_nothing() {
        let root = scratch("detect");
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let proposed = detect(&root).expect("a Cargo.toml is a recipe this build recognises");
        assert_eq!(proposed.kind, "rust");
        assert_eq!(proposed.test, vec!["cargo test --workspace".to_string()]);
        assert!(
            !root.join(RECIPE_FILE).exists(),
            "detection must never create the file it proposes"
        );
    }

    #[test]
    fn a_tree_it_does_not_recognise_has_no_recipe() {
        let root = scratch("none");
        assert!(
            detect(&root).is_none(),
            "an unrecognised tree is a plain no, never a green no-op"
        );
    }

    #[test]
    fn a_static_html_tree_detects_syntax_only_and_reports_unverified() {
        let root = scratch("static");
        std::fs::write(
            root.join("index.html"),
            "<!DOCTYPE html><html><body><script>const a = 1;</script></body></html>",
        )
        .unwrap();
        let proposed = detect(&root).expect("a single-file app is a recognised shape");
        assert_eq!(proposed.kind, "static-html");
        assert!(
            proposed.test.is_empty(),
            "a generic detector cannot invent the assertions a game needs"
        );
        let report = run(&root, &proposed, &Options::default());
        assert_ne!(
            report.verdict,
            Verdict::Pass,
            "a parsed file is not a working one, whatever the parser said"
        );
    }

    #[test]
    fn a_cmake_tree_without_ctest_proposes_a_build_and_no_test() {
        let root = scratch("cmake-plain");
        std::fs::write(
            root.join("CMakeLists.txt"),
            "project(game CXX)\nadd_executable(game main.cpp)\n",
        )
        .unwrap();
        let proposed = detect(&root).expect("a CMakeLists.txt is a recognised shape");
        assert_eq!(proposed.kind, "cmake");
        assert!(proposed.build.iter().any(|c| c.contains("cmake --build")));
        assert!(
            proposed.test.is_empty(),
            "no CTest, so nothing is run and nothing is claimed"
        );
    }

    #[test]
    fn a_cmake_tree_with_ctest_proposes_the_test_runner() {
        let root = scratch("cmake-ctest");
        std::fs::write(
            root.join("CMakeLists.txt"),
            "project(game CXX)\nenable_testing()\n",
        )
        .unwrap();
        let proposed = detect(&root).unwrap();
        assert_eq!(
            proposed.test,
            vec!["ctest --test-dir build --output-on-failure".to_string()]
        );
    }

    #[test]
    fn a_python_tree_with_tests_proposes_pytest() {
        let root = scratch("python");
        std::fs::write(root.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        let proposed = detect(&root).expect("a pyproject.toml is a recognised shape");
        assert_eq!(proposed.kind, "python");
        assert_eq!(proposed.test, vec!["python3 -m pytest -q".to_string()]);
    }

    /// `make` may mean anything; a detector that runs it could deploy or delete on the strength
    /// of a file name, so the arm is recognised and given no commands at all.
    #[test]
    fn a_makefile_is_recognised_and_given_no_commands_at_all() {
        let root = scratch("make");
        std::fs::write(root.join("Makefile"), "all:\n\trm -rf /tmp/nothing-here\n").unwrap();
        let proposed = detect(&root).expect("a Makefile is recognised");
        assert_eq!(proposed.kind, "make");
        assert!(proposed.commands(Phase::Build).is_empty());
        assert!(proposed.commands(Phase::Test).is_empty());
        let report = run(&root, &proposed, &Options::default());
        assert_eq!(report.verdict, Verdict::Unverified);
    }

    #[test]
    fn a_detected_run_is_tagged_as_detected() {
        let root = scratch("detected-tag");
        std::fs::write(root.join("CMakeLists.txt"), "project(x CXX)\n").unwrap();
        let proposed = detect(&root).unwrap();
        let report = run_detected(&root, &proposed, &Options::default());
        assert_eq!(report.source, Source::Detected);
        assert!(!report.written_this_run);
        assert_eq!(report.to_json()["source"], "detected");
    }

    #[test]
    fn a_saved_recipe_round_trips() {
        let root = scratch("roundtrip");
        let r = recipe(&["cargo build"], &["cargo test"]);
        let path = save(&root, &r).expect("a recipe can be written");
        assert!(path.ends_with(RECIPE_FILE));
        assert_eq!(load(&root).expect("it loads"), Some(r));
    }

    #[test]
    fn a_missing_recipe_is_not_an_error_but_a_broken_one_is() {
        let root = scratch("broken");
        assert_eq!(load(&root).unwrap(), None);
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(root.join(RECIPE_FILE), "{ not json").unwrap();
        assert!(load(&root).is_err());
    }
}
