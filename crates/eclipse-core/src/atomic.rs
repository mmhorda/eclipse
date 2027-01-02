//! Write a file without ever leaving it half-written.
//!
//! A truncating write is two operations on disk — the size goes to zero, then the bytes arrive —
//! and everything in between is a file a reader can open. For a settings file that means a machine
//! whose `provider.*` silently vanished because a crash, a full disk or a `kill -9` landed in the
//! gap; for `jobs.toml` it means a job list that no longer parses; for `state.json` it means the
//! next tick reading a record that is not a record (`#408`).
//!
//! The fix is the one `rename(2)` has always offered: write a sibling and rename over the target.
//! Rename is atomic on one filesystem, so a reader sees the old file or the new one and never a
//! mixture, and a process that dies mid-write leaves the old file exactly as it was.
//!
//! Two details are load-bearing:
//!
//! - **The temporary name is unique per writer**, pid *and* an in-process counter. A fixed
//!   `<path>.tmp` gives two writers one scratch file — they interleave inside it and the rename
//!   publishes whatever the mixture was. A clock is not a source of uniqueness either: cargo runs
//!   tests as threads of one process, and two calls inside one tick get the same name (the lesson
//!   `tempdir_lite` and `release.rs` both learned).
//! - **The mode is set on the temporary file, not after the rename.** A file that is created
//!   world-readable and tightened later is world-readable in between, and `0600` here is not
//!   decoration: this writer carries `config.toml`, `.env`, `MEMORY.md`, `jobs.toml` and the cron
//!   state.
//!
//! `#2419`: a symlinked target is written **through**, not replaced. `rename(2)` does not follow
//! the destination's final symlink component, so writing the scratch file beside the *link* and
//! renaming over it used to destroy the link and leave the real file stale — the old truncating
//! write followed the link, so this is the behaviour it kept. The chain is resolved first
//! (`resolve_symlinks`) and both the scratch file and the rename live beside the resolved file,
//! which is also what keeps the rename atomic when the link points into another directory (a
//! rename across filesystems cannot be atomic; it fails instead, and the link is left alone).
//!
//! `sync_all` before the rename is what makes the promise survive a power cut rather than only a
//! killed process, and the **directory** is synced after it (`#1429`): the file's data being on
//! disk says nothing about the rename that publishes it, because a directory entry is metadata and
//! reaches the disk on its own schedule. Without that second sync a `config.toml` written a
//! millisecond before the power went could come back as the old one, or as nothing at all when it
//! was created. Both syncs are the slow part, which is why they are here and not in a loop
//! somewhere.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Distinguishes two writers in one process; the pid distinguishes processes.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The sibling to write before renaming over `path`.
///
/// The name keeps the original file name as a prefix (`config.toml.4711-3.tmp`) so a leftover is
/// recognisable as ours and sits in the same directory — `rename` is only atomic within one
/// filesystem, and a temp directory elsewhere can be another one.
fn scratch(path: &Path, pid: u32, seq: u64) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{pid}-{seq}.tmp"));
    path.with_file_name(name)
}

/// The path `write_file_atomically` should actually write, following any symlink chain at `path`.
///
/// `rename(2)` replaces the destination's final symlink component rather than following it, so a
/// `~/.eclipse/config.toml` symlinked into a stow tree lost the link and left the real file stale
/// (`#2419`). Resolving the chain first keeps the old truncating write's behaviour: the link
/// survives and the file it names is the one updated. A relative link target is resolved against
/// the link's own directory, as the kernel does. A cycle, an over-long chain or an unreadable link
/// leaves the path as given (the rename then fails or overwrites the link as before — never a
/// silent wrong file).
fn resolve_symlinks(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    for _ in 0..32 {
        match std::fs::symlink_metadata(&current) {
            Ok(md) if md.file_type().is_symlink() => {
                let Ok(target) = std::fs::read_link(&current) else {
                    return path.to_path_buf();
                };
                current = if target.is_absolute() {
                    target
                } else {
                    current
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .join(target)
                };
            }
            // Nothing there yet, or a plain file: this is where the rename belongs.
            _ => return current,
        }
    }
    path.to_path_buf()
}

