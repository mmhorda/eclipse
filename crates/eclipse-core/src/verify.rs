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
use std::time::{Duration, Instant, SystemTime};
use thiserror::Error;

/// The file a project commits to say how it is verified.
pub const RECIPE_FILE: &str = ".eclipse/environment.json";

/// Per-phase ceiling. A recipe that needs longer than this says so with `--timeout`.
pub const DEFAULT_PHASE_TIMEOUT: Duration = Duration::from_secs(600);

/// How much of a phase's output rides back in the report. The whole point is the failing line,
/// which is at the end; a phase that printed a megabyte should not cost a megabyte of context.
const TAIL_BYTES: usize = 4096;

/// What a drain is allowed to hold while a phase runs: [`TAIL_BYTES`] plus a character's worth, so
/// the report can open on a boundary the command wrote rather than in the middle of a glyph.
///
/// The distinction from [`TAIL_BYTES`] is memory, not output: a `test` that prints two gigabytes
/// used to sit in a `Vec` until the phase exited, which is an OOM in an agent that only wanted the
/// last four kilobytes (`#1276`).
const TAIL_HOLD: usize = TAIL_BYTES + 4;

/// How long a drain may take to end after its child has: a process that escaped the group can hold
/// the pipe open, and a report must not wait on one that will never answer (`#1275`).
const DRAIN_GRACE: Duration = Duration::from_secs(1);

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
        // `start` runs before `test`, because the server exists for the tests: a phase that boots
        // the thing under test after the tests have finished would be a phase that only proves a
        // process can be launched (`#1231`).
        [Phase::Bootstrap, Phase::Build, Phase::Start, Phase::Test]
    }

    /// Phases whose result is evidence about the artifact.
    ///
    /// `bootstrap` is setup — installing dependencies says nothing about whether anything works —
    /// so it runs but never moves the verdict. `build` and `test` always count, because a recipe
    /// that declares neither has checked nothing.
    ///
    /// `start` is deliberately **not** here: an undeclared start is a project with no server, not
    /// a missing check, and counting it would make every library and every static tree unverified
    /// forever. A *declared* start is reported where the phase is run — `serve` spawns it, polls
    /// `127.0.0.1:<port>` until it answers, and the phase passes or fails on that answer.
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
    /// What the report calls this project. Absent is allowed: a recipe written by hand, or by a
    /// model following `skills/verify-recipe/SKILL.md`, is about commands, and a missing name used to
    /// fail the whole load with `missing field name` (`#1295`).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub bootstrap: Vec<String>,
    #[serde(default)]
    pub build: Vec<String>,
    #[serde(default)]
    pub test: Vec<String>,
    /// How this project's files are formatted, as one argv with a literal `$FILE` element
    /// (`["rustfmt", "--edition", "2021", "$FILE"]`) — never a shell string, so there is no
    /// interpolation surface at all (`#1619`).
    ///
    /// Absent means "use the built-in table", which decides by extension and only for a project
    /// that has opted in (a `Cargo.toml`, a `prettier` dependency, a `go.mod`). Present and empty
    /// means "not this project": `format: []` beats the table, and a project that wants no
    /// formatting does not have to argue with a default. A command without `$FILE` is reported and
    /// not run — a formatter pointed at the wrong subject is worse than none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Vec<String>>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub readiness_path: Option<String>,
    /// Names of environment variables the recipe's commands need passed through from the process
    /// that runs them (`#1515`).
    ///
    /// A child gets [`crate::childenv::KEPT`] and nothing else, which is right for a build script
    /// that is not the agent — but a toolchain living in `CARGO_HOME`, `RUSTUP_HOME`, `VIRTUAL_ENV`
    /// or behind `http_proxy` then fails on configuration it never received, and the report blames
    /// the artifact. This is the project saying what it needs. Names, never values, so the file
    /// stays safe to commit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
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
    /// Which workspace a stored recipe was written for. Absent from a project's own file, where
    /// the location is the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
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

/// A recipe and the file it came from. The path matters: an edit during a run is what the
/// provenance stamp looks at, and it is no longer always the project's own file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub recipe: Recipe,
    pub path: PathBuf,
}

/// Where recipes live when a project has not committed one: `$ECLIPSE_HOME/recipes`.
///
/// The project's own `.eclipse/environment.json` travels with the code - it is the form that works
/// in CI and on somebody else's clone. This store is the other half: a workspace here is a scratch
/// directory that gets emptied, and a recipe that dies with a `rm -rf` is a recipe somebody has to
/// write twice. Same file, two homes; the project wins when both exist.
pub fn store_dir_in(env: crate::config::EnvFn<'_>) -> Option<PathBuf> {
    crate::config::home_root(env).map(|root| root.join("recipes"))
}

/// The store this process reads and writes.
pub fn store_dir() -> Option<PathBuf> {
    store_dir_in(&crate::config::process_env)
}

/// A stable key for a workspace path: FNV-1a over the canonical path.
///
/// Stable across builds and releases (`DefaultHasher` is not), and dependency-free. Canonicalising
/// is what makes `/x/y`, `/x/y/` and a symlink to it one project. The key is a *path*, so a
/// workspace that is deleted and re-used inherits the old recipe - which is why the file records
/// its workspace, and why the command prints the path it read.
pub fn path_key(root: &Path) -> String {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn canonical(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

fn read_recipe_file(path: &Path) -> Result<Option<RecipeFile>, VerifyError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(VerifyError::BadRecipe {
                path: path.to_path_buf(),
                why: e.to_string(),
            })
        }
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| VerifyError::BadRecipe {
            path: path.to_path_buf(),
            why: e.to_string(),
        })
}

/// The project a recipe file is *about* (`#2478`): the `workspace` a stored recipe names, or the
/// directory holding `.eclipse/environment.json` for a project's own file. `None` when the path is
/// neither. The distinction matters: a stored recipe's parent is the store, not a project.
pub fn recipe_project(path: &Path) -> Option<PathBuf> {
    if let Ok(Some(file)) = read_recipe_file(path) {
        if let Some(workspace) = &file.workspace {
            return Some(PathBuf::from(workspace));
        }
    }
    let eclipse = path.parent()?;
    if eclipse.file_name()? != ".eclipse" {
        return None;
    }
    eclipse.parent().map(Path::to_path_buf)
}

/// Find the recipe for `root`: the project's own file first, then the store.
pub fn resolve_in(root: &Path, store: Option<&Path>) -> Result<Option<Loaded>, VerifyError> {
    let local = root.join(RECIPE_FILE);
    if let Some(file) = read_recipe_file(&local)? {
        return Ok(Some(Loaded {
            recipe: file.recipe,
            path: local,
        }));
    }
    let Some(store) = store else {
        return Ok(None);
    };
    let path = store.join(format!("{}.json", path_key(root)));
    let Some(file) = read_recipe_file(&path)? else {
        return Ok(None);
    };
    // The name is a hash, so the file says which workspace it is for. A mismatch means this is not
    // ours - a collision, a copied file, a store carried between machines - and silence is right.
    if let Some(saved_for) = file.workspace.as_deref() {
        if canonical(Path::new(saved_for)) != canonical(root) {
            return Ok(None);
        }
    }
    Ok(Some(Loaded {
        recipe: file.recipe,
        path,
    }))
}

/// Find the recipe for `root`, using this process's store.
pub fn resolve(root: &Path) -> Result<Option<Loaded>, VerifyError> {
    resolve_in(root, store_dir().as_deref())
}

/// Load the recipe for a project, if it has one anywhere.
pub fn load(root: &Path) -> Result<Option<Recipe>, VerifyError> {
    Ok(resolve(root)?.map(|loaded| loaded.recipe))
}

fn write_recipe(path: &Path, body: &RecipeFile) -> Result<(), VerifyError> {
    let unwritable = |why: String| VerifyError::Unwritable {
        path: path.to_path_buf(),
        why,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| unwritable(e.to_string()))?;
    }
    let text = serde_json::to_string_pretty(body).unwrap_or_default();
    // Written beside the target and renamed: a half-written recipe is a promise nobody made.
    let staging = path.with_extension("json.tmp");
    std::fs::write(&staging, text + "\n").map_err(|e| unwritable(e.to_string()))?;
    std::fs::rename(&staging, path).map_err(|e| unwritable(e.to_string()))
}

/// Write a recipe into the project itself, whatever the store says.
pub fn save_local(root: &Path, recipe: &Recipe) -> Result<PathBuf, VerifyError> {
    let path = root.join(RECIPE_FILE);
    write_recipe(
        &path,
        &RecipeFile {
            version: 1,
            workspace: None,
            recipe: recipe.clone(),
        },
    )?;
    Ok(path)
}

