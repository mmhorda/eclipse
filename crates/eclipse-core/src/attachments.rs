//! `#499`: pictures on disk — the original at full size, and a copy small enough for the wire.
//!
//! A picture rides in every later request of the session, so a 2 MiB ceiling on what goes on the
//! wire is right. Applying that ceiling to the *file someone attached* was not: an 18 MB photo
//! from a camera could not enter the conversation at all, and the only options it left — shrink it
//! yourself, or put it on the box and pass a path — both lose the thing the person wanted.
//!
//! So two copies, and they mean different things:
//!
//! - **The original**, byte-identical to what was uploaded, under
//!   `<root>/<session>/<sha256[:16]>-<name>.<ext>`. Never rewritten; the hash in the name means a
//!   re-sent picture costs nothing and two sessions' copies stay distinct. A later turn can crop it
//!   at full resolution, hand it to a render as a reference, or send it as a file.
//! - **The working copy**, at or under [`COPY_TARGET_BYTES`], sent to the model. JPEG steps its
//!   quality down at [`MAX_EDGE`] first (`shrink` tries q88, q78 there) and only then lowers the
//!   edge, because resolution is what a model reads: a 2048 px copy at q70 still has the text in
//!   it and a 1024 px copy at q95 does not.
//!   PNG stays PNG (a screenshot re-encoded as JPEG rings around text, which is exactly what the
//!   model was asked about); JPEG stays JPEG at q88.
//!
//! A picture already under the target needs no second file: the original *is* the working copy, and
//! `Stored::resized` says so. That is the common case — a screenshot — and it costs one write.
//!
//! Nothing here calls a network, and nothing here modifies a file it did not create. The store is
//! `0600` in a `0700` directory, and [`Store::prune`] is least-recently-used against a byte budget,
//! because an 18 MB-per-photo default with no ceiling fills a disk.

use std::path::{Path, PathBuf};
use std::process::Stdio;

/// The wire limit a picture has to fit: what rides in the request body and in the history.
pub const WIRE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Where the Telegram lane lands a file somebody sent it (`#1348`): one directory per chat under the
/// platform's temp root, ephemeral on purpose — what the transcript keeps is the path.
///
/// It is named here, in the module that already owns "where a file lands", because two crates need
/// the same word: the lane writes it and the run's read roots hand it to the file tools. A document
/// arrives with no bytes in the message, so its path is the only handle the agent gets; while
/// `read_file` refused everything outside the workspace, that handle pointed nowhere.
pub const LANE_INBOX: &str = "eclipse-telegram";

/// The root of every chat's inbox.
pub fn lane_inbox_root() -> PathBuf {
    std::env::temp_dir().join(LANE_INBOX)
}

/// What a working copy aims for, so it has headroom under [`WIRE_LIMIT_BYTES`] rather than exactly
/// touching it — base64 padding and a header's own overhead are not worth a refusal.
pub const COPY_TARGET_BYTES: usize = 3 * 1024 * 1024 / 2;

/// The longest edge a working copy keeps. Enough for a model to read text in a screenshot and to
/// see detail in a photo, and small enough that the copy is a fraction of the original.
pub const MAX_EDGE: u32 = 2048;

/// A picture kept on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    /// The file exactly as uploaded.
    pub original: PathBuf,
    /// What the model is shown — the original itself when no shrink was needed.
    pub working: PathBuf,
    /// Bytes in the original.
    pub bytes: usize,
    /// Bytes in the working copy.
    pub working_bytes: usize,
    /// The original's pixel size, when the header could be read.
    pub size: Option<(u32, u32)>,
    /// Whether a second file was derived.
    pub resized: bool,
    /// The longest edge the working copy ended up with — 0 when nothing was derived.
    ///
    /// The note used to say `min(edge, 2048)` computed from the *original's* size, so a copy that
    /// fell back to 768 px was announced to the model as 2048 px (`#774`).
    pub copy_edge: u32,
}

impl Stored {
    /// The line the user message carries, so the model knows it is looking at a copy and where the
    /// real file is (`#499` acceptance 2). One sentence, no second paragraph.
    pub fn note(&self, name: &str) -> String {
        let size = match self.size {
            Some((w, h)) => format!("{w}×{h}"),
            None => "unknown size".to_string(),
        };
        if self.resized {
            let edge = self.copy_edge;
            format!(
                "[attached: {name} — the original is at {} ({} KB, {size}). You are looking at a \
                 {} px copy; use the original's path with `read_file` or a tool if you need the \
                 full resolution.]",
                self.original.display(),
                self.bytes / 1024,
                edge,
            )
        } else {
            format!(
                "[attached: {name} — {} KB, {size}, stored at {}. This is the original.]",
                self.bytes / 1024,
                self.original.display(),
            )
        }
    }
}

/// Where pictures are kept, and how much room they may take.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    max_total_bytes: u64,
    /// The resize helper, probed on the first picture that actually needs shrinking (`#774`).
    ///
    /// Every `Store::new` used to run up to three subprocesses to answer a question most stores never
    /// ask — `sessions delete` builds a store to call `forget` and paid all three.
    helper: std::sync::OnceLock<Option<Helper>>,
}

impl Store {
    /// `<workspace>/attachments`, or the `[attachments] dir` override (`#1349`).
    ///
    /// The default home is inside the workspace, which is why [`Kept::note`]'s "`read_file` opens
    /// it" is true. An override outside the workspace is a read root too — the runtime adds this
    /// store's directory to [`crate::tools::ReadRoots`] (`#1348`) — so the sentence holds either
    /// way; only writes stay confined to the workspace, because a document somebody attached is
    /// not the agent's to replace.
    pub fn new(root: PathBuf, max_total_bytes: u64) -> Self {
        Self {
            root,
            max_total_bytes,
            helper: std::sync::OnceLock::new(),
        }
    }

    /// Make the store's root exist, before there is a picture to keep (`#1338`).
    ///
    /// The folder used to appear only when a picture big enough to need a separate copy landed in
    /// it, so a store named by `[attachments] dir` and by the docs did not exist on a fresh install
    /// — and an empty `find` read as "the attach was never stored", which is how #1338 was filed.
    /// Idempotent, mode 0700 on a directory this call creates; an existing one keeps its own mode,
    /// because it may be a mount or a directory the person made and shared deliberately.
    pub fn ensure_root(&self) -> Result<(), String> {
        if !self.root.is_dir() {
            std::fs::create_dir_all(&self.root)
                .map_err(|e| format!("could not make {}: {e}", self.root.display()))?;
            restrict(&self.root, 0o700);
        }
        self.write_ignore();
        Ok(())
    }

    /// `#1349`: the store's default home is `<workspace>/attachments`, and a project is a git
    /// repository more often than not. A `.gitignore` holding `*` keeps `git status` clean without
    /// asking the project to know the folder exists. Written once, best effort, and never pruned:
    /// `by_age` reads the session directories and this file sits beside them.
    fn write_ignore(&self) {
        let ignore = self.root.join(".gitignore");
        if !ignore.exists() {
            let _ = std::fs::write(&ignore, "*\n");
        }
    }

    /// The same store with a named helper — a test's only way to exercise the Pillow branch on a
    /// machine that also has ImageMagick (`#499` acceptance 6).
    pub fn with_helper(mut self, helper: Option<Helper>) -> Self {
        self.helper = std::sync::OnceLock::from(helper);
        self
    }