/// Write `text` to `path` atomically, `0600`.
///
/// Kept infallible about the temporary file: a failure removes the scratch file and returns the
/// error, leaving the target untouched. That "leaves the target untouched" half is the whole point
/// and is asserted in the tests.
pub fn write_file_atomically(path: &Path, text: &str) -> std::io::Result<()> {
    write_file_atomically_with(path, text, &sync_dir)
}

/// [`write_file_atomically`] with the directory sync passed in, so a test can see that the rename
/// was followed by one (`#1429`).
fn write_file_atomically_with<F>(path: &Path, text: &str, sync: &F) -> std::io::Result<()>
where
    F: Fn(&Path) -> std::io::Result<()>,
{
    // `#2419`: write through a symlink instead of over it.
    let path = &resolve_symlinks(path);
    // `#3144`: a bare relative filename (`Path::new("config.toml")`) has `parent() == Some("")`,
    // and `create_dir_all("")` fails with `NotFound`. Skip empty parents just like `sync_dir` below.
    if let Some(parent) = parent_to_create(path) {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = scratch(
        path,
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed),
    );
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        // A rename that lands before the bytes reach the disk publishes an empty file after a
        // power cut: the metadata moved, the data did not.
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // `#1429`: the rename publishes the *name*, and a name lives in the directory. `sync_all` on
    // the file made its contents durable; only a sync of the directory makes the entry that points
    // at it durable, so this is the half a power cut takes away. A relative path with no parent
    // is the current directory, which is what `rename` wrote into.
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    sync(parent)
}