/// Write a recipe - the only path that ever creates one.
///
/// A project that already committed `.eclipse/environment.json` keeps it there, rather than
/// silently forking the source of truth; otherwise the recipe goes to the store, where it outlives
/// a wiped workspace.
pub fn save_in(root: &Path, recipe: &Recipe, store: Option<&Path>) -> Result<PathBuf, VerifyError> {
    let local = root.join(RECIPE_FILE);
    if local.exists() {
        return save_local(root, recipe);
    }
    let Some(store) = store else {
        return Err(VerifyError::Unwritable {
            path: local,
            why: "no config directory to keep a recipe store in".into(),
        });
    };
    let path = store.join(format!("{}.json", path_key(root)));
    write_recipe(
        &path,
        &RecipeFile {
            version: 1,
            workspace: Some(canonical(root).to_string_lossy().into_owned()),
            recipe: recipe.clone(),
        },
    )?;
    Ok(path)
}

/// Write a recipe, using this process's store.
pub fn save(root: &Path, recipe: &Recipe) -> Result<PathBuf, VerifyError> {
    // A unit test that reaches this would write into the developer's real `$ECLIPSE_HOME`. Tests
    // use `save_in` with a store of their own; anything else is a mistake worth failing on rather
    // than a stray file in somebody's home.
    #[cfg(test)]
    {
        let _ = (root, recipe);
        panic!("a unit test must call save_in with its own store, not save");
    }
    #[cfg(not(test))]
    {
        save_in(root, recipe, store_dir().as_deref())
    }
}