    /// The helper, probing once on first use and never again.
    fn helper(&self) -> Option<Helper> {
        self.helper.get_or_init(Helper::probe).clone()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Keep a picture: the original untouched, and a working copy that fits the wire.
    ///
    /// Bytes are written once per distinct picture — the file name is the hash, so a re-sent
    /// picture is a touch for the LRU clock and no write.
    pub fn keep(
        &self,
        session: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<Stored, String> {
        if bytes.is_empty() {
            return Err("the picture carries no bytes".to_string());
        }
        let (_, ext) = kind(mime, bytes)?;
        let name = sanitise(name, ext);
        let digest = hex16(bytes);
        let dir = self.root.join(sanitise_segment(session));
        let original = dir.join(format!("{digest}-{name}"));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        restrict(&dir, 0o700);
        if !original.exists() {
            self.make_room(bytes.len() as u64, "picture")?;
            write_private(&original, bytes)?;
        } else {
            touch(&original);
        }
        let size = dimensions(bytes);
        // Under the target: the original is what the model gets, and there is no second file.
        if bytes.len() <= COPY_TARGET_BYTES {
            return Ok(Stored {
                working: original.clone(),
                original,
                bytes: bytes.len(),
                working_bytes: bytes.len(),
                size,
                resized: false,
                copy_edge: 0,
            });
        }
        let Some(helper) = self.helper() else {
            return Err(format!(
                "this picture is {} KB and has to be shrunk to {} KB for the request, and no \
                 helper was found to do it: install ImageMagick (`magick`), Python Pillow \
                 (`python3 -m pip install pillow`) or `ffmpeg`. The original is kept at {} — pass \
                 that path instead, and the agent can work on it at full size",
                bytes.len() / 1024,
                COPY_TARGET_BYTES / 1024,
                original.display()
            ));
        };
        let stem = original
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| digest.clone());
        let out_name = format!("{stem}-{MAX_EDGE}.{ext}");
        let working = dir.join(out_name);
        let copy_edge: u32;
        let working_bytes: usize;
        // `#1546`: a copy already at this name is only evidence of a derived copy if it can
        // actually be carried. Before this, `working.exists()` was the whole test, so a copy that
        // an earlier run left oversized or empty was trusted for ever — every later attach returned
        // the error below without ever asking the helper again. One that does not fit is a copy
        // that was never finished, so it is derived again (`rename` replaces it).
        if let Some(bytes) = carriable(&working) {
            // `#1397`: the copy is what the LRU prune sees for a re-attached picture, so it has to
            // age with it — otherwise a session that keeps showing the same photo has its working
            // copy pruned before its original and the next turn has nothing to send.
            touch(&working);
            restrict(&working, 0o600);
            copy_edge = edge_of_copy(&working).unwrap_or(MAX_EDGE);
            working_bytes = bytes;
        } else {
            // Shrink into a temp name and rename, for the same reason the original is written that
            // way (`#774`): a half-written copy is a corrupt picture handed to the model, and the
            // exists-check below cannot tell it from a finished one.
            let tmp = temp_beside(&working);
            match shrink(helper, &original, &tmp, ext) {
                Ok(edge) => {
                    // `#1546`: the copy is measured *before* it becomes the store's working file.
                    // It used to be renamed in and checked afterwards, so a refused copy stayed on
                    // disk, counted against the budget — and `prune_keeping` had already spent
                    // other sessions' files on it. A copy no request can carry is not a copy.
                    let copy_len = std::fs::metadata(&tmp)
                        .map(|m| m.len() as usize)
                        .unwrap_or(0);
                    if copy_len == 0 || copy_len > WIRE_LIMIT_BYTES {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(format!(
                            "the copy of this picture came out at {} KB, {}; nothing was written \
                             for it. The original is kept at {} — pass that path instead, and the \
                             agent can work on it at full size",
                            copy_len / 1024,
                            if copy_len == 0 {
                                "empty".to_string()
                            } else {
                                format!(
                                    "over the {} KB a request may carry",
                                    WIRE_LIMIT_BYTES / 1024
                                )
                            },
                            original.display()
                        ));
                    }
                    // `#1397`: the copy is a second file out of the same budget, and it went in
                    // without the original's `make_room` — so a store already near
                    // `max_total_bytes` went over it by up to `WIRE_LIMIT_BYTES`. The question
                    // here is not "make room for N more" but "am I still inside the budget with
                    // this file in it": the temporary copy is in the store directory, so
                    // `total_bytes()` has counted it since it was written.
                    let keep = [original.as_path(), tmp.as_path()];
                    let held = self.total_bytes();
                    if held > self.max_total_bytes {
                        // `keep` is the attach in progress: the original is the file the
                        // transcript names and `tmp` is the copy being paid for, so the budget is
                        // found by dropping other sessions' oldest files — never these two.
                        let over = held - self.max_total_bytes;
                        // `#1699`: what pruning *could* free, before a byte of it is deleted. The
                        // order used to be "delete, then see whether it was enough", so a copy that
                        // could never fit was paid for with other sessions' files and refused
                        // anyway. Where deleting everything left would still not be enough,
                        // nothing is deleted and the person is told which budget ran out.
                        let prunable: u64 = self
                            .by_age()
                            .into_iter()
                            .filter(|(path, _, _)| !keep.contains(&path.as_path()))
                            .map(|(_, len, _)| len)
                            .sum();
                        if prunable < over {
                            let _ = std::fs::remove_file(&tmp);
                            return Err(format!(
                                "the attachments on disk already hold {} MB of the {} MB \
                                 budget, and the {} KB copy for this picture does not fit even if \
                                 every other session's files were deleted — nothing was deleted, \
                                 and the original is kept at {}. Raise `[attachments] \
                                 max_total_bytes`, or delete a session you no longer need",
                                held / (1024 * 1024),
                                self.max_total_bytes / (1024 * 1024),
                                copy_len / 1024,
                                original.display()
                            ));
                        }
                        if let Err(e) = self.prune_keeping(over, &keep) {
                            let _ = std::fs::remove_file(&tmp);
                            return Err(e);
                        }
                    }
                    if self.total_bytes() > self.max_total_bytes {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(format!(
                            "the attachments on disk already hold {} MB of the {} MB budget, and \
                             the {} KB copy for this picture does not fit — the original is kept \
                             at {}. Raise `[attachments] max_total_bytes`, or delete a session you \
                             no longer need",
                            self.total_bytes() / (1024 * 1024),
                            self.max_total_bytes / (1024 * 1024),
                            copy_len / 1024,
                            original.display()
                        ));
                    }
                    if let Err(e) = std::fs::rename(&tmp, &working) {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(format!("could not install {}: {e}", working.display()));
                    }
                    // The helper writes with the process umask, so the copy was as readable as a
                    // file someone else made, in a `0700` directory this store also promises is
                    // private (`#1397`).
                    restrict(&working, 0o600);
                    // The step's edge is a limit, not a result: a 1200 px photo shrunk at the 2048
                    // step is still 1200 px. The file itself is the answer when it can be read.
                    copy_edge = edge_of_copy(&working).unwrap_or(edge);
                    working_bytes = copy_len;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(e);
                }
            }
        }
        Ok(Stored {
            working,
            original,
            bytes: bytes.len(),
            working_bytes,
            size,
            resized: true,
            copy_edge,
        })
    }

    /// Keep a file as it arrived (`#1349`): no working copy, no resize, the same per-session digest
    /// name and the same budget as a picture.
    ///
    /// A document, an archive or a video is not something the model looks at — it is bytes a tool
    /// runs on. So this stores the bytes and hands back a path; nothing here decodes or validates
    /// the content, because a `.zip` is a `.zip` and a video is whatever `ffmpeg` says it is.
    pub fn keep_file(
        &self,
        session: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<Kept, String> {
        if bytes.is_empty() {
            return Err("the file carries no bytes".to_string());
        }
        let ext = file_ext(name, mime);
        let name = sanitise(name, &ext);
        let digest = hex16(bytes);
        let dir = self.root.join(sanitise_segment(session));
        let path = dir.join(format!("{digest}-{name}"));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        restrict(&dir, 0o700);
        if !path.exists() {
            self.make_room(bytes.len() as u64, "file")?;
            write_private(&path, bytes)?;
        } else {
            touch(&path);
        }
        Ok(Kept {
            path,
            bytes: bytes.len(),
        })
    }

    /// Where [`Self::keep_file`] would put these bytes, without writing anything (`#2034`).
    ///
    /// The turn that carries a file quotes its stored path in the note the model reads, and that
    /// note is part of the turn's character budget. A budget checked after the write leaves an
    /// orphan in the store when it refuses, so the path — and therefore the exact note — has to be
    /// knowable first. Both answers come from the same three helpers, so the plan and the write
    /// cannot disagree.
    pub fn plan_file(&self, session: &str, name: &str, mime: &str, bytes: &[u8]) -> Kept {
        let ext = file_ext(name, mime);
        let name = sanitise(name, &ext);
        let digest = hex16(bytes);
        Kept {
            path: self
                .root
                .join(sanitise_segment(session))
                .join(format!("{digest}-{name}")),
            bytes: bytes.len(),
        }
    }

    /// Make room for `need` bytes, or say why not (`#861`).
    ///
    /// `noun` names what is being kept — a picture or a file — because these sentences are the only
    /// place the person learns which budget ran out.
    fn make_room(&self, need: u64, noun: &str) -> Result<(), String> {
        // A file bigger than the whole budget used to be "made room for" by pruning every other
        // file — including the ones live transcripts point at — and then refused anyway, because it
        // could never fit. Refusing first costs nothing and deletes nothing.
        if need > self.max_total_bytes {
            return Err(format!(
                "the {noun} is {} MB and the whole `[attachments] max_total_bytes` budget is {} MB \
                 — it cannot fit at any age, so nothing was deleted. Raise the budget or shrink \
                 the {noun}",
                (need / (1024 * 1024)).max(1),
                (self.max_total_bytes / (1024 * 1024)).max(1)
            ));
        }
        if self.total_bytes() + need > self.max_total_bytes {
            let freed = self.prune(need)?;
            if self.total_bytes() + need > self.max_total_bytes {
                // `total_bytes()` already excludes what `prune` freed, so subtracting it again
                // underflowed: a debug panic, and about 17 trillion MB in a release build
                // (`#774`). And `/attachments` is not a command — the remedy has to be one that
                // exists.
                return Err(format!(
                    "the attachments on disk already hold {} MB of the {} MB budget{}; \
                     `eclipse sessions delete <id>` (which removes that session's files) or a \
                     bigger `[attachments] max_total_bytes` makes room",
                    self.total_bytes() / (1024 * 1024),
                    self.max_total_bytes / (1024 * 1024),
                    if freed > 0 {
                        format!(
                            ", and pruning {} MB of the oldest was not enough",
                            freed / (1024 * 1024)
                        )
                    } else {
                        String::new()
                    }
                ));
            }
        }
        Ok(())
    }

    /// Every file and directory this store holds, oldest first — the pruning order.
    fn by_age(&self) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut out = Vec::new();
        let Ok(sessions) = std::fs::read_dir(&self.root) else {
            return out;
        };
        for session in sessions.flatten() {
            let Ok(files) = std::fs::read_dir(session.path()) else {
                continue;
            };
            for file in files.flatten() {
                let Ok(meta) = file.metadata() else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }
                let when = meta
                    .modified()
                    .or_else(|_| meta.accessed())
                    .unwrap_or(std::time::UNIX_EPOCH);
                out.push((file.path(), meta.len(), when));
            }
        }
        out.sort_by_key(|(_, _, when)| *when);
        out
    }

    /// Bytes on disk across every session.
    pub fn total_bytes(&self) -> u64 {
        self.by_age().iter().map(|(_, len, _)| *len).sum()
    }