fn parent_to_create(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

/// Make a directory's entries durable.
///
/// A filesystem that refuses to open a directory for `fsync` (`EINVAL`, `EOPNOTSUPP`) is one where
/// this cannot be asked for at all — NFS and some FUSE mounts — and refusing the write there would
/// break every caller for a promise the medium never made. Every other error is reported: the file
/// is already in place, but the caller is about to be told the write succeeded, and it did not.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(not(unix))]
    {
        let _ = dir;
        return Ok(());
    }
    #[cfg(unix)]
    match std::fs::File::open(dir).and_then(|dir| dir.sync_all()) {
        Ok(()) => Ok(()),
        Err(e)
            if e.raw_os_error()
                .is_some_and(|code| code == libc::EINVAL || code == libc::EOPNOTSUPP) =>
        {
            Ok(())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_leaves_no_scratch_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_file_atomically(&path, "a = 1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a = 1\n");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["config.toml"], "the temporary file is gone");
    }

    #[test]
    fn every_writer_gets_its_own_scratch_name() {
        let path = Path::new("/tmp/x/config.toml");
        let (a, b) = (scratch(path, 7, 1), scratch(path, 7, 2));
        assert_ne!(a, b, "a counter, because two writers share one process");
        assert_ne!(scratch(path, 7, 1), scratch(path, 8, 1), "and a pid");
        assert_eq!(a.parent(), path.parent(), "same directory, so rename works");
        assert_eq!(
            a.file_name().unwrap().to_string_lossy(),
            "config.toml.7-1.tmp"
        );
    }

    /// The property the issue is about, driven rather than argued: a reader that opens the file in
    /// a tight loop must never see it empty or half-written. With `File::create` + `write_all` this
    /// fails within a few hundred iterations; with write-and-rename it cannot.
    #[test]
    fn a_reader_never_sees_a_half_written_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let big_a = "a".repeat(200_000);
        let big_b = "b".repeat(200_000);
        write_file_atomically(&path, &big_a).unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let expect = big_a.len();
        let reader = {
            let path = path.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut seen = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    assert_eq!(
                        text.len(),
                        expect,
                        "a reader saw a {}-byte file, not the {expect} bytes written",
                        text.len()
                    );
                    seen += 1;
                }
                seen
            })
        };
        for i in 0..200 {
            write_file_atomically(&path, if i % 2 == 0 { &big_b } else { &big_a }).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let seen = reader.join().unwrap();
        assert!(seen > 0, "the reader ran at least once");
    }

    /// A write that cannot be renamed into place leaves the old file alone — the reason the
    /// temporary file exists. `rename` over a non-empty directory fails on every Unix.
    #[test]
    fn a_failed_write_leaves_the_old_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("jobs.toml");
        write_file_atomically(&path, "kept\n").unwrap();
        // Make the destination impossible without touching the file itself: a directory named like
        // the target cannot be replaced by a rename.
        let blocked = dir.path().join("blocked.toml");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::write(blocked.join("inner"), "x").unwrap();
        assert!(write_file_atomically(&blocked, "new\n").is_err());
        assert_eq!(
            std::fs::read_dir(&blocked).unwrap().count(),
            1,
            "the directory that was there is still there"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "kept\n",
            "and an unrelated file is untouched"
        );
    }

    /// `#1429`: the rename publishes the *name*, and a name lives in the directory — so the write
    /// is only durable once the directory itself has been synced. `file.sync_all()` runs before the
    /// rename and says nothing about it, which is how a `config.toml` written a millisecond before
    /// a power cut came back as the old one.
    #[test]
    fn the_rename_is_followed_by_a_sync_of_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let synced: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
        write_file_atomically_with(&path, "a = 1\n", &|synced_dir: &Path| {
            // The directory sync has to come *after* the rename: the entry it makes durable is the
            // one the rename just created.
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "a = 1\n",
                "the file is already in place when its directory is synced"
            );
            synced.lock().unwrap().push(synced_dir.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            synced.lock().unwrap().as_slice(),
            [dir.path()],
            "the parent directory of the file that was written"
        );
    }

    /// The real sync asks the platform and reports what it gets: on a directory this build can
    /// open, it succeeds (`EINVAL`/`EOPNOTSUPP` are the filesystems that cannot answer at all, and
    /// they are tolerated rather than treated as a failed write).
    /// `#2419`: a symlinked target is written through, not replaced. `rename(2)` does not follow the
    /// destination's final symlink component, so the link used to be destroyed and the real file
    /// left stale — the old truncating write followed the link, and this is the behaviour it kept.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_target_is_written_through_and_the_link_survives() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real-config.toml");
        std::fs::write(&target, "provider = 'old'\n").unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_file_atomically(&link, "provider = 'new'\n").unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link is still a link"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            target,
            "and it still points where it did"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "provider = 'new'\n",
            "the file the link names is the one that was written"
        );
        // No scratch file in either directory.
        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers.len(), 2, "target + link only: {leftovers:?}");
    }

    /// The same through a relative link and a two-hop chain, and a link whose target does not exist
    /// yet (the rename creates the real file, the link stays).
    #[cfg(unix)]
    #[test]
    fn a_relative_and_a_chained_link_are_followed_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let mid = dir.path().join("mid.toml");
        let real = dir.path().join("real.toml");
        std::os::unix::fs::symlink("real.toml", &mid).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&mid, &link).unwrap();
        assert_eq!(
            resolve_symlinks(&link),
            real,
            "the chain ends at the real file"
        );

        write_file_atomically(&link, "a = 1\n").unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(&mid)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "a = 1\n");

        // A self-referential link has no end: leave the path alone rather than loop forever.
        let loop_link = dir.path().join("loop.toml");
        std::os::unix::fs::symlink(&loop_link, &loop_link).unwrap();
        assert_eq!(resolve_symlinks(&loop_link), loop_link);
    }

    #[test]
    fn syncing_a_directory_succeeds_or_says_why() {
        let dir = tempfile::tempdir().unwrap();
        match sync_dir(dir.path()) {
            Ok(()) => {}
            Err(e) => assert!(
                matches!(
                    e.raw_os_error(),
                    Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
                ),
                "an unexpected error syncing {}/: {e}",
                dir.path().display()
            ),
        }
    }

    #[test]
    fn bare_relative_filename_has_no_parent_directory_to_create() {
        assert_eq!(parent_to_create(Path::new("config.toml")), None);
        assert_eq!(
            parent_to_create(Path::new("sub/config.toml")),
            Some(Path::new("sub"))
        );
    }
}