/// The bodies of the inline `<script>` elements of an HTML document, in source order.
///
/// A tag may carry attributes — `type="module"`, `src="app.js"` — and its body still begins after
/// the tag's own `>`, so the arm cannot be decided by the bare prefix `<script` (`#1375`). An
/// element with a `src` has no body, and no body is not a script to parse.
fn inline_scripts(html: &str) -> Vec<&str> {
    const OPEN: &str = "<script";
    const CLOSE: &str = "</script>";
    let mut bodies = Vec::new();
    let mut from = 0;
    while let Some(at) = html[from..].find(OPEN).map(|i| from + i) {
        let Some(gt) = html[at..].find('>') else {
            break;
        };
        let body = at + gt + 1;
        // Only the closing tag ends a body; a `</script>` inside a JavaScript string is not one in
        // HTML parsing either.
        let Some(end) = html[body..].find(CLOSE) else {
            break;
        };
        let text = &html[body..body + end];
        if !text.trim().is_empty() {
            bodies.push(text);
        }
        from = body + end + CLOSE.len();
    }
    bodies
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
        // proposes nothing and says why. `<script src=…>` is the common case of "no body", not an
        // edge: the arm used to decide on the bare prefix `<script`, and then propose a build whose
        // regex only matched a literal `<script>` tag (`#1375`).
        if inline_scripts(&html).is_empty() {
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
            //
            // The tag may carry attributes and there may be more than one script, so the extraction
            // takes every `<script …>…</script>` body and joins them; a body-less element
            // (`src`, or an empty tag) contributes nothing and never leaves the group empty, which
            // is the `None.group()` crash this recipe used to hand back (`#1375`).
            //
            // The parser's status is carried past the cleanup (`#1956`): `rm -f` succeeds, so a
            // trailing `; rm -f` replaced a failing `node --check` with exit 0 and the phase read
            // as a pass. A `node --check` that fails must fail the build.
            build: vec!["js=$(python3 -c \"import os,re,tempfile;\
                 h=open('index.html').read();\
                 b=[s for s in re.findall(r'<script\\b[^>]*>(.*?)</script>',h,re.S) if s.strip()];\
                 f=tempfile.mkstemp(prefix='eclipse-verify-app-',suffix='.js');\
                 os.write(f[0],'\\n'.join(b).encode());os.close(f[0]);print(f[1])\") \
                 && { node --check \"$js\"; rc=$?; rm -f \"$js\"; exit $rc; }"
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
    // A bare script tree: Python in the root, and no `pyproject.toml` to say how it is run. Without
    // this arm "write me a small script" produced a tree `verify` refused to recognise, so the honest
    // answer was also the useless one (#1244).
    let python_in_root = std::fs::read_dir(root)
        .map(|entries| {
            entries.flatten().any(|entry| {
                let path = entry.path();
                (path.is_dir()
                    && matches!(
                        entry.file_name().to_string_lossy().as_ref(),
                        "tests" | "test"
                    ))
                    || path.extension().map(|ext| ext == "py").unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if python_in_root {
        // A test file beside the code counts as much as a `tests/` directory: both are the project
        // saying there is something to run.
        let named_test = std::fs::read_dir(root)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    name.starts_with("test_") && name.ends_with(".py")
                })
            })
            .unwrap_or(false);
        let pytest = named_test || root.join("tests").is_dir() || root.join("test").is_dir();
        return Some(Recipe {
            name: "Python script".into(),
            kind: "python".into(),
            build: vec!["python3 -m compileall -q .".into()],
            test: if pytest {
                vec!["python3 -m pytest -q".into()]
            } else {
                Vec::new()
            },
            evidence: vec![
                "a .py file in the project root, and no pyproject.toml".into(),
                "The build compiles every module: it catches a syntax error and an import that \
                 cannot be found, and proves nothing about behaviour"
                    .into(),
                if pytest {
                    "A test file or a tests directory is present, so the test phase runs pytest"
                        .to_string()
                } else {
                    "No test file and no tests directory, so nothing is run and the report stays \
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

    /// A phase the run was stopped before reaching. Unverified, because nothing was proven: a
    /// cancelled run must never read as a pass (`#1456`).
    fn not_reached(phase: Phase, command: String) -> PhaseOutcome {
        PhaseOutcome {
            phase,
            command: Some(command),
            verdict: Verdict::Unverified,
            exit_code: None,
            duration_ms: 0,
            output_tail: String::new(),
            note: Some("not run: the run was cancelled".into()),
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
    ///
    /// `#2837`: `bootstrap` is the one phase that never moves the verdict — `Phase::is_evidence`
    /// says so in its doc comment, and it is the phase that only installs dependencies. Taking the
    /// max over every outcome let a bootstrap that failed (or was skipped by `--only`) turn a
    /// passing `build` and `test` into `fail` or `unverified`. `start` still counts: a declared
    /// start that died is a fact about the artifact.
    fn conclude(phases: &[PhaseOutcome]) -> Verdict {
        phases
            .iter()
            .filter(|p| p.phase != Phase::Bootstrap)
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
    /// How long a declared `start` gets to answer before the phase fails. Apart from [`timeout`]
    /// on purpose: five minutes is a generous build and a very long hang, and a server that is
    /// still not answering after thirty seconds is not about to.
    pub ready_timeout: Duration,
    /// The person's Stop, when the caller has one (`#1456`).
    ///
    /// `None` is `eclipse verify` on a terminal, where a person is waiting on the answer and
    /// blocking is the whole point. The gate inside a run passes the run's own `Cancel` instead,
    /// so a `cargo test` phase is torn down when Stop is pressed rather than run to completion on
    /// a worker every other session shares.
    pub stop: Option<crate::cancel::Cancel>,
}

/// Long enough for an interpreter to load and bind, short enough that a server that will never
/// answer is a `fail` rather than a run nobody is watching.
pub const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(30);

impl Default for Options {
    fn default() -> Self {
        Options {
            only: None,
            timeout: DEFAULT_PHASE_TIMEOUT,
            ready_timeout: DEFAULT_READY_TIMEOUT,
            stop: None,
        }
    }
}

/// Run a recipe in `root` and report every phase.
///
/// A declared `start` is spawned and polled, not skipped: `serve` runs it in its own process
/// group, waits for something to answer on `127.0.0.1:<port>` — a TCP connect, plus an HTTP
/// request when the recipe names a `readiness_path` — and the phase passes on that answer and
/// fails when the process exits or `ready_timeout` expires. What it started then stays up for the
/// phases after it and is torn down when the report is done (`#1231`). A `start` that declares no
/// `port` has nothing to poll and reports `Unverified`: a server that has only been launched is
/// not a server that answers.
pub fn run(root: &Path, recipe: &Recipe, opts: &Options) -> Report {
    let mut phases = Vec::new();
    // A `start` that answered stays up for the phases after it, and is torn down once they are all
    // done: the server exists for the tests, not for the rest of the day (#1231).
    let mut serving: Option<Server> = None;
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
            // `#1676`: a declared but blank command is not evidence of anything. It used to be run
            // (`/bin/sh -c "   "` exits 0) and counted as a pass for a phase that never did work.
            if command.trim().is_empty() {
                phases.push(PhaseOutcome::not_declared(
                    phase,
                    &format!("the recipe declares a blank {} command", phase.name()),
                ));
                continue;
            }
            if !selected {
                phases.push(PhaseOutcome::skipped(phase, command));
                continue;
            }
            // `#1456`: a cancelled run starts no new phase. What it already ran stays in the
            // report, unverified, because the recipe never finished saying anything.
            if opts.stop.as_ref().is_some_and(|stop| stop.is_cancelled()) {
                phases.push(PhaseOutcome::not_reached(phase, command));
                continue;
            }
            if phase == Phase::Start {
                let (outcome, server) = serve(root, &command, recipe, opts);
                phases.push(outcome);
                serving = server;
                continue;
            }
            phases.push(execute(
                root,
                phase,
                &command,
                &recipe.env,
                opts.timeout,
                opts.stop.as_ref(),
            ));
        }
    }
    // Every other phase has had its turn: whatever the start left running does not outlive the
    // report, and the note says which of the two it was.
    if let Some(server) = serving {
        teardown(server, &mut phases);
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

/// A declared `start` that answered, kept alive so the phases after it can talk to it.
struct Server {
    child: std::process::Child,
    /// Where the server's output went. A pipe would fill and wedge a server that outlives one
    /// phase, so it writes to a file this process can tail when something goes wrong.
    log: PathBuf,
    port: u16,
    ready_ms: u64,
}

/// Start the server a recipe declares, and wait until it answers.
///
/// Readiness is a TCP connect, plus an HTTP request when the recipe names a `readiness_path`. Any
/// status counts, including 404: the claim is "the process is listening and speaking HTTP", not
/// "the route exists", and the second thing is what a test is for.
fn serve(
    root: &Path,
    command: &str,
    recipe: &Recipe,
    opts: &Options,
) -> (PhaseOutcome, Option<Server>) {
    let started = Instant::now();
    let outcome = |verdict: Verdict, exit: Option<i32>, tail: String, note: String| PhaseOutcome {
        phase: Phase::Start,
        command: Some(command.to_string()),
        verdict,
        exit_code: exit,
        duration_ms: started.elapsed().as_millis() as u64,
        output_tail: tail,
        note: Some(note),
    };

    // A start with nowhere to poll is not a check. Saying so beats starting a server nobody asked
    // anything of and calling the phase whatever it did next.
    let Some(port) = recipe.port else {
        return (
            outcome(
                Verdict::Unverified,
                None,
                String::new(),
                "the recipe declares a start command but no `port`, so there is nothing to poll: \
                 a server that has only been launched is not a server that answers"
                    .into(),
            ),
            None,
        );
    };

    // A name this run made rather than one anybody can predict or sit in front of (`#1516`):
    // `File::create` at a fixed path follows a symlink planted there and truncates whatever it
    // points at, and two runs at once would share one log.
    let (log, sink) = match fresh_temp_file("eclipse-verify-start-", ".log") {
        Ok((path, file)) => (path, file),
        Err(e) => {
            return (
                outcome(
                    Verdict::Unverified,
                    None,
                    String::new(),
                    format!("could not open a log for the start phase: {e}"),
                ),
                None,
            )
        }
    };
    let errors = sink.try_clone().ok();

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(sink));
    if let Some(errors) = errors {
        cmd.stderr(Stdio::from(errors));
    }
    // `#1378`: a recipe is the project's own command, run for the project and not for Eclipse, so it
    // gets the scrubbed child environment. Inherited, it carried whatever this process holds — a
    // provider key, `GITHUB_TOKEN`, the lot — into a third-party build or test script that has no
    // use for any of it. The commands still need `PATH`, which `childenv` supplies from the login
    // floor rather than from this process (`#1109`).
    crate::childenv::scrub(&mut cmd);
    // And the names the recipe declared, which is the project's own answer to the scrubbing
    // (`#1515`) — the same call `execute` makes, so a `start` and a `test` in one recipe see the
    // same environment.
    pass_env(&mut cmd, &recipe.env);
    // Its own process group, so teardown reaches the server a shell started and did not wait for.
    // Killing the shell alone leaves a listening orphan behind.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            // `#2129`: the log was made before the shell, and every way out of this function owns
            // its removal — nothing else ever opens this name.
            let _ = std::fs::remove_file(&log);
            return (
                outcome(
                    Verdict::Unverified,
                    None,
                    String::new(),
                    format!("could not start a shell: {e}"),
                ),
                None,
            );
        }
    };

    let deadline = Instant::now() + opts.ready_timeout;
    loop {
        if answering(port, recipe.readiness_path.as_deref()) {
            let ready_ms = started.elapsed().as_millis() as u64;
            return (
                PhaseOutcome {
                    phase: Phase::Start,
                    command: Some(command.to_string()),
                    verdict: Verdict::Pass,
                    exit_code: None,
                    duration_ms: ready_ms,
                    output_tail: String::new(),
                    note: Some(format!(
                        "answered on 127.0.0.1:{port} after {ready_ms}ms; it is stopped when the \
                         run finishes"
                    )),
                },
                Some(Server {
                    child,
                    log,
                    port,
                    ready_ms,
                }),
            );
        }
        // A server that died has nothing left to poll. Its output is the whole diagnosis.
        if let Ok(Some(status)) = child.try_wait() {
            // `#2399`: a shell that exits — cleanly or not — is not a server that exits. A `start`
            // that backgrounds the server and then fails is exactly the shape this arm sees, and
            // the server it left is still listening on `port`; `try_wait` reaped the shell, so the
            // group is asked by pid.
            end_group_after_exit(child.id() as i32);
            let tail = tail_and_remove(&log);
            return (
                outcome(
                    Verdict::Fail,
                    status.code(),
                    tail,
                    format!(
                        "the start command exited (code {}) before it answered on 127.0.0.1:{port}",
                        status
                            .code()
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "none".into())
                    ),
                ),
                None,
            );
        }
        if Instant::now() >= deadline {
            end_group(&mut child);
            let tail = tail_and_remove(&log);
            return (
                outcome(
                    Verdict::Fail,
                    None,
                    tail,
                    format!(
                        "nothing answered on 127.0.0.1:{port} within {}s; the process group was \
                         stopped",
                        opts.ready_timeout.as_secs()
                    ),
                ),
                None,
            );
        }
        // `#1456`: a `start` that is still not answering is a child-group wait like any other, so a
        // cancelled run stops waiting for it.
        if opts.stop.as_ref().is_some_and(|stop| stop.is_cancelled()) {
            end_group(&mut child);
            let tail = tail_and_remove(&log);
            return (
                outcome(
                    Verdict::Unverified,
                    None,
                    tail,
                    "cancelled: the process group was stopped".to_string(),
                ),
                None,
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether something is listening on `port`, and — when the recipe names a path — speaking HTTP.
fn answering(port: u16, path: Option<&str>) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250))
    else {
        return false;
    };
    let Some(path) = path else {
        return true;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
    let request = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    if std::io::Write::write_all(&mut stream, request.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 32];
    match std::io::Read::read(&mut stream, &mut head) {
        Ok(n) => n >= 5 && head.starts_with(b"HTTP/"),
        Err(_) => false,
    }
}

/// The tail of a start log, and then the log itself.
///
/// `#2129`: the file [`fresh_temp_file`] made belongs to this run alone, and every path out of
/// [`serve`] or [`teardown`] is its last chance to remove it — otherwise each `start` phase left an
/// `eclipse-verify-start-*.log` in the temp directory for good.
fn tail_and_remove(path: &Path) -> String {
    let tail = tail_of(path);
    let _ = std::fs::remove_file(path);
    tail
}

/// The last [`TAIL_BYTES`] of a file, which is where a server's own explanation lives.
///
/// It seeks to the end rather than reading the file: a server that logs in a loop writes a file
/// with no ceiling, and a report that only shows 4 KiB should not cost the whole log to produce
/// (`#1276`). The read is capped for the same reason — the file can still be growing.
fn tail_of(path: &Path) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let from = len.saturating_sub(TAIL_BYTES as u64);
    if std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(from)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::with_capacity(TAIL_BYTES);
    if std::io::Read::read_to_end(
        &mut std::io::Read::take(&mut file, TAIL_BYTES as u64),
        &mut bytes,
    )
    .is_err()
    {
        return String::new();
    }
    tail_text(&bytes)
}

/// A byte tail as text, opening at the first whole character the cut left behind.
///
/// Cutting at `len - TAIL_BYTES` can land inside a multi-byte character. The report is for a
/// person, so it starts at the first character the command actually wrote: at most three bytes are
/// skipped, and only when the bytes that follow them are valid.
fn tail_text(bytes: &[u8]) -> String {
    let mut from = 0;
    while from < bytes.len().min(4) {
        match std::str::from_utf8(&bytes[from..]) {
            Ok(_) => break,
            Err(e) if e.valid_up_to() == 0 => from += 1,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&bytes[from..]).into_owned()
}

/// Stop the process group and say which way it went, on the start phase's own row.
fn teardown(server: Server, phases: &mut [PhaseOutcome]) {
    let Server {
        mut child,
        log,
        port,
        ready_ms,
    } = server;
    // A server that died while the phases ran explains itself better than a status code does, and
    // its last line is the part a person reads.
    let mut exit: Option<std::process::ExitStatus> = None;
    let note = match child.try_wait() {
        Ok(Some(status)) => {
            exit = Some(status);
            // `#2357`: the shell exiting is not the server exiting. A `start` that launches it in the
            // background and returns leaves the server in the shell's process group — and answering
            // on the port is what made this a `serve` recipe — so a clean exit still tears down
            // whatever the group is holding. `#2399`: and so does a *failing* exit, which is what a
            // shell that backgrounds a server and then gives up does; gating the kill on
            // `status.success()` left that server listening after the run failed. `end_group` cannot
            // be asked: it watches the shell, which `try_wait` has just reaped, so the group has to
            // be asked by pid — either way the shell went.
            end_group_after_exit(child.id() as i32);
            let tail = tail_of(&log);
            let last = tail.lines().rev().find(|line| !line.trim().is_empty());
            format!(
                "the start shell had already exited (code {}) by the time the run finished{}",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "none".into()),
                last.map(|line| format!(": {}", line.trim()))
                    .unwrap_or_default()
            )
        }
        _ => {
            end_group(&mut child);
            "stopped after the run".to_string()
        }
    };
    if let Some(row) = phases.iter_mut().rev().find(|p| p.phase == Phase::Start) {
        // `#1379`: a note is not a verdict. The phase said `pass` when the server answered, and a
        // server that then exited non-zero did not keep the promise that phase made — so the row
        // fails, and `Report::conclude` cannot return `pass` over it.
        if let Some(status) = exit.filter(|s| !s.success()) {
            row.verdict = Verdict::Fail;
            row.exit_code = status.code();
        }
        let entry = row.note.get_or_insert_with(String::new);
        if !entry.is_empty() {
            entry.push_str("; ");
        }
        entry.push_str(&format!(
            "{note} (answered after {ready_ms}ms on port {port})"
        ));
    }
    // `#2129`: the note is the last reader this log has — the run is over either way.
    let _ = std::fs::remove_file(&log);
}

#[cfg(unix)]
fn end_group(child: &mut std::process::Child) {
    let group = child.id() as i32;
    // Negative pid means the group: `process_group(0)` made the shell its leader, so a server it
    // started and walked away from is in it too.
    unsafe {
        libc::kill(-group, libc::SIGTERM);
    }
    for _ in 0..20 {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(not(unix))]
fn end_group(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The same teardown for a `start` group whose shell has already exited (`#2357`).
///
/// The leader was reaped by `try_wait`, so nothing can be learned from it: `signal 0` asks the group
/// directly whether any member is left, because a shell that returned after launching a server left
/// the server behind in that group — and nothing else in this module kills it.
#[cfg(unix)]
fn end_group_after_exit(group: i32) {
    unsafe {
        libc::kill(-group, libc::SIGTERM);
    }
    for _ in 0..20 {
        let empty = unsafe { libc::kill(-group, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if empty {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn end_group_after_exit(_group: i32) {}

/// A file created exclusively under a name nobody can predict, in this process's temp directory.
///
/// `#1516`: two names here used to be fixed — `/tmp/eclipse-verify-app.js` in the detected HTML
/// recipe and `eclipse-verify-start-<pid>-<port>.log` for a `start` phase's log. Both are wrong in
/// the same two ways: a second run writes the first one's file (so a verdict is about a script that
/// is not in the tree), and `File::create` follows a symlink planted at a predictable path and
/// truncates whatever it points at. `create_new` is the `O_EXCL` half and the clock plus a counter
/// is the unpredictable-name half, so a collision is a retry rather than somebody else's file.
fn fresh_temp_file(prefix: &str, suffix: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NTH: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir();
    let mut refused = None;
    for _ in 0..64 {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.subsec_nanos())
            .unwrap_or(0);
        let nth = NTH.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(
            "{prefix}{}-{nanos:09}-{nth}{suffix}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => refused = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(refused.unwrap_or_else(|| std::io::Error::other("could not create a temporary file")))
}

/// Give a child the variables its recipe named, from this process's own environment.
///
/// `childenv::scrub` allows twelve variables and nothing else, on purpose (`#842`). A project whose
/// toolchain needs one of the others says so in its recipe, and this is the one place that answer
/// is read — both the `start` phase and `execute` go through it, so the two cannot drift (`#1515`).
pub(crate) fn pass_env(cmd: &mut Command, names: &[String]) {
    for name in names {
        // `#2835`: a recipe is project config, so what it may ask for is bounded — a credential-
        // shaped or Eclipse-owned name is refused rather than copied out of this process.
        if !crate::childenv::recipe_may_inherit(name) {
            continue;
        }
        if let Ok(value) = std::env::var(name) {
            cmd.env(name, value);
        }
    }
}

/// Run one command in the project root, draining both pipes while it runs.
///
/// The drain threads are not an optimisation: reading a child's pipe only after it exits deadlocks
/// on any answer larger than a pipe buffer, and the symptom is a phase that "timed out" while the
/// command returned in milliseconds.
fn execute(
    root: &Path,
    phase: Phase,
    command: &str,
    env: &[String],
    timeout: Duration,
    stop: Option<&crate::cancel::Cancel>,
) -> PhaseOutcome {
    let started = Instant::now();
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // `#1378`: the same scrubbed baseline the `start` phase gets, for the same reason — see the
    // comment in `serve`. A `cargo test` or an `npm run test` in somebody's recipe is not the agent
    // and has no business reading the agent's provider keys.
    crate::childenv::scrub(&mut cmd);
    // Plus whatever the recipe itself declared, which is the project's own answer to the scrubbing
    // (`#1515`).
    pass_env(&mut cmd, env);
    // Its own process group, exactly as `serve` does above and for the same reason (`#1275`: the
    // comment there is the one that applies). A `cargo test`, an `npm run dev` or any `sh -c`
    // grandchild is in this group, so teardown can reach it; killing the shell alone leaves the
    // build running and holding the stdout pipe, which reads as a gate that hangs instead of fails.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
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
            let mut held = Vec::with_capacity(TAIL_HOLD);
            if let Some(mut p) = pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    match p.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => hold(&mut held, &chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            held
        })
    };
    let out = drain(stdout.map(|s| Box::new(s) as Box<dyn Read + Send>));
    let err = drain(stderr.map(|s| Box::new(s) as Box<dyn Read + Send>));

    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                // `#3198`: stop the process group and join the drain threads before returning,
                // matching the cancel and timeout teardown paths.
                end_group(&mut child);
                let _ = joined(out);
                let _ = joined(err);
                return PhaseOutcome {
                    phase,
                    command: Some(command.to_string()),
                    verdict: Verdict::Unverified,
                    exit_code: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    output_tail: String::new(),
                    note: Some(format!("could not wait for the command: {e}")),
                };
            }
        }
        // `#1456`: the group is what a cancelled recipe is waiting on — `cargo test`, `npm test` —
        // so the flag is checked here, in the loop that already polls, and the teardown is the same
        // one the timeout uses. Before this, Stop was answered only after the recipe finished.
        if stop.is_some_and(|stop| stop.is_cancelled()) {
            end_group(&mut child);
            cancelled = true;
            break None;
        }
        if started.elapsed() >= timeout {
            // The same teardown the `start` phase uses: the group, not the shell (`#1275`).
            end_group(&mut child);
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let stdout = joined(out);
    let stderr = joined(err);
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
        None if cancelled => (
            Verdict::Unverified,
            None,
            Some("cancelled: the process group was stopped".to_string()),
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

/// Append one chunk to a held tail, dropping the front so the buffer never exceeds [`TAIL_HOLD`].
///
/// Chunk at a time rather than byte at a time: the drop is at most one chunk's worth, which keeps
/// this O(1) amortised and keeps the allocation at its high-water mark instead of the output's.
fn hold(held: &mut Vec<u8>, chunk: &[u8]) {
    held.extend_from_slice(chunk);
    if held.len() > TAIL_HOLD {
        let excess = held.len() - TAIL_HOLD;
        held.drain(..excess);
    }
}

/// Join a drain, but not forever.
///
/// A child that exited has closed its pipe, so this returns at once. A process that escaped the
/// group — `setsid` in a `test` — can keep the write end open, and the report has to be produced
/// anyway: the empty tail is the honest consequence, and the phase's note already says it timed
/// out (`#1275`).
fn joined(handle: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(handle.join().unwrap_or_default());
    });
    rx.recv_timeout(DRAIN_GRACE).unwrap_or_default()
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
    if all.len() <= TAIL_BYTES {
        return String::from_utf8_lossy(&all).into_owned();
    }
    format!("…{}", tail_text(&all[all.len() - TAIL_BYTES..]))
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

    /// `#1676`: `test: ["   "]` ran `/bin/sh -c "   "`, which exits 0 — so a phase nobody wrote
    /// reported a pass, and the report said the project had been checked.
    #[test]
    fn a_blank_command_is_not_a_pass() {
        let root = scratch("blank-command");
        let report = run(&root, &recipe(&[], &["   "]), &Options::default());
        assert_eq!(
            report.verdict,
            Verdict::Unverified,
            "nothing ran, so nothing was proven: {:?}",
            report.phases
        );
        assert!(
            report
                .phases
                .iter()
                .any(|p| p.note.as_deref().is_some_and(|n| n.contains("blank"))),
            "and the sentence says why: {:?}",
            report.phases
        );
    }

    /// `#2837`: `bootstrap` is setup, not evidence — `Phase::is_evidence` says so. A bootstrap that
    /// failed, or that `--only` skipped, turned a passing `build` and `test` into `fail` or
    /// `unverified` because `conclude` took the max over every outcome.
    #[test]
    fn a_failed_bootstrap_does_not_turn_a_passing_build_and_test_into_a_fail() {
        let root = scratch("bootstrap-verdict");
        let mut r = recipe(&["true"], &["true"]);
        r.bootstrap = vec!["false".to_string()];
        let report = run(&root, &r, &Options::default());
        let bootstrap = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Bootstrap)
            .expect("the bootstrap phase was reported");
        assert_eq!(
            bootstrap.verdict,
            Verdict::Fail,
            "the phase itself still reports its own failure"
        );
        assert_eq!(
            report.verdict,
            Verdict::Pass,
            "but a red setup phase is not a red artifact"
        );

        // And a bootstrap skipped by `--only` must not read as unverified either.
        let narrowed = Options {
            only: Some(vec![Phase::Build, Phase::Test]),
            ..Options::default()
        };
        let mut with_boot = recipe(&["true"], &["true"]);
        with_boot.bootstrap = vec!["true".to_string()];
        let report = run(&root, &with_boot, &narrowed);
        assert_eq!(
            report.verdict,
            Verdict::Pass,
            "a skipped bootstrap is not a question about the artifact"
        );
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

    /// `#2129`: the log a `start` phase made belongs to that run. `teardown` reads its tail into the
    /// note and is the last thing that ever opens it — before this, every run that started a server
    /// left an `eclipse-verify-start-*.log` in the temp directory for good.
    #[test]
    fn teardown_removes_the_start_log_it_read() {
        let (log, mut sink) = fresh_temp_file("eclipse-verify-start-", ".log").unwrap();
        std::io::Write::write_all(&mut sink, b"the start command said this\n").unwrap();
        drop(sink);
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("true")
            .spawn()
            .unwrap();
        // Reaped here, so `teardown` takes the "already exited" path and reads the log's tail.
        let _ = child.wait();
        let mut phases = vec![PhaseOutcome {
            phase: Phase::Start,
            command: Some("true".into()),
            verdict: Verdict::Pass,
            exit_code: None,
            duration_ms: 1,
            output_tail: String::new(),
            note: Some("answered on 127.0.0.1:9".into()),
        }];
        teardown(
            Server {
                child,
                log: log.clone(),
                port: 9,
                ready_ms: 1,
            },
            &mut phases,
        );
        assert!(
            phases[0]
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("port 9"),
            "the note was written from the tail: {:?}",
            phases[0].note
        );
        assert!(
            !log.exists(),
            "the start log outlived the run that made it: {}",
            log.display()
        );
    }

    /// `#2357`: a `start` that launches a server and returns leaves the server in its own process
    /// group, and readiness is answered by a process the shell never waited for — so the shell
    /// exiting `0` first says nothing about the listener. `teardown` read that as "already exited"
    /// and skipped the group kill, leaving the server listening after the run.
    #[cfg(unix)]
    #[test]
    fn teardown_kills_the_group_a_start_shell_left_behind_when_it_exits_first() {
        use std::os::unix::process::CommandExt;

        let (log, _held) = fresh_temp_file("eclipse-verify-start-", ".log").unwrap();
        let root = scratch("teardown-exited-shell");
        let pidfile = root.join("server.pid");
        // The shell prints the pid of the server it launched in the background and returns `0`
        // without waiting for it: the shape `serve` accepts for a daemonised server.
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("sleep 30 & echo $! > {}", pidfile.display()))
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut pid = String::new();
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(&pidfile) {
                pid = text.trim().to_string();
                if !pid.is_empty() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !pid.is_empty(),
            "the start shell never wrote its server's pid"
        );
        // The shell exits `0` before `teardown` runs: the arm that used to skip the group.
        for _ in 0..100 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(child.try_wait(), Ok(Some(status)) if status.success()),
            "the start shell did not exit cleanly before teardown"
        );
        let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists();
        assert!(
            alive(),
            "the server died with the shell, so there is nothing left to prove"
        );
        let mut phases = vec![PhaseOutcome {
            phase: Phase::Start,
            command: Some("serve".into()),
            verdict: Verdict::Pass,
            exit_code: None,
            duration_ms: 1,
            output_tail: String::new(),
            note: Some("answered on 127.0.0.1:9".into()),
        }];
        teardown(
            Server {
                child,
                log: log.clone(),
                port: 9,
                ready_ms: 1,
            },
            &mut phases,
        );
        for _ in 0..30 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !alive(),
            "the server outlived the run that started it (pid {pid})"
        );
        assert_eq!(
            phases[0].verdict,
            Verdict::Pass,
            "a clean exit is not a failing server: {:?}",
            phases[0]
        );
        assert!(
            phases[0]
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("already exited (code 0)"),
            "the note says what was observed: {:?}",
            phases[0].note
        );
    }

    /// The server pid a start shell wrote, once it is there.
    #[cfg(unix)]
    fn server_pid(path: &Path) -> String {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(path) {
                let pid = text.trim().to_string();
                if !pid.is_empty() {
                    return pid;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "the start shell never wrote its server's pid to {}",
            path.display()
        );
    }

    /// `#2399`: the background server must not outlive a shell that exited *non-zero*. The group
    /// kill sat behind `status.success()`, so the failing arm — a start script that daemonises its
    /// server and then gives up — left the server listening on the port after the run failed.
    #[cfg(unix)]
    #[test]
    fn teardown_kills_the_group_when_the_start_shell_exits_non_zero() {
        use std::os::unix::process::CommandExt;

        let (log, _held) = fresh_temp_file("eclipse-verify-start-", ".log").unwrap();
        let root = scratch("teardown-failed-shell");
        let pidfile = root.join("server.pid");
        let mut child = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "sleep 30 & echo $! > {}; exit 1",
                pidfile.display()
            ))
            .current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = server_pid(&pidfile);
        for _ in 0..100 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(child.try_wait(), Ok(Some(status)) if !status.success()),
            "the start shell did not exit non-zero before teardown"
        );
        let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists();
        assert!(
            alive(),
            "the server died with the shell, so there is nothing left to prove"
        );
        let mut phases = vec![PhaseOutcome {
            phase: Phase::Start,
            command: Some("serve".into()),
            verdict: Verdict::Pass,
            exit_code: None,
            duration_ms: 1,
            output_tail: String::new(),
            note: Some("answered on 127.0.0.1:9".into()),
        }];
        teardown(
            Server {
                child,
                log: log.clone(),
                port: 9,
                ready_ms: 1,
            },
            &mut phases,
        );
        for _ in 0..30 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !alive(),
            "the failed start's server outlived the run that started it (pid {pid})"
        );
        assert_eq!(
            phases[0].verdict,
            Verdict::Fail,
            "a shell that exited non-zero did not keep the phase's promise: {:?}",
            phases[0]
        );
        assert_eq!(phases[0].exit_code, Some(1));
        assert!(
            phases[0]
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("already exited (code 1)"),
            "{:?}",
            phases[0].note
        );
    }

    /// `#2399`: the same orphan seen from `serve`. A `start` that backgrounds a server and then
    /// exits non-zero before the port answers returned without a group kill, so `serve` reported
    /// the failure while the server it left was still listening.
    #[cfg(unix)]
    #[test]
    fn serve_kills_the_group_when_the_start_shell_fails_before_it_answers() {
        let root = scratch("serve-failed-shell");
        let pidfile = root.join("server.pid");
        let port = free_port();
        let recipe = Recipe {
            name: "failing-serve".into(),
            start: Some(format!(
                "sleep 30 & echo $! > {}; exit 2",
                pidfile.display()
            )),
            port: Some(port),
            ..Recipe::default()
        };
        let opts = Options {
            ready_timeout: Duration::from_secs(20),
            ..Options::default()
        };
        let report = run(&root, &recipe, &opts);
        let pid = server_pid(&pidfile);
        let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists();

        let start = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Start)
            .expect("the phase is reported");
        assert_eq!(
            start.verdict,
            Verdict::Fail,
            "a start that exited 2 before answering is a failure: {:?}",
            start
        );
        assert_eq!(start.exit_code, Some(2));
        for _ in 0..30 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !alive(),
            "the server the failed start left is still running (pid {pid})"
        );
        assert!(
            !listening(port),
            "nothing should be listening on {port} after the run"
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
            ..Options::default()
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

    /// `#1456`: a cancelled recipe is torn down, not run to completion.
    ///
    /// The assertion that matters is the *time*. The phase is a 30 s sleep, so a run that answers
    /// the flag only when the phase ends fails here rather than passing on its verdict. The pid file
    /// is the other half: the report saying "cancelled" is not the same thing as the child group
    /// being gone.
    #[test]
    fn a_cancelled_recipe_is_torn_down_instead_of_run_to_completion() {
        let root = scratch("cancel");
        let pidfile = root.join("child.pid");
        let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let stop = crate::cancel::Cancel::new();
        let (at, r) = (root.clone(), recipe(&[], &[command.as_str()]));
        let opts = Options {
            stop: Some(stop.clone()),
            ..Options::default()
        };
        let started = Instant::now();
        let running = std::thread::spawn(move || run(&at, &r, &opts));
        // Long enough for the phase to have started its child and be waiting on it — cancelling
        // before the spawn would pass for a different reason.
        for _ in 0..100 {
            if pidfile.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pidfile.exists(), "the phase never started its child");
        stop.cancel();
        let report = running.join().unwrap();
        let took = started.elapsed();
        assert!(
            took < Duration::from_secs(10),
            "the cancel was observed only when the recipe finished: {took:?}"
        );
        let test = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Test)
            .unwrap();
        assert_eq!(
            test.verdict,
            Verdict::Unverified,
            "a cancelled phase proved nothing: {:?}",
            test.note
        );
        assert!(
            test.note
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled"),
            "the report does not say it was cancelled: {:?}",
            test.note
        );
        let pid = std::fs::read_to_string(&pidfile)
            .expect("the child's pid was written")
            .trim()
            .to_string();
        let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists();
        for _ in 0..30 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !alive(),
            "the recipe's child outlived the cancel (pid {pid})"
        );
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

    /// A port nothing is listening on, taken by binding and letting go.
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn listening(port: u16) -> bool {
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(200),
        )
        .is_ok()
    }

    #[test]
    fn a_declared_start_that_answers_is_a_pass_and_does_not_outlive_the_run() {
        // #1231: the phase used to report `unverified` because it did nothing. It now starts the
        // server, waits for it to answer, and stops it when the run is over.
        let root = scratch("start-answers");
        std::fs::write(root.join("index.html"), "<h1>hi</h1>").unwrap();
        let port = free_port();
        let mut recipe = Recipe {
            name: "served".into(),
            start: Some(format!("python3 -m http.server {port} --bind 127.0.0.1")),
            port: Some(port),
            readiness_path: Some("/".into()),
            ..Recipe::default()
        };
        recipe.test = vec!["test -f index.html".into()];

        let opts = Options {
            ready_timeout: Duration::from_secs(15),
            ..Options::default()
        };
        let report = run(&root, &recipe, &opts);
        let start = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Start)
            .expect("the phase is reported");
        assert_eq!(
            start.verdict,
            Verdict::Pass,
            "it answered, so it started: {start:?}"
        );
        assert!(
            start
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("stopped after the run"),
            "the record says it was stopped: {:?}",
            start.note
        );
        assert!(!listening(port), "the server must not outlive the report");
    }

    #[test]
    fn a_start_that_never_answers_is_a_fail_with_its_output_not_a_hang() {
        let root = scratch("start-silent");
        std::fs::write(root.join("index.html"), "x").unwrap();
        let port = free_port();
        let recipe = Recipe {
            name: "silent".into(),
            start: Some("echo nope from the start command && sleep 30".into()),
            port: Some(port),
            ..Recipe::default()
        };
        let opts = Options {
            ready_timeout: Duration::from_millis(700),
            ..Options::default()
        };
        let started = Instant::now();
        let report = run(&root, &recipe, &opts);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a server that will never answer must not hold the run"
        );
        let start = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Start)
            .expect("the phase is reported");
        assert_eq!(start.verdict, Verdict::Fail, "{start:?}");
        assert!(
            start.output_tail.contains("nope from the start command"),
            "its own output is the diagnosis: {:?}",
            start.output_tail
        );
        assert!(
            start
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("nothing answered"),
            "{:?}",
            start.note
        );
    }

    #[test]
    fn a_start_with_no_port_is_said_rather_than_guessed() {
        let root = scratch("start-no-port");
        std::fs::write(root.join("index.html"), "x").unwrap();
        let recipe = Recipe {
            name: "unpollable".into(),
            start: Some("true".into()),
            ..Recipe::default()
        };
        let report = run(&root, &recipe, &Options::default());
        let start = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Start)
            .expect("the phase is reported");
        assert_eq!(start.verdict, Verdict::Unverified);
        assert!(
            start
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("no `port`"),
            "says why it cannot be more than unverified: {:?}",
            start.note
        );
    }

    #[test]
    fn a_bare_python_script_is_recognised() {
        // The case that made `verify` useless for "write me a small script": a .py in the root and
        // no pyproject.toml used to be "no recognizable project" (#1244).
        let root = scratch("bare-python");
        std::fs::write(root.join("add.py"), "def add(a, b):\n    return a + b\n").unwrap();
        let proposed = detect(&root).expect("a .py in the root is a tree this build recognises");
        assert_eq!(proposed.kind, "python");
        assert_eq!(
            proposed.build,
            vec!["python3 -m compileall -q .".to_string()]
        );
        assert!(
            proposed.test.is_empty(),
            "nothing to run and no test file: the report must stay unverified, not claim a test"
        );
    }

    #[test]
    fn a_bare_python_script_with_a_test_file_runs_pytest() {
        let root = scratch("bare-python-tested");
        std::fs::write(root.join("add.py"), "def add(a, b):\n    return a + b\n").unwrap();
        std::fs::write(
            root.join("test_add.py"),
            "import add\n\ndef test_add():\n    assert add.add(2, 3) == 5\n",
        )
        .unwrap();
        let proposed = detect(&root).expect("a test file beside the code is still that tree");
        assert_eq!(proposed.test, vec!["python3 -m pytest -q".to_string()]);
        assert!(
            proposed.evidence.iter().any(|e| e.contains("runs pytest")),
            "the report has to say why a test is run: {:?}",
            proposed.evidence
        );
    }

    #[test]
    fn a_tests_directory_alone_is_enough_to_call_it_python() {
        let root = scratch("bare-python-tests-dir");
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(
            root.join("tests/test_it.py"),
            "def test_x():\n    assert True\n",
        )
        .unwrap();
        let proposed = detect(&root).expect("a tests directory is a Python tree");
        assert_eq!(proposed.test, vec!["python3 -m pytest -q".to_string()]);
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

    /// `#1956`: the static build's cleanup must not answer for the parser.
    ///
    /// `rm -f` succeeds, so a trailing `; rm -f "$js"` replaced a failing `node --check` with exit
    /// 0 and the phase read as a pass. `node` is not a dependency of this suite: the exact shell
    /// shape the recipe runs is kept and only the parser call is swapped for one that fails the way
    /// a syntax error does.
    #[test]
    fn a_static_build_reports_a_failed_syntax_check_rather_than_the_cleanup_status() {
        let root = scratch("static-rc");
        std::fs::write(
            root.join("index.html"),
            "<!DOCTYPE html><html><body><script>const a = ;</script></body></html>",
        )
        .unwrap();
        let mut recipe = detect(&root).expect("a single-file app is a recognised shape");
        assert_eq!(recipe.kind, "static-html");
        recipe.build = recipe
            .build
            .iter()
            .map(|command| command.replace("node --check \"$js\"", "(exit 7)"))
            .collect();
        let report = run(&root, &recipe, &Options::default());
        assert_eq!(
            report.verdict,
            Verdict::Fail,
            "a failed parse is a failed build: {report:?}"
        );
        let build = report
            .phases
            .iter()
            .find(|outcome| outcome.phase == Phase::Build)
            .expect("the build phase ran");
        assert_eq!(
            build.exit_code,
            Some(7),
            "the check's status survived the cleanup: {build:?}"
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
    fn a_saved_recipe_round_trips_through_the_store() {
        let root = scratch("roundtrip");
        let store = scratch("store-a_saved_recipe_round_trips_through_the_store");
        let r = recipe(&["cargo build"], &["cargo test"]);
        let path = save_in(&root, &r, Some(&store)).expect("a recipe can be written");
        assert_eq!(path, store.join(format!("{}.json", path_key(&root))));
        let found = resolve_in(&root, Some(&store))
            .unwrap()
            .expect("it resolves");
        assert_eq!(found.recipe, r);
        assert_eq!(found.path, path);
        // The name is a hash, so the file has to say whose it is.
        let text = std::fs::read_to_string(&path).unwrap();
        let canonical = root.canonicalize().unwrap();
        assert!(
            text.contains(canonical.to_string_lossy().as_ref()),
            "the stored recipe names its workspace: {text}"
        );
    }

    #[test]
    fn a_stored_recipe_for_another_workspace_is_ignored() {
        let root = scratch("mine");
        let other = scratch("theirs");
        let store = scratch("store-a_stored_recipe_for_another_workspace_is_ignored");
        let r = recipe(&["cargo build"], &[]);
        // Same key, claiming to be somebody else's: a collision, or a copied file.
        let path = store.join(format!("{}.json", path_key(&root)));
        std::fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "workspace": other.canonicalize().unwrap(),
                "recipe": r,
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(resolve_in(&root, Some(&store)).unwrap(), None);
    }

    #[test]
    fn a_project_that_committed_a_recipe_keeps_it_there() {
        let root = scratch("committed");
        let store = scratch("store-a_project_that_committed_a_recipe_keeps_it_there");
        let r = recipe(&["make"], &[]);
        let local = root.join(RECIPE_FILE);
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(
            &local,
            serde_json::json!({ "version": 1, "recipe": r }).to_string(),
        )
        .unwrap();
        // Saving targets the committed file rather than forking the source of truth.
        assert_eq!(save_in(&root, &r, Some(&store)).unwrap(), local);
        assert_eq!(
            resolve_in(&root, Some(&store)).unwrap().unwrap().path,
            local
        );
        assert!(
            !store.join(format!("{}.json", path_key(&root))).exists(),
            "nothing is written to the store once the project owns its recipe"
        );
    }

    #[test]
    fn the_store_key_is_stable_for_a_path_and_distinct_between_paths() {
        let a = scratch("key-a");
        let b = scratch("key-b");
        assert_eq!(
            path_key(&a),
            path_key(&a),
            "a key cannot drift between runs"
        );
        assert_ne!(path_key(&a), path_key(&b), "two projects are two entries");
        assert_eq!(path_key(&a).len(), 16);
        let trailing = std::path::PathBuf::from(format!("{}/", a.display()));
        assert_eq!(
            path_key(&a),
            path_key(&trailing),
            "a trailing slash is the same project"
        );
    }

    #[test]
    fn a_wiped_workspace_keeps_its_recipe() {
        let root = scratch("wiped");
        let store = scratch("store-a_wiped_workspace_keeps_its_recipe");
        let r = recipe(&["cargo build"], &["cargo test"]);
        save_in(&root, &r, Some(&store)).unwrap();
        // The user nukes the workspace and makes it again, empty: the promise survives, because it
        // was never in the tree.
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(resolve_in(&root, Some(&store)).unwrap().unwrap().recipe, r);
    }

    #[test]
    fn a_missing_recipe_is_not_an_error_but_a_broken_one_is() {
        let root = scratch("broken");
        assert_eq!(load(&root).unwrap(), None);
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(root.join(RECIPE_FILE), "{ not json").unwrap();
        assert!(load(&root).is_err());
    }

    /// `#1275`: a phase that times out takes its process group with it. `child.kill()` signalled the
    /// shell alone, so a `cargo test` or an `npm run dev` grandchild kept running — and kept the
    /// stdout pipe it inherited open, which is why the gate hung instead of failing.
    #[test]
    fn a_timed_out_phase_takes_its_grandchildren_with_it() {
        let root = scratch("timeout-group");
        let pidfile = root.join("grandchild.pid");
        let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let started = Instant::now();
        let outcome = execute(
            &root,
            Phase::Test,
            &command,
            &[],
            Duration::from_millis(400),
            None,
        );
        assert_eq!(outcome.verdict, Verdict::Fail);
        assert!(
            outcome
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("timed out"),
            "{:?}",
            outcome.note
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "execute blocked on a pipe instead of returning: {:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(&pidfile)
            .expect("the grandchild's pid was written")
            .trim()
            .to_string();
        let alive = || std::path::Path::new(&format!("/proc/{pid}")).exists();
        for _ in 0..30 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            !alive(),
            "the grandchild outlived the phase's teardown (pid {pid})"
        );
    }

    /// `#1276`: a phase that prints 200 MB costs the report 4 KiB, and still names the last line.
    #[test]
    fn a_phase_that_prints_a_lot_keeps_only_its_tail() {
        let root = scratch("flood");
        let outcome = execute(
            &root,
            Phase::Test,
            "yes aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa | head -c 200000000; \
             echo END-OF-OUTPUT",
            &[],
            Duration::from_secs(120),
            None,
        );
        assert_eq!(outcome.verdict, Verdict::Pass, "{:?}", outcome.note);
        assert!(
            outcome.output_tail.len() <= TAIL_BYTES + 8,
            "the report held {} bytes",
            outcome.output_tail.len()
        );
        assert!(
            outcome.output_tail.trim_end().ends_with("END-OF-OUTPUT"),
            "the tail is the end of the output, not its head"
        );
    }

    /// `#1276`: the drain's buffer is bounded while the phase runs, not after it exits. This is the
    /// part that was an OOM in an agent which only wanted the last four kilobytes.
    #[test]
    fn the_held_tail_never_exceeds_its_bound() {
        let chunk: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        let mut held = Vec::new();
        for _ in 0..2000 {
            hold(&mut held, &chunk);
            assert!(
                held.len() <= TAIL_HOLD,
                "held {} bytes after {} MB",
                held.len(),
                2000 * 8192 / 1024 / 1024
            );
        }
        let mut whole = Vec::new();
        for _ in 0..2000 {
            whole.extend_from_slice(&chunk);
        }
        assert_eq!(
            held[..],
            whole[whole.len() - TAIL_HOLD..],
            "and what it holds is the last bytes, in order"
        );
    }

    /// `#1276`: the start log is read from its end, and the cut does not leave half a character at
    /// the front of the report.
    #[test]
    fn tail_of_seeks_and_keeps_the_multi_byte_boundary() {
        let root = scratch("tail-seek");
        let log = root.join("server.log");
        let mut body = String::new();
        while body.len() < 2 * 1024 * 1024 {
            body.push('€');
        }
        body.push_str("\nlast line\n");
        std::fs::write(&log, &body).unwrap();
        let tail = tail_of(&log);
        assert!(
            tail.len() <= TAIL_BYTES + 4,
            "tail_of kept {} bytes of a 2 MiB log",
            tail.len()
        );
        assert!(tail.ends_with("last line\n"), "{tail:?}");
        assert!(
            !tail.starts_with('\u{FFFD}'),
            "the cut landed mid-character: {tail:?}"
        );
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
    }

    /// `#1295`: a recipe with no `name` used to fail the whole load with `missing field name`, which
    /// is the field the shipped skill's description did not mention.
    #[test]
    fn a_recipe_without_a_name_still_loads() {
        let root = scratch("nameless");
        std::fs::create_dir_all(root.join(".eclipse")).unwrap();
        std::fs::write(
            root.join(RECIPE_FILE),
            r#"{"version":1,"recipe":{"build":["true"],"test":["true"]}}"#,
        )
        .unwrap();
        let loaded = load(&root)
            .expect("a nameless recipe is not a parse error")
            .expect("and it is a recipe");
        assert_eq!(loaded.name, "", "absent, not invented");
        assert_eq!(loaded.test, vec!["true".to_string()]);
    }

    /// `#1295`: the example the skill tells a model to write is a recipe this build loads. It is read
    /// from the document rather than copied here, so the prose and the parser cannot drift apart
    /// again — the last drift cost a run its whole recipe.
    #[test]
    fn the_skills_example_recipe_parses() {
        let skill = include_str!("../../../skills/verify-recipe/SKILL.md");
        let open = skill
            .find("```json")
            .expect("the skill shows a recipe as a json block");
        let body = &skill[open + "```json".len()..];
        let close = body.find("```").expect("and the block ends");
        let file: RecipeFile =
            serde_json::from_str(body[..close].trim()).expect("the example is a recipe");
        assert_eq!(file.version, 1);
        assert_eq!(file.recipe.name, "snake");
        assert!(
            !file.recipe.test.is_empty(),
            "the point of the example is a test command"
        );
    }

    /// `#1378`: a recipe's command is run for the project, not for Eclipse. Inherited, the child had
    /// everything this process holds — provider keys, `GITHUB_TOKEN` — and a third-party build or
    /// test script has no use for any of it. `childenv` is the one list of what a child inherits.
    #[test]
    fn a_recipe_command_does_not_inherit_this_processs_environment() {
        let root = scratch("childenv");
        std::env::set_var("VERIFY_EXEC_PARENT_SECRET", "sk-not-for-the-recipe");
        let outcome = execute(
            &root,
            Phase::Test,
            "test -z \"$VERIFY_EXEC_PARENT_SECRET\"",
            &[],
            Duration::from_secs(30),
            None,
        );
        std::env::remove_var("VERIFY_EXEC_PARENT_SECRET");
        assert_eq!(
            outcome.verdict,
            Verdict::Pass,
            "the command was handed this process's environment: {:?} {:?}",
            outcome.exit_code,
            outcome.note
        );
    }

    /// `#1378` again, on the other spawn site: a server a recipe declares is that project's own
    /// process, so it gets the scrubbed environment too.
    #[test]
    fn a_started_server_does_not_inherit_this_processs_environment() {
        let root = scratch("serve-childenv");
        let port = free_port();
        std::env::set_var("VERIFY_SERVE_PARENT_SECRET", "sk-not-for-the-server");
        let recipe = Recipe {
            name: "scrubbed".into(),
            build: vec!["true".into()],
            test: vec!["true".into()],
            // `exit 9` when the variable is there: the shell is all that has to work for the phase
            // to fail, so a red run says which way it went and not that a server was slow.
            start: Some(format!(
                "test -z \"$VERIFY_SERVE_PARENT_SECRET\" || exit 9; \
                 exec python3 -m http.server {port} --bind 127.0.0.1"
            )),
            port: Some(port),
            ..Recipe::default()
        };
        let opts = Options {
            ready_timeout: Duration::from_secs(15),
            ..Options::default()
        };
        let report = run(&root, &recipe, &opts);
        std::env::remove_var("VERIFY_SERVE_PARENT_SECRET");
        let start = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Start)
            .expect("the phase is reported");
        assert_eq!(
            start.verdict,
            Verdict::Pass,
            "the server was started with this process's environment: {start:?}"
        );
    }

    /// `#1515`: a recipe that names a variable gets it — and only what it names.
    ///
    /// `#1378` scrubbed the child environment down to `childenv::KEPT`, which is the right default:
    /// a build script is not the agent. But a toolchain living in `CARGO_HOME`, `VIRTUAL_ENV` or
    /// behind `http_proxy` then failed on configuration it never received, and the report blamed the
    /// artifact. `Recipe::env` is the project's own answer, declared by name and never by value.
    #[test]
    fn a_recipe_that_declares_a_variable_gets_it() {
        let root = scratch("recipe-env");
        std::env::set_var("VERIFY_RECIPE_DECLARED", "from-the-recipe");
        let command = "test \"$VERIFY_RECIPE_DECLARED\" = from-the-recipe";
        let declared = execute(
            &root,
            Phase::Test,
            command,
            &["VERIFY_RECIPE_DECLARED".to_string()],
            Duration::from_secs(30),
            None,
        );
        assert_eq!(
            declared.verdict,
            Verdict::Pass,
            "the variable the recipe named never reached the command: {:?} {:?}",
            declared.exit_code,
            declared.note
        );
        // The same command with nothing declared fails, which is the state every recipe was in
        // before it could declare anything — the declaration is what makes the difference, not the
        // child's environment in general.
        let undeclared = execute(
            &root,
            Phase::Test,
            command,
            &[],
            Duration::from_secs(30),
            None,
        );
        std::env::remove_var("VERIFY_RECIPE_DECLARED");
        assert_eq!(
            undeclared.verdict,
            Verdict::Fail,
            "an undeclared variable is still not inherited: {:?}",
            undeclared.note
        );
    }

    /// `#2835`: what a recipe may ask for is bounded. `pass_env` used to copy any name the recipe
    /// listed straight out of Eclipse's own environment, so a recipe naming `OPENAI_API_KEY` got
    /// the agent's own secret into the `verify` child — `#842`'s allowlist undone by one line of
    /// project config.
    #[test]
    fn a_recipe_cannot_ask_for_a_credential_shaped_variable() {
        let root = scratch("recipe-env-refused");
        std::env::set_var("VERIFY_RECIPE_FAKE_KEY", "sk-not-a-real-key");
        let command = "test -n \"$VERIFY_RECIPE_FAKE_KEY\"";
        let refused = execute(
            &root,
            Phase::Test,
            command,
            &["VERIFY_RECIPE_FAKE_KEY".to_string()],
            Duration::from_secs(30),
            None,
        );
        std::env::remove_var("VERIFY_RECIPE_FAKE_KEY");
        assert_eq!(
            refused.verdict,
            Verdict::Fail,
            "a `*_KEY` name in a recipe was handed the agent's own environment: {:?}",
            refused.note
        );
        // …and the policy itself, named, so a later change to it is visible here.
        assert!(!crate::childenv::recipe_may_inherit("OPENAI_API_KEY"));
        assert!(!crate::childenv::recipe_may_inherit("GITHUB_TOKEN"));
        assert!(!crate::childenv::recipe_may_inherit(
            "AWS_SECRET_ACCESS_KEY"
        ));
        assert!(!crate::childenv::recipe_may_inherit("ECLIPSE_API_KEY"));
        assert!(!crate::childenv::recipe_may_inherit("db_password"));
        assert!(crate::childenv::recipe_may_inherit("CARGO_HOME"));
        assert!(crate::childenv::recipe_may_inherit("VIRTUAL_ENV"));
        assert!(crate::childenv::recipe_may_inherit("http_proxy"));
    }

    /// `#1516`: a temp file this run made, not a name anybody can predict or sit in front of.
    #[test]
    fn a_fresh_temp_file_never_reuses_a_name() {
        let (first, _held) = fresh_temp_file("eclipse-verify-test-", ".log").unwrap();
        let (second, _held) = fresh_temp_file("eclipse-verify-test-", ".log").unwrap();
        assert_ne!(first, second, "two runs would have shared one file");
        for path in [&first, &second] {
            let meta = std::fs::symlink_metadata(path).unwrap();
            assert!(
                meta.file_type().is_file(),
                "{} is not a plain file this process created",
                path.display()
            );
        }
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::remove_file(&second);
    }

    /// `#1516`: and the detected static-HTML build creates its own script rather than writing a
    /// fixed `/tmp/eclipse-verify-app.js` — which 0.30 began executing for real, so two verifies at
    /// once judged each other's file and a symlink planted at that path was truncated.
    #[test]
    fn the_detected_html_build_names_its_own_script() {
        let root = scratch("static-unique");
        std::fs::write(root.join("index.html"), "<script>const a = 1;</script>").unwrap();
        let proposed = detect(&root).expect("a single-file app is a recognised shape");
        let build = proposed.build.join(" ");
        assert!(
            !build.contains("/tmp/"),
            "the build still writes a fixed path: {build}"
        );
        assert!(
            build.contains("mkstemp"),
            "the script is created exclusively, in a name of its own: {build}"
        );
    }

    /// `#1375`: the arm was decided by the bare prefix `<script`, while its build only matched a
    /// literal `<script>` tag — so a page whose script carried an attribute crashed the extraction
    /// with `None.group()` and was reported as failing.
    #[test]
    fn a_script_tag_with_attributes_is_parsed_rather_than_crashing_the_build() {
        let root = scratch("static-attributes");
        std::fs::write(
            root.join("index.html"),
            "<!DOCTYPE html><html><body><script type=\"module\">const a = 1;</script>\
             </body></html>",
        )
        .unwrap();
        let proposed = detect(&root).expect("a single-file app is a recognised shape");
        let report = run(&root, &proposed, &Options::default());
        let build = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Build)
            .expect("the parse arm proposes a build");
        assert!(
            !build.output_tail.contains("NoneType"),
            "the extraction matched nothing and crashed on it: {:?}",
            build.output_tail
        );
        assert_eq!(
            build.verdict,
            Verdict::Pass,
            "a script with an attribute is still a script: {:?}",
            build.output_tail
        );
    }

    /// `#1375`: an external script has no body, so the honest answer is "there is nothing here to
    /// parse" — not a build that fails a page which is perfectly fine.
    #[test]
    fn a_page_whose_only_script_is_external_has_nothing_to_parse() {
        let root = scratch("static-external");
        std::fs::write(
            root.join("index.html"),
            "<!DOCTYPE html><html><head><script src=\"app.js\"></script></head></html>",
        )
        .unwrap();
        let proposed = detect(&root).expect("a single-file app is a recognised shape");
        assert!(
            proposed.build.is_empty(),
            "an external script is not a body to check: {:?}",
            proposed.build
        );
        assert!(
            proposed.evidence.iter().any(|e| e.contains("no inline")),
            "the report has to say why nothing is proposed: {:?}",
            proposed.evidence
        );
    }

    /// `#1379`: `teardown` noted the exit code and left the phase `pass`, so a run whose declared
    /// server crashed mid-test still concluded `pass`. The note is not the verdict.
    #[test]
    fn a_server_that_exits_non_zero_during_the_phases_fails_the_run() {
        let root = scratch("start-dies");
        let port = free_port();
        let recipe = Recipe {
            name: "dies".into(),
            build: vec!["true".into()],
            // Answers on the port, then dies while the test phase is still running.
            start: Some(format!(
                "python3 -c \"import socket,time;s=socket.socket();\
                 s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1);\
                 s.bind(('127.0.0.1',{port}));s.listen(8);time.sleep(1.5);raise SystemExit(3)\""
            )),
            port: Some(port),
            test: vec!["sleep 3".into()],
            ..Recipe::default()
        };
        let report = run(&root, &recipe, &Options::default());
        let start = report
            .phases
            .iter()
            .find(|p| p.phase == Phase::Start)
            .expect("the phase is reported");
        assert!(
            start
                .note
                .as_deref()
                .unwrap_or_default()
                .contains("already exited (code 3)"),
            "the note has to name what happened: {:?}",
            start.note
        );
        assert_eq!(
            start.verdict,
            Verdict::Fail,
            "a server that exited non-zero did not pass: {start:?}"
        );
        assert_eq!(
            start.exit_code,
            Some(3),
            "the row carries the code that was observed"
        );
        assert_eq!(
            report.verdict,
            Verdict::Fail,
            "the report may not conclude pass over a start that died"
        );
    }
}