    /// Delete the oldest files until `need` bytes are freed, or nothing is left to delete.
    ///
    /// Least-recently-used, not per-session: the budget is about the disk, and a session nobody has
    /// opened in a month is the right thing to lose. Returns the bytes freed.
    pub fn prune(&self, need: u64) -> Result<u64, String> {
        self.prune_keeping(need, &[])
    }

    /// [`Store::prune`] that never deletes `keep` — the files of an attach in progress (`#1397`).
    ///
    /// The attach in progress is the *newest* thing in the store, so age order alone protects it
    /// until everything older is gone; `keep` is what protects it after that, because the original
    /// is the file the transcript names and pruning it to make room for the copy is the wrong trade.
    fn prune_keeping(&self, need: u64, keep: &[&Path]) -> Result<u64, String> {
        let mut freed = 0;
        for (path, len, _) in self.by_age() {
            if freed >= need {
                break;
            }
            if keep.contains(&path.as_path()) {
                continue;
            }
            match std::fs::remove_file(&path) {
                Ok(()) => freed += len,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("could not remove {}: {e}", path.display())),
            }
        }
        // Directories are left alone: pruning deletes files, and a directory emptied by pruning is
        // the caller's own attach in progress — `forget` is what removes a session's directory.
        Ok(freed)
    }

    /// Remove every picture a session kept.
    ///
    /// Called for the CLI's `sessions delete` and, through [`forget_in`], from the store's own
    /// `delete` — which is what the dashboard, `sessions prune` and the API pruner all go through.
    /// Before `#774` this was reached from the CLI alone, so each of those paths deleted a
    /// transcript and left up to 2 GB of pictures behind it.
    pub fn forget(&self, session: &str) -> Result<(), String> {
        forget_in(&self.root, session)
    }
}

/// Remove a session's pictures from a store root the caller *knows*.
///
/// `#1396`: this is what a caller holding the configured root calls — `SessionStore::delete`,
/// whose store carries it since that issue. [`forget_beside`] is the guess, and on a current
/// install the guess is wrong; this one is not a guess.
pub fn forget_in(root: &Path, session: &str) -> Result<(), String> {
    forget_dir(root, session)
}

/// Remove a session's pictures when all the caller knows is where the sessions live.
///
/// Before `#1349` the attachment root was `<state_dir>/attachments`, a sibling of
/// `<state_dir>/sessions`, so a caller holding only the sessions directory could find it. The store
/// lives under the workspace now (`#1349`, `#1360`), which is not a sibling of anything the sessions
/// directory knows: this stays as the old layout's cleanup and returns quietly when that directory
/// is absent, which on a current install it always is. `sessions delete` builds the real store and
/// calls `forget` on it.
pub fn forget_beside(sessions_dir: &Path, session: &str) -> Result<(), String> {
    let Some(state) = sessions_dir.parent() else {
        return Ok(());
    };
    let root = state.join("attachments");
    if !root.is_dir() {
        return Ok(());
    }
    forget_dir(&root, session)
}

fn forget_dir(root: &Path, session: &str) -> Result<(), String> {
    let dir = root.join(sanitise_segment(session));
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("could not remove {}: {e}", dir.display())),
    }
}

/// One of the three helpers this build knows how to drive, chosen by what is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Helper {
    /// ImageMagick 7's `magick`, or IM 6's `convert`.
    Magick(PathBuf),
    /// `python3` with Pillow importable.
    Pillow(PathBuf),
    Ffmpeg(PathBuf),
}

impl Helper {
    /// The first that works, in the order the issue asked for: ImageMagick, Pillow, ffmpeg.
    pub fn probe() -> Option<Self> {
        for candidate in ["magick", "convert"] {
            if let Some(path) = which(candidate) {
                if works(&path, &["-version"]) {
                    return Some(Self::Magick(path));
                }
            }
        }
        if let Some(path) = which("python3") {
            if works(
                &path,
                &[
                    "-c",
                    "import PIL.Image, sys; sys.exit(0 if PIL.Image.__version__ else 1)",
                ],
            ) {
                return Some(Self::Pillow(path));
            }
        }
        which("ffmpeg")
            .filter(|path| works(path, &["-version"]))
            .map(Self::Ffmpeg)
    }

    /// What `doctor` says about it.
    pub fn name(&self) -> String {
        match self {
            Self::Magick(p) => format!("ImageMagick ({})", p.display()),
            Self::Pillow(p) => format!("Pillow via {}", p.display()),
            Self::Ffmpeg(p) => format!("ffmpeg ({})", p.display()),
        }
    }
}

/// Shrink `from` into `to`, stepping quality first and resolution second.
///
/// Resolution is what a model reads, so it goes last: a 2048 px copy at q70 still has the text in
/// it, and a 1024 px copy at q95 does not.
fn shrink(helper: Helper, from: &Path, to: &Path, ext: &str) -> Result<u32, String> {
    let jpeg = ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg");
    let steps = if jpeg {
        // Quality first, at the full edge: a 2048 px copy at q78 still has the text in it, and a
        // 1024 px copy at q95 does not.
        vec![(MAX_EDGE, 88), (MAX_EDGE, 78), (1536, 82), (1024, 80)]
    } else {
        // PNG is lossless: the only step that works is fewer pixels.
        vec![(MAX_EDGE, 0), (1536, 0), (1024, 0), (768, 0)]
    };
    let mut last = String::new();
    let mut steps_last_edge = MAX_EDGE;
    for (edge, quality) in steps {
        steps_last_edge = edge;
        match run(helper.clone(), from, to, edge, quality) {
            Ok(()) => {
                let len = std::fs::metadata(to).map(|m| m.len() as usize).unwrap_or(0);
                if len > 0 && len <= COPY_TARGET_BYTES {
                    return Ok(edge);
                }
                last = format!("{} KB at {edge} px", len / 1024);
            }
            Err(e) => last = e,
        }
    }
    // Something was written and is merely bigger than the target: the caller checks the hard limit,
    // so a copy under the wire limit is still a copy worth sending.
    if to.exists() && std::fs::metadata(to).map(|m| m.len() as usize).unwrap_or(0) > 0 {
        return Ok(steps_last_edge);
    }
    Err(format!("could not shrink the picture ({last})"))
}

fn run(helper: Helper, from: &Path, to: &Path, edge: u32, quality: u32) -> Result<(), String> {
    let (program, args) = match helper {
        Helper::Magick(bin) => {
            let mut args: Vec<String> = vec![
                from.display().to_string(),
                "-resize".into(),
                format!("{edge}x{edge}>"),
                "-strip".into(),
            ];
            if quality > 0 {
                args.push("-quality".into());
                args.push(quality.to_string());
            }
            args.push(to.display().to_string());
            (bin, args)
        }
        Helper::Pillow(bin) => {
            // `thumbnail` keeps the aspect ratio and never enlarges; `sys.argv` keeps the script
            // free of anything a shell would have to quote.
            let script = "import sys\n\
                          from PIL import Image\n\
                          src, dst, edge, quality = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])\n\
                          im = Image.open(src)\n\
                          im.thumbnail((edge, edge))\n\
                          if quality:\n\
                          \x20   im.save(dst, quality=quality, optimize=True)\n\
                          else:\n\
                          \x20   im.save(dst, optimize=True)\n";
            (
                bin,
                vec![
                    "-c".into(),
                    script.into(),
                    from.display().to_string(),
                    to.display().to_string(),
                    edge.to_string(),
                    quality.to_string(),
                ],
            )
        }
        Helper::Ffmpeg(bin) => {
            let mut args: Vec<String> = vec![
                "-y".into(),
                "-loglevel".into(),
                "error".into(),
                "-i".into(),
                from.display().to_string(),
                "-vf".into(),
                format!(
                    "scale='min({edge},iw)':'min({edge},ih)':force_original_aspect_ratio=decrease"
                ),
            ];
            if quality > 0 {
                args.push("-q:v".into());
                // ffmpeg's JPEG scale is 2–31 and runs the other way.
                args.push((31u32.saturating_sub(quality / 4)).clamp(2, 31).to_string());
            }
            args.push(to.display().to_string());
            (bin, args)
        }
    };
    let out = finish(
        std::process::Command::new(&program).args(&args),
        HELPER_DEADLINE,
    )
    .map_err(|e| format!("{} could not run: {e}", program.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{} failed on {}: {}",
            program.display(),
            from.display(),
            err.lines().next().unwrap_or("no message")
        ));
    }
    Ok(())
}

/// The edges one re-encode step may shrink a picture to (`#2687`).
///
/// A **fixed** table, walked from the least aggressive step, and the result is cached by content:
/// the send path rebuilds the request from the store on every turn, so a re-encode that was not
/// cached would be applied again and again to its own output and a screenshot would dissolve over
/// a long session.
pub const REENCODE_EDGES: &[u32] = &[1536, 1024, 768];

/// How many re-encode steps there are — the caller walks `0..REENCODE_STEPS`.
pub const REENCODE_STEPS: usize = REENCODE_EDGES.len();

/// The JPEG quality a re-encode step uses. Lossless formats ignore it — resolution is the only
/// lever a PNG has, which is why the edges walk down as well.
const REENCODE_QUALITY: u32 = 80;

/// How many re-encoded pictures the cache may hold before the oldest is dropped (`#2687`).
const REENCODE_KEEP_FILES: usize = 256;

/// How many bytes the cache may hold before the oldest is dropped (`#2687`).
const REENCODE_KEEP_BYTES: u64 = 64 * 1024 * 1024;

/// Re-encodes an over-budget picture smaller, and remembers what it produced (`#2687`).
///
/// A request over [`crate::context::REQUEST_BODY_BUDGET_BYTES`] used to lose the pixels outright:
/// the picture went out as its description and the model could no longer see. A picture a model
/// cannot re-see is the most expensive thing in a context to lose — it can re-read a file, but the
/// screenshot is gone — so the cheaper move is taken first: the same picture, smaller.
///
/// The helper is probed lazily, on the first picture that actually has to shrink, so a turn
/// inside the budget pays nothing for this. With no helper the answer is `None` everywhere and the
/// caller falls back to today's eviction unchanged.
pub struct Reencoder {
    helper: std::sync::OnceLock<Option<Helper>>,
    cache: Option<PathBuf>,
}

impl Reencoder {
    /// A reencoder whose results land under `cache`, or an uncached one for `None`.
    pub fn new(cache: Option<PathBuf>) -> Self {
        Self {
            helper: std::sync::OnceLock::new(),
            cache,
        }
    }

    /// The same reencoder with a named helper — a test's only way to exercise the branch on a
    /// machine that also has ImageMagick, the rule [`Store::with_helper`] follows.
    pub fn with_helper(mut self, helper: Option<Helper>) -> Self {
        self.helper = std::sync::OnceLock::from(helper);
        self
    }

    /// The helper, probing once on first use and never again.
    fn helper(&self) -> Option<Helper> {
        self.helper.get_or_init(Helper::probe).clone()
    }

    /// Whether anything here can re-encode at all. `false` leaves today's behaviour: the caller
    /// lets [`crate::context::evict_older_pictures`] retire the picture as its description.
    pub fn available(&self) -> bool {
        self.helper().is_some()
    }

    /// The picture at `step`, as `(mime, data_url)` — `None` when nothing smaller came out.
    ///
    /// The mime is read off the **bytes** the helper wrote ([`kind`]) rather than copied from the
    /// input, so a step that changed the format cannot leave a stale mime in a data URL
    /// [`Message::wire_content`](crate::message::Message::wire_content) builds from that field.
    pub fn shrink(&self, url: &str, step: usize) -> Option<(String, String)> {
        let edge = *REENCODE_EDGES.get(step)?;
        let payload = url.split_once(',')?.1;
        let input = crate::message::decode_base64(payload)?;
        let (_, ext) = kind("", &input).ok()?;
        let digest = crate::memory_bank::fingerprint(url);
        let name = format!("{digest:016x}-{step}.{ext}");
        if let Some(root) = &self.cache {
            if let Some(out) = std::fs::read(root.join(&name))
                .ok()
                .filter(|b| !b.is_empty())
            {
                if out.len() < input.len() {
                    let (mime, _) = kind("", &out).ok()?;
                    return Some((mime.to_string(), crate::message::data_url(mime, &out)));
                }
            }
        }
        // The cache missed, so the helper has to run — and a host without one sends today's body.
        let helper = self.helper()?;
        let quality = match ext {
            "jpg" => REENCODE_QUALITY,
            _ => 0,
        };
        let out_bytes = reencode_bytes(helper, &input, ext, edge, quality)?;
        if out_bytes.len() >= input.len() {
            // Nothing gained: a step that does not make the picture smaller is not a step.
            return None;
        }
        if let Some(root) = &self.cache {
            let _ = std::fs::create_dir_all(root);
            let path = root.join(&name);
            if std::fs::write(&path, &out_bytes).is_ok() {
                sweep_files(root, REENCODE_KEEP_FILES, REENCODE_KEEP_BYTES, &path);
            }
        }
        let (mime, _) = kind("", &out_bytes).ok()?;
        Some((mime.to_string(), crate::message::data_url(mime, &out_bytes)))
    }
}

/// One re-encode: `bytes` shrunk to `edge` into a temp file, read back, temp removed.
///
/// `None` on any failure — no helper, a helper that refused, an empty output — because the caller
/// has a working fallback and a picture that cannot be shrunk is today's picture.
fn reencode_bytes(
    helper: Helper,
    bytes: &[u8],
    ext: &str,
    edge: u32,
    quality: u32,
) -> Option<Vec<u8>> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("eclipse-reencode-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let from = dir.join(format!("{n}-in.{ext}"));
    let to = dir.join(format!("{n}-out.{ext}"));
    std::fs::write(&from, bytes).ok()?;
    let outcome = run(helper, &from, &to, edge, quality)
        .ok()
        .and_then(|()| std::fs::read(&to).ok())
        .filter(|out| !out.is_empty());
    let _ = std::fs::remove_file(&from);
    let _ = std::fs::remove_file(&to);
    outcome
}

/// Delete the oldest files under `root` until at most `keep_files` files and `keep_bytes` bytes
/// remain, never touching `keep` — the file the caller has just written.
///
/// `root` is walked one level deep as well as level-free, so both shapes this tree uses are
/// covered: `<root>/<session>/<file>` (the tool-output spill, `#2685`) and `<root>/<file>` (the
/// re-encode cache, `#2687`). A directory that only grows is its own problem; nothing here fails a
/// caller, because a cache that cannot be trimmed is still a cache that was written.
pub(crate) fn sweep_files(root: &Path, keep_files: usize, keep_bytes: u64, keep: &Path) {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64, std::time::SystemTime)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                walk(&entry.path(), out);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let when = meta
                .modified()
                .or_else(|_| meta.accessed())
                .unwrap_or(std::time::UNIX_EPOCH);
            out.push((entry.path(), meta.len(), when));
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut count = files.len();
    let mut bytes: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if count <= keep_files && bytes <= keep_bytes {
        return;
    }
    files.sort_by_key(|(_, _, when)| *when);
    for (path, len, _) in files {
        if count <= keep_files && bytes <= keep_bytes {
            break;
        }
        if path == keep {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            count -= 1;
            bytes = bytes.saturating_sub(len);
        }
    }
}

/// How long a resize or a probe may take before it is killed.
///
/// These are synchronous calls on the async turn path, so a stalled `magick` on a huge or malicious
/// image blocked the turn and its runtime worker thread with nothing to stop it (`#774`). A
/// successful shrink of a 20-megapixel photo is a second or two; a probe is milliseconds.
const HELPER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
const PROBE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// Run a helper, and kill it if it has not finished by `limit`.
fn finish(
    cmd: &mut std::process::Command,
    limit: std::time::Duration,
) -> Result<std::process::Output, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().map_err(|e| e.to_string()),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "did not finish within {}s and was killed",
                        limit.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|p| p.is_file())
}

fn works(bin: &Path, args: &[&str]) -> bool {
    finish(std::process::Command::new(bin).args(args), PROBE_DEADLINE)
        .map(|out| out.status.success())
        .unwrap_or(false)
}

/// The extension for a picture, and a refusal for anything else — the same four types the wire
/// carries, checked against the bytes rather than the header's word for them.
pub(crate) fn kind(mime: &str, bytes: &[u8]) -> Result<(&'static str, &'static str), String> {
    let found = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ("image/png", "png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        ("image/jpeg", "jpg")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ("image/webp", "webp")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ("image/gif", "gif")
    } else {
        return Err(format!(
            "the bytes are not a picture this build can carry ({mime}); a picture has to be PNG, \
             JPEG, WebP or GIF"
        ));
    };
    Ok(found)
}

/// The pixel size, read from the header — PNG, JPEG, WebP and GIF, no decoder.
///
/// This is deliberately a header read and not a decode: it costs nothing, it cannot fail on a valid
/// file the helpers can still open, and the number is only used to tell the model what it has.
pub(crate) fn dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() > 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return Some((w, h));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        if bytes.len() < 10 {
            return None;
        }
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Some((w, h));
    }
    if bytes.len() > 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return webp_size(bytes);
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return jpeg_size(bytes);
    }
    None
}

/// A JPEG's size lives in whichever start-of-frame marker comes first, after a run of segments.
fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    while i + 9 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        let marker = bytes[i + 1];
        // Standalone markers carry no length.
        if (0xD0..=0xD9).contains(&marker) || marker == 0x01 {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        // SOF0..SOF15, except the four that are not frames (DHT, JPG, DAC).
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

fn webp_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let chunk = &bytes[12..16];
    match chunk {
        b"VP8X" if bytes.len() >= 30 => {
            let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
            let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
            Some((w, h))
        }
        b"VP8 " if bytes.len() >= 30 => {
            let w = u16::from_le_bytes([bytes[26], bytes[27]]) as u32 & 0x3FFF;
            let h = u16::from_le_bytes([bytes[28], bytes[29]]) as u32 & 0x3FFF;
            Some((w, h))
        }
        b"VP8L" if bytes.len() >= 25 => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h))
        }
        _ => None,
    }
}

/// The hash in the file name: the first 16 hex characters of SHA-256.
fn hex16(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A file kept as it arrived — a document, an archive, a video (`#1349`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// Where the bytes are, exactly as they arrived.
    pub path: PathBuf,
    /// Bytes on disk.
    pub bytes: usize,
}

impl Kept {
    /// The line the turn carries (`#1349`).
    ///
    /// One sentence: what the file is, how big, and where. It also says what the file is *not* — a
    /// video is bytes for a tool, not something this model watches — because a model that has been
    /// handed a path will otherwise describe what it imagines is in it.
    pub fn note(&self, name: &str, mime: &str) -> String {
        format!(
            "--- attached file: {name} ({mime}, {} KB) — stored at {}. `read_file` opens it; a video \
             or an audio file is bytes for a tool, not something this model watches. ---",
            self.bytes / 1024,
            self.path.display()
        )
    }
}

/// Decode a `data:` URL a page built (`#1349`).
///
/// A file's bytes never ride in the message: a 20 MB video would be 27 MB of base64 re-sent with
/// every turn of the session, so the page sends it once and the store keeps it. The cap is checked
/// against the declared payload length *before* decoding — a body that cannot decode to something
/// under the limit is refused without allocating it — and again afterwards, because the declaration
/// is only a claim.
pub fn decode_data_url(url: &str, max_bytes: usize) -> Result<(String, Vec<u8>), String> {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("data:") else {
        return Err("a file attachment has to be a base64 data: URL".to_string());
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err("that data URL has no body".to_string());
    };
    let mut bits = meta.split(';');
    let declared = bits.next().unwrap_or("").trim().to_ascii_lowercase();
    let mime = if declared.is_empty() {
        "application/octet-stream".to_string()
    } else {
        declared
    };
    if !bits.any(|bit| bit.eq_ignore_ascii_case("base64")) {
        return Err("only base64 data URLs are accepted".to_string());
    }
    // Base64 is 4 characters per 3 payload bytes.
    let about = payload.len() / 4 * 3;
    if about > max_bytes + 3 {
        return Err(format!(
            "the file is about {} MB and a single attachment may be {} MB",
            (about / (1024 * 1024)).max(1),
            max_bytes / (1024 * 1024)
        ));
    }
    let decoded = crate::message::decode_base64(payload)
        .ok_or_else(|| "that data URL is not valid base64".to_string())?;
    if decoded.is_empty() {
        return Err("that attachment is empty".to_string());
    }
    if decoded.len() > max_bytes {
        return Err(format!(
            "the file is {} MB and a single attachment may be {} MB",
            (decoded.len() / (1024 * 1024)).max(1),
            max_bytes / (1024 * 1024)
        ));
    }
    Ok((mime, decoded))
}

/// The extension a kept file lands under (`#1349`).
///
/// The name's own extension when it has a usable one — that is what the person will look for — and
/// otherwise one derived from the type, so a picker that sent `photo` with `image/jpeg` still lands
/// as `.jpg`. Anything else is `.bin`: a wrong extension is worse than a dull one, because a tool
/// trusts it.
fn file_ext(name: &str, mime: &str) -> String {
    if let Some((_, ext)) = name.rsplit_once('.') {
        let kept: String = ext.chars().take(8).collect();
        if kept.chars().count() == ext.chars().count()
            && !kept.is_empty()
            && kept.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return kept.to_ascii_lowercase();
        }
    }
    let from_mime = match mime {
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" | "application/x-gzip" => "gz",
        "application/x-tar" => "tar",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "video/mp4" => "mp4",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/ogg" => "ogg",
        "audio/flac" => "flac",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "bin",
    };
    from_mime.to_string()
}

/// A name safe to put on disk: no separators, no dots at the front, nothing shell-special.
fn sanitise(name: &str, ext: &str) -> String {
    // The leaf first, then its stem: falling back to `name` here dropped the leaf a path had
    // already given (`#1984`), so `/home/u/recording` became `home-u-recording.<ext>` truncated at
    // 40 characters instead of `recording.<ext>`.
    let leaf = name.rsplit('/').next().unwrap_or("picture");
    let stem = leaf.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(leaf);
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-');
    let stem = if cleaned.is_empty() {
        "picture"
    } else {
        cleaned
    };
    format!("{}.{ext}", stem.chars().take(40).collect::<String>())
}

fn sanitise_segment(session: &str) -> String {
    let cleaned: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    // Whole or not at all (`#774`): the file name is the picture's hash, so a truncated original
    // left by a crash or a full disk was reused as the real thing on the next attach of the same
    // picture, and the length check below never looked at the original.
    let tmp = temp_beside(path);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not write {}: {e}", path.display()));
    }
    restrict(&tmp, 0o600);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("could not install {}: {e}", path.display()));
    }
    restrict(path, 0o600);
    Ok(())
}

/// The longest edge of a picture already on disk, when its header can be read.
fn edge_of_copy(path: &Path) -> Option<u32> {
    let bytes = std::fs::read(path).ok()?;
    dimensions(&bytes).map(|(w, h)| w.max(h))
}

/// A working copy that can actually go on a request: its size, or `None` when there is no copy at
/// that name, or the one there is is empty or past [`WIRE_LIMIT_BYTES`] (`#1546`).
fn carriable(path: &Path) -> Option<usize> {
    let len = std::fs::metadata(path).ok()?.len() as usize;
    (len > 0 && len <= WIRE_LIMIT_BYTES).then_some(len)
}

/// A name nothing else is using, beside `path`: the same directory, so the rename that installs it
/// is atomic, and a counter so two concurrent attaches of one picture cannot share it (`#774`).
fn temp_beside(path: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "picture".to_string());
    // The extension is kept and last: Pillow and ffmpeg both decide the output format from it, and
    // a name ending in `.tmp` made every shrink fail on an unknown extension.
    let name = match path.extension().map(|e| e.to_string_lossy().to_string()) {
        Some(ext) if !ext.is_empty() => {
            format!("{stem}.{}.{n}.tmp.{ext}", std::process::id())
        }
        _ => format!("{stem}.{}.{n}.tmp", std::process::id()),
    };
    path.with_file_name(name)
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) {}

fn touch(path: &Path) {
    // The mtime is the LRU clock, so a picture sent again has to read as recent — and nothing in
    // the file may change to make that true.
    if let Ok(file) = std::fs::OpenOptions::new().read(true).open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A valid PNG of the requested size, built here rather than shipped as a fixture.
    ///
    /// The IDAT holds *stored* deflate blocks (no compression at all), which keeps the encoder to
    /// arithmetic this file already has to do and makes a picture big enough to exercise the shrink
    /// path without committing megabytes to the repository.
    pub fn png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
        let mut raw = Vec::with_capacity((height * (1 + width * 3)) as usize);
        for y in 0..height {
            raw.push(0); // filter: none
            for x in 0..width {
                // A pattern rather than a flat fill: a flat image compresses to nothing, and the
                // point of this fixture is a file with real size.
                raw.extend_from_slice(&[
                    rgb[0].wrapping_add((x % 251) as u8),
                    rgb[1].wrapping_add((y % 241) as u8),
                    rgb[2],
                ]);
            }
        }
        let zlib = stored_zlib(&raw);
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB, no interlace
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &zlib);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_input = kind.to_vec();
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&crc(&crc_input).to_be_bytes());
    }

    fn crc(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in data {
            crc ^= *byte as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn stored_zlib(raw: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78, 0x01];
        let mut rest = raw;
        loop {
            let take = rest.len().min(65535);
            let last = take == rest.len();
            out.push(if last { 1 } else { 0 });
            out.extend_from_slice(&(take as u16).to_le_bytes());
            out.extend_from_slice(&(!(take as u16)).to_le_bytes());
            out.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if last {
                break;
            }
        }
        let mut a: u32 = 1;
        let mut b: u32 = 0;
        for byte in raw {
            a = (a + *byte as u32) % 65521;
            b = (b + a) % 65521;
        }
        out.extend_from_slice(&((b << 16) | a).to_be_bytes());
        out
    }

    /// A store with a real helper, or `None` when this machine has none installed.
    ///
    /// A test that needs bytes actually shrunk has to skip where no resizer exists — CI has none of
    /// the three — rather than assert something only this box can do. What the shrink *decides* is
    /// covered by the step list and the size reader, which need no helper at all.
    fn store_with_helper() -> Option<(tempfile::TempDir, Store)> {
        let helper = Helper::probe()?;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), 2 * 1024 * 1024 * 1024)
            .with_helper(Some(helper));
        Some((dir, store))
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), 2 * 1024 * 1024 * 1024);
        (dir, store)
    }

    #[test]
    fn the_header_reads_the_size_without_decoding_anything() {
        let picture = png(37, 19, [10, 20, 30]);
        assert_eq!(dimensions(&picture), Some((37, 19)));
        // A JPEG built by hand: SOI, an APP0 segment, then SOF0 with the size.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend_from_slice(&[0u8; 14]);
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        jpeg.extend_from_slice(&[0x01, 0x2C]); // 300 rows
        jpeg.extend_from_slice(&[0x01, 0xF4]); // 500 columns
        jpeg.extend_from_slice(&[0u8; 12]);
        assert_eq!(dimensions(&jpeg), Some((500, 300)));
        assert_eq!(dimensions(b"not a picture"), None);
    }

    /// `#1338`: the folder exists before the first picture, and a directory that is already there
    /// keeps the mode its owner gave it — the store may be a mount someone shared on purpose.
    #[test]
    fn the_store_makes_its_root_private_and_leaves_an_existing_one_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("attachments");
        let store = Store::new(root.clone(), 1 << 20);
        store.ensure_root().unwrap();
        assert!(root.is_dir());
        // A root this call created is 0700: it will hold the originals.
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // Twice is a no-op, and an existing directory is not re-moded behind its owner's back.
        restrict(&root, 0o755);
        store.ensure_root().unwrap();
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn a_small_picture_is_its_own_working_copy_and_is_written_once() {
        let (_dir, store) = store();
        let picture = png(64, 64, [1, 2, 3]);
        let first = store.keep("s1", "shot.png", "image/png", &picture).unwrap();
        assert!(!first.resized);
        assert_eq!(first.working, first.original);
        assert_eq!(std::fs::read(&first.original).unwrap(), picture);
        // The same bytes again: no second file, and the note says it is the original.
        let again = store.keep("s1", "shot.png", "image/png", &picture).unwrap();
        assert_eq!(again.original, first.original);
        assert!(again.note("shot.png").contains("This is the original"));
    }

    #[test]
    fn the_original_is_byte_identical_and_the_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, store) = store();
        let picture = png(64, 64, [9, 9, 9]);
        let kept = store
            .keep("s1", "../../etc/passwd.png", "image/png", &picture)
            .unwrap();
        assert_eq!(std::fs::read(&kept.original).unwrap(), picture);
        assert!(
            kept.original.starts_with(store.root()),
            "a name cannot escape the store: {}",
            kept.original.display()
        );
        let mode = std::fs::metadata(&kept.original)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(kept.original.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }

    #[test]
    fn a_bigger_picture_is_kept_whole_and_shrunk_for_the_wire() {
        let Some((_dir, store)) = store_with_helper() else {
            return;
        };
        let picture = png(1200, 1200, [200, 30, 40]);
        assert!(
            picture.len() > COPY_TARGET_BYTES,
            "the fixture has to be over the target: {} bytes",
            picture.len()
        );
        let kept = store
            .keep("s1", "photo.png", "image/png", &picture)
            .unwrap_or_else(|why| panic!("{why}"));
        assert!(kept.resized, "a picture over the target gets a copy");
        assert_eq!(std::fs::read(&kept.original).unwrap(), picture);
        assert_ne!(kept.working, kept.original);
        assert!(
            kept.working_bytes <= COPY_TARGET_BYTES,
            "the copy is {} bytes",
            kept.working_bytes
        );
        let copy = std::fs::read(&kept.working).unwrap();
        let (w, h) = dimensions(&copy).expect("the copy is a picture");
        assert!(w.max(h) <= MAX_EDGE, "{}×{}", w, h);
        let note = kept.note("photo.png");
        assert!(note.contains("copy"), "{note}");
        assert!(
            note.contains(&kept.original.display().to_string()),
            "{note}"
        );
    }

    #[test]
    fn the_original_keeps_its_pixels_while_the_copy_is_smaller() {
        // The case the issue was filed about: a picture from a camera, far over the wire limit.
        let Some((_dir, store)) = store_with_helper() else {
            return;
        };
        let picture = png(3000, 2000, [90, 120, 150]);
        assert!(picture.len() > 8 * 1024 * 1024, "{} bytes", picture.len());
        let kept = store
            .keep("s1", "camera.png", "image/png", &picture)
            .unwrap_or_else(|why| panic!("{why}"));
        // Acceptance 1 and 3: the file on disk is the upload, and it is still 3000×2000 — so a
        // later turn can crop it at full resolution.
        assert_eq!(std::fs::read(&kept.original).unwrap(), picture);
        assert_eq!(dimensions(&picture), Some((3000, 2000)));
        assert_eq!(kept.size, Some((3000, 2000)));
        // Acceptance 1: the copy fits the wire.
        assert!(
            kept.working_bytes <= COPY_TARGET_BYTES,
            "{}",
            kept.working_bytes
        );
        assert!(kept.working_bytes < kept.bytes);
        // Acceptance 2: the message says both facts, and names the copy a copy.
        let note = kept.note("camera.png");
        assert!(note.contains("3000×2000"), "{note}");
        assert!(note.contains("copy"), "{note}");
        assert!(
            note.contains(&kept.original.display().to_string()),
            "{note}"
        );
        // The copy is a second file, so the note's promise is true.
        assert!(kept.working.exists());
        assert_ne!(kept.working, kept.original);
    }

    #[test]
    fn with_no_helper_the_original_is_still_kept_and_the_refusal_says_so() {
        let (_dir, store) = store();
        let store = store.with_helper(None);
        let picture = png(1200, 1200, [5, 6, 7]);
        let why = store
            .keep("s1", "photo.png", "image/png", &picture)
            .expect_err("no helper, no copy");
        assert!(why.contains("ImageMagick"), "{why}");
        assert!(why.contains("ffmpeg"), "{why}");
        assert!(why.contains("original is kept"), "{why}");
    }

    #[test]
    fn the_pillow_branch_shrinks_a_picture_on_its_own() {
        let Some(pillow) = which("python3").filter(|p| works(p, &["-c", "import PIL.Image"]))
        else {
            return; // Pillow is not installed here: the ffmpeg branch covers this box.
        };
        let (_dir, store) = store();
        let store = store.with_helper(Some(Helper::Pillow(pillow)));
        let picture = png(1500, 900, [12, 200, 12]);
        let kept = store.keep("s1", "wide.png", "image/png", &picture).unwrap();
        assert!(kept.resized);
        let copy = std::fs::read(&kept.working).unwrap();
        let (w, h) = dimensions(&copy).expect("still a picture");
        assert!(w.max(h) <= MAX_EDGE, "{}×{}", w, h);
        assert!(
            copy.len() < picture.len(),
            "{} vs {}",
            copy.len(),
            picture.len()
        );
    }

    /// `#774`: the refusal subtracted bytes `prune` had already freed, so its own message
    /// underflowed — a panic in a debug build, about 17 trillion MB in a release one — and the real
    /// "budget too small" sentence was never seen.
    #[test]
    fn a_picture_bigger_than_the_whole_budget_refuses_instead_of_underflowing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), 4 * 1024).with_helper(None);
        let picture = png(64, 64, [1, 2, 3]);
        assert!(
            picture.len() as u64 > 4 * 1024,
            "the fixture has to be over the whole budget: {} bytes",
            picture.len()
        );
        let err = store
            .keep("s1", "big.png", "image/png", &picture)
            .unwrap_err();
        assert!(err.contains("budget"), "{err}");
        assert!(
            !err.contains("18446744073709551615"),
            "the freed bytes were subtracted twice: {err}"
        );
        assert!(
            !err.contains("/attachments clear"),
            "the remedy named a command that does not exist: {err}"
        );
    }

    /// `#774`: the note computed the copy's edge from the *original*, so a copy that fell back to a
    /// smaller step was announced at the top step. What it says has to be the file that exists.
    #[test]
    fn the_note_names_the_edge_the_copy_really_has() {
        let Some((_dir, store)) = store_with_helper() else {
            return;
        };
        let picture = png(1200, 1200, [7, 8, 9]);
        let kept = store.keep("s1", "wide.png", "image/png", &picture).unwrap();
        if !kept.resized {
            return;
        }
        let real = edge_of_copy(&kept.working).expect("the copy's header");
        assert_eq!(
            kept.copy_edge,
            real,
            "the stored edge is the copy's own: {}",
            kept.working.display()
        );
        assert!(
            kept.note("wide.png").contains(&format!("{real} px copy")),
            "{}",
            kept.note("wide.png")
        );
    }

    /// `#774`: a half-written file was accepted as complete, because the name is the picture's hash
    /// and the only check was `exists()`. Nothing half-written is left behind now, and both files in
    /// the session's directory are whole pictures.
    #[test]
    fn a_kept_picture_leaves_no_partial_file_behind() {
        let Some((_dir, store)) = store_with_helper() else {
            return;
        };
        let picture = png(1200, 1200, [3, 4, 5]);
        let kept = store.keep("s1", "shot.png", "image/png", &picture).unwrap();
        let dir = kept.original.parent().unwrap();
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert!(
            names
                .iter()
                .all(|n| !n.ends_with(".tmp") && !n.contains(".tmp.")),
            "a scratch name survived the write: {names:?}"
        );
        assert_eq!(std::fs::read(&kept.original).unwrap(), picture);
        assert!(
            edge_of_copy(&kept.working).is_some(),
            "the working copy is a readable picture, not a truncation"
        );
    }

    /// `#774`: a helper that never returns blocked the turn — and its runtime worker thread — with
    /// nothing to stop it.
    #[test]
    fn a_helper_that_hangs_is_killed_at_the_deadline() {
        if which("sleep").is_none() {
            return;
        }
        let started = std::time::Instant::now();
        let err = finish(
            std::process::Command::new("sleep").arg("30"),
            std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(err.contains("killed"), "{err}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "waited {:?} on a process with a 200 ms deadline",
            started.elapsed()
        );
    }

    #[test]
    fn the_budget_prunes_the_oldest_first_and_then_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let picture = png(1200, 1200, [1, 1, 1]);
        let one = picture.len() as u64;
        let Some(helper) = Helper::probe() else {
            return;
        };
        let store = Store::new(dir.path().join("a"), one * 2).with_helper(Some(helper));
        store.keep("old", "a.png", "image/png", &picture).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        store.keep("new", "b.png", "image/png", &picture).unwrap();
        // A third would exceed the budget: the oldest session's files go first, and the attach
        // succeeds rather than being refused.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let third = png(1200, 1200, [2, 2, 2]);
        store.keep("newer", "c.png", "image/png", &third).unwrap();
        assert!(
            std::fs::read_dir(store.root().join("old"))
                .map(|mut d| d.next().is_none())
                .unwrap_or(true),
            "the oldest session was pruned"
        );
        assert!(
            std::fs::read_dir(store.root().join("newer"))
                .unwrap()
                .count()
                > 0
        );
    }

    /// `#861`: a picture that cannot fit the whole budget was "made room for" by pruning every
    /// other file — live sessions included — and then refused anyway. Nothing is deleted now.
    #[test]
    fn a_picture_bigger_than_the_budget_deletes_nothing_to_make_room() {
        let dir = tempfile::tempdir().unwrap();
        let small = png(32, 32, [9, 9, 9]);
        let store = Store::new(dir.path().join("a"), 4096);
        let kept = store.keep("s1", "small.png", "image/png", &small).unwrap();
        assert!(kept.original.exists());

        let huge = png(1200, 1200, [1, 2, 3]);
        assert!(
            huge.len() as u64 > 4096,
            "the fixture has to exceed the budget"
        );
        let why = store
            .keep("s2", "huge.png", "image/png", &huge)
            .expect_err("cannot fit at any age");
        assert!(why.contains("cannot fit"), "{why}");
        assert!(
            kept.original.exists(),
            "the picture a transcript points at is still on disk"
        );
    }

    #[test]
    fn a_budget_too_small_for_one_picture_names_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let picture = png(1200, 1200, [3, 3, 3]);
        let store = Store::new(dir.path().join("a"), 1024);
        let why = store
            .keep("s1", "big.png", "image/png", &picture)
            .expect_err("over budget");
        assert!(why.contains("budget"), "{why}");
        assert!(why.contains("max_total_bytes"), "{why}");
    }

    #[test]
    fn forgetting_a_session_removes_its_pictures() {
        let (_dir, store) = store();
        let picture = png(32, 32, [0, 0, 0]);
        let kept = store.keep("s1", "a.png", "image/png", &picture).unwrap();
        store.forget("s1").unwrap();
        assert!(!kept.original.exists());
        store.forget("s1").unwrap(); // idempotent
    }

    #[test]
    fn bytes_that_are_not_a_picture_are_refused_by_their_content_not_their_name() {
        let (_dir, store) = store();
        let why = store
            .keep("s1", "notes.png", "image/png", b"plain text")
            .expect_err("not a picture");
        assert!(why.contains("not a picture"), "{why}");
    }

    /// `#1349`: a file is kept as it arrived, under the session directory, named by its digest and
    /// its own extension — no working copy, nothing decoded, nothing resized.
    #[test]
    fn a_file_is_kept_with_its_extension_and_its_bytes_intact() {
        let (_dir, store) = store();
        let kept = store
            .keep_file("s1", "Q4 report.PDF", "application/pdf", b"%PDF-1.7\n")
            .unwrap();
        assert_eq!(kept.bytes, 9);
        assert_eq!(std::fs::read(&kept.path).unwrap(), b"%PDF-1.7\n");
        assert_eq!(
            kept.path.extension(),
            Some("pdf".as_ref()),
            "{:?}",
            kept.path
        );
        assert!(
            kept.path.starts_with(store.root().join("s1")),
            "{:?}",
            kept.path
        );
        // The same name and the same bytes twice is one file: the digest is in the name, so a
        // re-sent PDF is a touch rather than a second copy.
        let again = store
            .keep_file("s1", "Q4 report.PDF", "application/pdf", b"%PDF-1.7\n")
            .unwrap();
        assert_eq!(again.path, kept.path);
    }

    /// A name with no usable extension borrows one from its type; an unknown type lands as `.bin`,
    /// because a wrong extension is worse than a dull one — a tool trusts it (`#1349`).
    #[test]
    fn a_kept_file_without_an_extension_borrows_one_from_its_type() {
        assert_eq!(file_ext("photo", "image/jpeg"), "jpg");
        assert_eq!(file_ext("clip", "video/mp4"), "mp4");
        assert_eq!(file_ext("thing", "application/octet-stream"), "bin");
        assert_eq!(file_ext("weird.toolongextension", "application/pdf"), "pdf");
        assert_eq!(file_ext("../../etc/passwd.pdf", "application/pdf"), "pdf");
    }

    /// `#1349`: the store writes a `.gitignore` holding `*`, so a project's `git status` stays clean
    /// now that the default home is `<workspace>/attachments`. Written once — a person who edits it
    /// keeps their edit.
    #[test]
    fn the_store_makes_itself_invisible_to_git() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), 1 << 20);
        store.ensure_root().unwrap();
        assert_eq!(
            std::fs::read_to_string(store.root().join(".gitignore"))
                .unwrap()
                .trim(),
            "*"
        );
        std::fs::write(store.root().join(".gitignore"), "!keep.me\n").unwrap();
        store.ensure_root().unwrap();
        assert_eq!(
            std::fs::read_to_string(store.root().join(".gitignore")).unwrap(),
            "!keep.me\n"
        );
    }

    /// `#1349`: a data URL over the cap is refused by size *before* it is decoded, and one that is
    /// not a base64 `data:` URL is refused by name rather than guessed at.
    #[test]
    fn a_data_url_over_the_cap_is_refused_before_it_is_decoded() {
        let ok = "data:application/pdf;base64,JVBERi0=".to_string();
        let (mime, bytes) = decode_data_url(&ok, 1024).unwrap();
        assert_eq!(mime, "application/pdf");
        assert_eq!(bytes, b"%PDF-");

        let big = format!(
            "data:application/pdf;base64,{}",
            "A".repeat(4 * 1024 * 1024)
        );
        let why = decode_data_url(&big, 1024).unwrap_err();
        assert!(why.contains("MB"), "{why}");

        let why = decode_data_url("/tmp/x.pdf", 1024).unwrap_err();
        assert!(why.contains("data: URL"), "{why}");
        let why = decode_data_url("data:text/plain,hello", 1024).unwrap_err();
        assert!(why.contains("base64"), "{why}");
        let why = decode_data_url("data:application/pdf;base64,", 1024).unwrap_err();
        assert!(why.contains("empty"), "{why}");
    }

    #[test]
    fn a_name_with_nothing_usable_in_it_still_lands_somewhere_sane() {
        assert_eq!(sanitise("", "png"), "picture.png");
        assert_eq!(sanitise("../../", "png"), "picture.png");
        assert_eq!(sanitise("my shot.PNG", "png"), "my-shot.png");
    }

    /// `#1984`: a path with no extension in the leaf kept the whole path instead of the leaf, so
    /// `/home/user/very/long/path/recording` landed as `home-user-very-long-path-recording` cut at
    /// 40 characters — the filename a person would look for was the part that got lost.
    #[test]
    fn a_path_with_no_extension_keeps_its_leaf_as_the_name() {
        assert_eq!(
            sanitise("/home/user/very/long/path/recording", "mp3"),
            "recording.mp3"
        );
        assert_eq!(sanitise("notes/take-one", "wav"), "take-one.wav");
    }

    /// `#2687`: a re-encode reports the mime the **bytes** carry, not the one the input had, and a
    /// second call for the same picture is served from the cache — the send path rebuilds the
    /// request every turn, and a picture re-encoded again on every turn would dissolve.
    #[cfg(unix)]
    #[test]
    fn a_re_encoded_picture_reports_its_own_mime_and_is_not_encoded_twice() {
        let dir = tempfile::tempdir().unwrap();
        // A stand-in helper that writes JPEG bytes whatever it was handed, and counts its runs.
        let jpeg = {
            let mut bytes = vec![0xFFu8, 0xD8, 0xFF, 0xE0];
            bytes.extend(std::iter::repeat_n(0u8, 40));
            bytes
        };
        let counter = dir.path().join("runs");
        let source = dir.path().join("copy-source.jpg");
        std::fs::write(&source, &jpeg).unwrap();
        let script = dir.path().join("magick");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor last; do :; done\necho x >> '{}'\ninstall -m 0644 '{}' \"$last\"\n",
                counter.display(),
                source.display()
            ),
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runs = || {
            std::fs::read_to_string(&counter)
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };

        let cache = dir.path().join("reencoded");
        let re = Reencoder::new(Some(cache.clone())).with_helper(Some(Helper::Magick(script)));
        let input = png(60, 60, [10, 200, 40]);
        let url = crate::message::data_url("image/png", &input);

        let (mime, out) = re.shrink(&url, 0).expect("the first step re-encodes");
        assert_eq!(
            mime, "image/jpeg",
            "the mime is the bytes', not the input's"
        );
        assert!(out.starts_with("data:image/jpeg;base64,"), "{out:.40}");
        assert_eq!(runs(), 1);
        // Same picture, same step: the cache answers and the helper is not run again.
        let (mime2, out2) = re
            .shrink(&url, 0)
            .expect("the cache answers the second call");
        assert_eq!(
            (mime2.as_str(), out2.as_str()),
            (mime.as_str(), out.as_str())
        );
        assert_eq!(runs(), 1, "a second request does not encode it again");
        assert!(cache.is_dir(), "the cache holds the result: {cache:?}");
    }

    /// `#2687`: with no helper there is nothing to re-encode with, and the answer is `None` — the
    /// branch a host without ImageMagick, Pillow or ffmpeg runs, where eviction stays the backstop.
    #[test]
    fn a_re_encoder_with_no_helper_answers_nothing_for_every_step() {
        let re = Reencoder::new(None).with_helper(None);
        assert!(!re.available(), "no helper, nothing to re-encode with");
        let url = crate::message::data_url("image/png", &png(20, 20, [1, 2, 3]));
        for step in 0..REENCODE_STEPS {
            assert!(re.shrink(&url, step).is_none(), "step {step}");
        }
        assert!(re.shrink(&url, REENCODE_STEPS).is_none(), "past the table");
    }

    /// A `magick` stand-in: copies a prepared picture to the output name, `0644` on purpose
    /// (`#1397`). `install -m` rather than `cp` so the mode is the test's to decide and not the
    /// umask's, and the real shrink tool's argv is `… <from> -resize WxH> -strip [quality] <to>`,
    /// so the destination is the last argument.
    #[cfg(unix)]
    fn fake_magick(dir: &Path, copy: &[u8]) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let source = dir.join("copy-source.png");
        std::fs::write(&source, copy).unwrap();
        let script = dir.join("magick");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor last; do :; done\ninstall -m 0644 '{}' \"$last\"\n",
                source.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    /// A picture a shrink will be asked for (`keep` only derives a copy above the target) and a
    /// small stand-in for the copy it produces.
    #[cfg(unix)]
    fn over_the_target() -> (Vec<u8>, Vec<u8>) {
        let big = png(1200, 1200, [200, 30, 40]);
        assert!(
            big.len() > COPY_TARGET_BYTES,
            "the fixture has to be over the target: {} bytes",
            big.len()
        );
        (big, png(96, 96, [7, 8, 9]))
    }

    /// `#1397`: the working copy is the second file out of the same budget, so it makes room for
    /// itself like the original does — the oldest other file goes, and the store stays inside
    /// `max_total_bytes` instead of going over by up to `WIRE_LIMIT_BYTES`.
    #[cfg(unix)]
    #[test]
    fn the_working_copy_is_paid_for_out_of_the_budget() {
        let (big, copy) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("attachments");
        // An older session's file, written first so it is what LRU spends, and big enough to cover
        // what the copy puts the store over by.
        // 64 KB: comfortably more than the half-copy the store is over by, so freeing it is
        // enough and the assertion is about the budget rule rather than about the exact sizes.
        let old_bytes = vec![b'x'; 64 * 1024];
        let old = Store::new(root.clone(), u64::MAX)
            .keep_file("old", "note.txt", "text/plain", &old_bytes)
            .unwrap();
        let old_len = std::fs::metadata(&old.path).unwrap().len();
        // Room for the original and the older file, and half of the copy.
        let budget = big.len() as u64 + old_len + copy.len() as u64 / 2;
        let store = Store::new(root.clone(), budget)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &copy))));
        let kept = store
            .keep("s1", "photo.png", "image/png", &big)
            .unwrap_or_else(|why| panic!("{why}"));
        assert!(
            kept.resized,
            "the copy is the second file this test is about"
        );
        assert!(
            !old.path.exists(),
            "the budget was found by pruning the oldest file"
        );
        assert!(
            store.total_bytes() <= budget,
            "the store is {} bytes against a {budget} byte budget",
            store.total_bytes()
        );
        assert!(kept.original.exists() && kept.working.exists());
    }

    /// `#1699`: `keep` pruned other sessions' files to find room for the working copy and only then
    /// asked whether the copy could fit at all. When it never could, the attach failed *and* the
    /// store had already lost what it held.
    #[cfg(unix)]
    #[test]
    fn an_attach_that_cannot_fit_deletes_nothing_to_make_room() {
        let (big, copy) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("attachments");
        // An older session's file: small enough that the original's own room is not found by
        // pruning it, and far too small to pay for the copy on its own.
        let old = Store::new(root.clone(), u64::MAX)
            .keep_file("old", "note.txt", "text/plain", &[b'x'; 16])
            .unwrap();
        let old_len = std::fs::metadata(&old.path).unwrap().len();
        // Room for the original, the older file, and half of the copy — the copy can never fit,
        // however much of the store is deleted.
        let budget = big.len() as u64 + old_len + copy.len() as u64 / 2;
        let store = Store::new(root.clone(), budget)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &copy))));
        let why = store
            .keep("s1", "photo.png", "image/png", &big)
            .expect_err("the copy cannot fit");
        assert!(why.contains("original is kept at"), "{why}");
        assert!(
            old.path.exists(),
            "another session's file was spent on an attach that could not succeed"
        );
        assert!(
            store.total_bytes() <= budget,
            "the store is {} bytes against a {budget} byte budget",
            store.total_bytes()
        );
    }

    /// `#1397`: when the budget cannot hold the copy even after everything else is pruned, the
    /// copy is refused and the **original** stays — it is the file the transcript names, and the
    /// model can still be pointed at it.
    #[cfg(unix)]
    #[test]
    fn a_copy_that_cannot_fit_leaves_the_original_alone() {
        let (big, copy) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("attachments");
        let budget = big.len() as u64 + copy.len() as u64 / 2;
        let store = Store::new(root.clone(), budget)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &copy))));
        let why = store
            .keep("s1", "photo.png", "image/png", &big)
            .expect_err("the copy cannot fit, and nothing may be pruned to force it");
        assert!(why.contains("original is kept at"), "{why}");
        assert!(
            store.total_bytes() <= budget,
            "the store is {} bytes against a {budget} byte budget",
            store.total_bytes()
        );
        let kept: Vec<_> = std::fs::read_dir(root.join("s1"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(
            kept.len(),
            1,
            "the original, and no half-installed copy: {kept:?}"
        );
        assert_eq!(std::fs::read(&kept[0]).unwrap(), big);
    }

    /// `#1397`: the copy is `0600` like the original. The helper writes it with the process umask,
    /// so it was world-readable in a store whose whole promise is "private".
    #[cfg(unix)]
    #[test]
    fn the_working_copy_is_private_like_the_original() {
        use std::os::unix::fs::PermissionsExt;
        let (big, copy) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), u64::MAX)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &copy))));
        let kept = store.keep("s1", "photo.png", "image/png", &big).unwrap();
        assert!(kept.resized);
        let mode = std::fs::metadata(&kept.working)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the copy at {}", kept.working.display());
    }

    /// `#1397`: re-attaching a picture that is already shrunk touches the copy as well as the
    /// original, so the LRU prune cannot take the working copy out from under the session that
    /// keeps showing it.
    #[cfg(unix)]
    #[test]
    fn re_attaching_ages_the_working_copy_with_the_original() {
        let (big, copy) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), u64::MAX)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &copy))));
        let kept = store.keep("s1", "photo.png", "image/png", &big).unwrap();
        // The copy a week old, so a touch is visible as a difference.
        let a_week_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7 * 86_400);
        std::fs::File::options()
            .write(true)
            .open(&kept.working)
            .unwrap()
            .set_modified(a_week_ago)
            .unwrap();
        let aged = std::fs::metadata(&kept.working)
            .unwrap()
            .modified()
            .unwrap();
        assert!(aged < std::time::SystemTime::now() - std::time::Duration::from_secs(86_400));

        let again = store.keep("s1", "photo.png", "image/png", &big).unwrap();
        assert_eq!(again.working, kept.working);
        let after = std::fs::metadata(&kept.working)
            .unwrap()
            .modified()
            .unwrap();
        assert!(
            after > aged,
            "the copy's clock moved with the re-attach: {after:?} vs {aged:?}"
        );
    }

    /// `#1546`: a copy no request can carry is refused *before* it becomes the store's working file.
    /// It used to be renamed in and measured afterwards, so the refused copy stayed on disk,
    /// counted against the budget, and the prune it had already paid for was spent for nothing.
    #[cfg(unix)]
    #[test]
    fn a_copy_over_the_wire_limit_is_not_installed() {
        let (big, _) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("attachments");
        let oversized = vec![0u8; WIRE_LIMIT_BYTES + 1024];
        let store = Store::new(root.clone(), u64::MAX)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &oversized))));
        let why = store
            .keep("s1", "photo.png", "image/png", &big)
            .expect_err("a copy that is still over the wire limit is not a copy");
        assert!(why.contains("over the"), "{why}");
        assert!(why.contains("original is kept at"), "{why}");
        let left: Vec<_> = std::fs::read_dir(root.join("s1"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(left.len(), 1, "the original, and no copy: {left:?}");
        assert_eq!(std::fs::read(&left[0]).unwrap(), big);
    }

    /// `#1546`: a copy an earlier run left behind that does not fit is not evidence that the picture
    /// was shrunk — it is the reason every later attach failed. `working.exists()` was the whole
    /// test, so the poisoned copy was trusted for ever and the helper was never asked again.
    #[cfg(unix)]
    #[test]
    fn a_working_copy_left_by_an_earlier_run_is_derived_again() {
        let (big, copy) = over_the_target();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("attachments"), u64::MAX)
            .with_helper(Some(Helper::Magick(fake_magick(dir.path(), &copy))));
        let first = store.keep("s1", "photo.png", "image/png", &big).unwrap();
        // What a run before this fix left at that name: the copy is there, and it is empty.
        std::fs::write(&first.working, b"").unwrap();
        let again = store
            .keep("s1", "photo.png", "image/png", &big)
            .unwrap_or_else(|why| panic!("the empty copy was trusted: {why}"));
        assert!(again.resized);
        assert_eq!(std::fs::read(&again.working).unwrap(), copy);
    }

    /// `#3206`: the module docs and [`shrink`] disagreed about the order a working copy is shrunk
    /// in — the header said "shrunk to [`MAX_EDGE`] and then by quality", and `shrink` steps JPEG
    /// quality down at `MAX_EDGE` first. A doc that contradicts the code it describes sends the
    /// reader to the wrong place, so this pins both halves against the same text.
    #[test]
    fn the_module_doc_and_shrink_agree_on_the_order_a_working_copy_is_shrunk_in() {
        let source = include_str!("attachments.rs");
        // What the code attempts, read off the step list as written.
        let steps_at = source
            .find("vec![(MAX_EDGE, 88)")
            .expect("`shrink` still lists its JPEG steps inline");
        let steps = &source[steps_at..];
        assert!(
            steps.starts_with("vec![(MAX_EDGE, 88), (MAX_EDGE, 78), (1536, 82), (1024, 80)]"),
            "two qualities at MAX_EDGE come before any lower edge: {steps}"
        );
        // And the module header has to describe that order, not the reverse.
        let doc = source
            .lines()
            .take_while(|line| line.starts_with("//!"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            doc.contains("quality down at [`MAX_EDGE`] first"),
            "the header states the order the code takes: {doc}"
        );
        assert!(
            !doc.contains("Shrunk to"),
            "the header must not claim resolution goes first any more: {doc}"
        );
    }
}
