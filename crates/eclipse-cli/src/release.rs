//! The `release` channel of `eclipse upgrade`: fetch a tag's tarball, prove it, swap it in.
//!
//! What makes this safe is not where the bytes came from, it is three checks in order. The
//! SHA256 must equal the one the same release published; the tarball must unpack to exactly the
//! three binaries; and the unpacked `eclipse --version` must name the tag that was just
//! downloaded. A mirror that lies about a version has to also publish a matching checksum *and*
//! ship a binary that reports that version — at which point it is a fork, not an accident.
//!
//! Nothing is replaced until all three pass. The old binaries are kept beside the new ones as
//! `<name>.old` (renaming one back is the rollback), the swap is a rename over a staged copy so
//! there is no moment with no binary, and the marker is rewritten last.
//!
//! A swap is three renames over three binaries, so it is *not* atomic across them: a failure on the
//! second leaves `eclipse` new and `eclipse-web` old. That is why the swap puts the binaries it has
//! already replaced back before it returns — and why a rollback that itself fails names the binary
//! still carrying the new one rather than pretending the install is whole.
//!
//! The marker is the commit point, so it is written last and the swap waits for it: a record that
//! cannot be written takes the new binaries back with it. Three new binaries beside a marker naming
//! the old version is the one state `upgrade` cannot leave on its own — it reads the marker, says
//! "already up to date", and never offers that release again (`#599`).
//!
//! The network is asked from one short-lived runtime on its own thread. `eclipse upgrade` is a
//! batch command that starts no other work, and this keeps [`run`] — and every test of it —
//! synchronous.

use crate::upgrade::{no_run_in_progress, Cmd, Opts, Runner, Setup, Term, Verdict};
use anyhow::{anyhow, bail, Context, Result};
use eclipse_core::config::UpdateConfig;
use eclipse_core::http;
use eclipse_core::update::{self, Channel, InstallMarker, Release, Version};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Two static binaries do not approach this. A download that answers with more is not a release.
const MAX_TARBALL_BYTES: u64 = 128 * 1024 * 1024;

/// `SHA256SUMS` is a handful of lines.
const MAX_SUMS_BYTES: u64 = 64 * 1024;

/// One asset over a slow link, not a notice.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

const BINARIES: [&str; 3] = ["eclipse", "eclipse-web", "eclipse-gateway"];

/// Run `eclipse upgrade` for an install that came from a release tarball.
pub fn run(
    opts: &Opts,
    setup: &Setup,
    marker: &InstallMarker,
    runner: &dyn Runner,
    term: &mut Term,
) -> Result<Verdict> {
    let bin_dir = marker.prefix.join("bin");
    let binary = bin_dir.join("eclipse");
    if !binary.is_file() {
        bail!(
            "{} says eclipse was installed under {}, but {} does not exist. Nothing was \
             changed, and nothing will be installed anywhere new: if the install was moved or \
             removed, install from the release tarball again to record it",
            setup.marker.display(),
            marker.prefix.display(),
            binary.display()
        );
    }
    if !opts.check {
        // `#2050`: the same dispatch the source channel makes. A `/upgrade` runs inside the
        // gateway's detached unit, where a refusal reaches nobody, so it asks for a wait; a person
        // at a prompt asked for none and is told to try again later.
        wait_or_refuse(opts, setup, term)?;
    }
    let Some(installed) = marker.version.as_deref().and_then(Version::parse) else {
        bail!(
            "{} does not say which version is installed, so there is nothing to compare a newer \
             tag with. Re-run install.sh from the tarball you installed (that is what records \
             it); nothing was changed",
            setup.marker.display()
        );
    };

    let asked = setup
        .update
        .releases
        .as_deref()
        .unwrap_or(update::DEFAULT_RELEASES_URL);
    let latest = fetch(asked, &setup.update).map_err(|e| {
        anyhow!("could not ask {asked} for the newest release: {e}. Nothing was changed")
    })?;

    if latest.version <= installed {
        writeln!(
            term.out,
            "{} {installed} on the {} release",
            term.style.green("already up to date:"),
            latest.tag
        )?;
        // Same reason as the source channel: nothing to install does not mean nothing to do. A
        // machine that took its binaries from `install.sh --upgrade` has the new build and the old
        // file, and `eclipse upgrade` is what a person runs to catch up. `--check` writes nothing —
        // and neither does `--dry-run`, which returned from its own branch further down before this
        // one existed and must not have a migration run behind its back (`#601`).
        if !opts.check && !opts.dry_run {
            crate::upgrade::migrate_config(term, &marker.prefix)?;
            // `#602`: the release channel never rewrote the manual, so an install that only ever
            // upgraded from tarballs kept the page the tarball shipped with.
            crate::upgrade::refresh_manual(term, &marker.prefix)?;
            let version = marker.version.clone().unwrap_or_default();
            let sessions = setup
                .session_dirs
                .first()
                .map(std::path::PathBuf::as_path)
                .unwrap_or_else(|| std::path::Path::new(""));
            crate::upgrade::doctor_after_upgrade(term, &marker.prefix, &version, sessions)?;
        }
        return Ok(Verdict::Current);
    }

    writeln!(
        term.out,
        "{installed} installed; {} is the newest release",
        latest.tag
    )?;
    if opts.check {
        return Ok(Verdict::Behind);
    }
    if opts.dry_run {
        writeln!(term.out, "dry run: nothing below is fetched or run.")?;
        writeln!(term.out, "  GET {}", latest.tarball_url)?;
        writeln!(term.out, "  GET {}", latest.sums_url)?;
        writeln!(
            term.out,
            "  sha256sum {} (must equal the digest in SHA256SUMS)",
            latest.tarball_name
        )?;
        writeln!(
            term.out,
            "  tar -xzf {} (must hold eclipse, eclipse-web and eclipse-gateway)",
            latest.tarball_name
        )?;
        writeln!(
            term.out,
            "  <unpacked>/eclipse --version (must say `eclipse {}`)",
            latest.version
        )?;
        for name in BINARIES {
            writeln!(
                term.out,
                "  install <unpacked>/{name} -> {} (the old one kept as {name}.old)",
                bin_dir.join(name).display()
            )?;
        }
        // The plan names the restart too: the binaries on disk are not the ones a running
        // gateway is executing, which is the whole reason an upgrade needs a second half.
        if !opts.no_restart && crate::gateway_cli::installed_unit().is_some() {
            writeln!(
                term.out,
                "  systemctl --user restart {} (it is serving the old build until it does)",
                crate::gateway_cli::SERVICE_NAME
            )?;
        }
        writeln!(
            term.out,
            "Config and sessions are not touched: an upgrade replaces the binaries and the install record."
        )?;
        return Ok(Verdict::Planned);
    }

    // A major version is the one case where "newer" is not the same as "the one you want". Ask,
    // and refuse rather than assume when there is no one to ask.
    if latest.version.major != installed.major {
        major_gate(term, installed, &latest)?;
    }

    let state = setup
        .marker
        .parent()
        .context("the install record has no directory")?;
    // The pid alone is not unique enough: every test in one process shares it, and two runs
    // that picked the same directory would delete each other's downloads mid-flight.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let work = state.join(format!("upgrade-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&work).with_context(|| format!("creating {}", work.display()))?;

    let done = perform(runner, &latest, &bin_dir, &work, setup, marker, term, opts);
    // The binaries are new; a process that is already running is not. Do the restart here rather
    // than printing a reminder: this is the reason the upgrade was asked for.
    if matches!(done, Ok(Verdict::Upgraded)) {
        // `#2409`: migrate before the restart so the gateway comes up on the new config shape and
        // the back line can name the move.
        let from_shape =
            eclipse_core::maintenance::config_shape(&eclipse_core::config::process_env)
                .unwrap_or(0);
        let turns: usize = setup
            .session_dirs
            .iter()
            .map(|d| eclipse_core::session::held_locks(d).len())
            .sum();
        let _moved = crate::upgrade::migrate_config(term, &marker.prefix)?;
        let to_shape = eclipse_core::maintenance::config_shape(&eclipse_core::config::process_env)
            .unwrap_or(0);
        let facts = eclipse_core::maintenance::Facts {
            from: marker.version.clone().unwrap_or_default(),
            from_shape,
            to_shape,
            turns,
            started: eclipse_core::maintenance::now(),
        };
        // A restart that cannot be run says so and stops nothing: the binaries are in place and
        // the marker is written, so `?` here reported a failed upgrade for a completed one and
        // skipped the migration behind it, leaving the config a shape behind while the next run
        // said "up to date" (`#404`).
        if let Err(e) = crate::upgrade::after_the_binaries(term, runner, opts, &facts) {
            writeln!(
                term.out,
                "{}",
                term.style.dim(&format!(
                    "the gateway was not restarted ({e}); `eclipse gateway restart` when you are ready"
                ))
            )?;
        }
        // `#602`: the release channel never rewrote the manual, so an install that only ever
        // upgraded from tarballs kept the page the tarball shipped with.
        crate::upgrade::refresh_manual(term, &marker.prefix)?;
        // `#2715`: and whether the install the swap produced is healthy. `doctor` answers, and a
        // finding is a notice, never a failed upgrade.
        //
        // `#2827`: `marker.version` is the pre-upgrade version — `write_marker` below is what sets
        // it to `latest.version`. The notice is filed under `upgrade:<version>:doctor` with that
        // version in its sentence, so it named the release we just left and deduped against any
        // earlier notice for it. `latest.version` is the one that was installed.
        let version = latest.version.to_string();
        let sessions = setup
            .session_dirs
            .first()
            .map(std::path::PathBuf::as_path)
            .unwrap_or_else(|| std::path::Path::new(""));
        crate::upgrade::doctor_after_upgrade(term, &marker.prefix, &version, sessions)?;
    }
    // The unpacked tree is scaffolding either way; the tarball is the only trace worth keeping,
    // and it is not worth keeping.
    let _ = std::fs::remove_dir_all(&work);
    done
}

/// The session guard, waiting or refusing as the caller asked (`#1612`, and `#2050` for this
/// channel): the same two calls `upgrade::run` makes, kept here as one so the release channel
/// cannot drift back to the refusing half alone.
fn wait_or_refuse(opts: &Opts, setup: &Setup, term: &mut Term) -> Result<()> {
    match opts.wait_for_idle {
        0 => no_run_in_progress(setup),
        secs => crate::upgrade::wait_for_idle(setup, secs, term),
    }
}

/// Everything that touches the disk, so the temp tree is removed on both outcomes.
#[allow(clippy::too_many_arguments)]
fn perform(
    runner: &dyn Runner,
    latest: &Release,
    bin_dir: &Path,
    work: &Path,
    setup: &Setup,
    marker: &InstallMarker,
    term: &mut Term,
    opts: &Opts,
) -> Result<Verdict> {
    writeln!(term.out, "downloading {} ...", latest.tarball_name)?;
    term.out.flush()?;
    let (tarball, sums) = download(latest, work)?;

    let expected = expected_digest(&sums, &latest.tarball_name)?;
    let actual = sha256_of(runner, &tarball)?;
    if actual != expected {
        bail!(
            "the downloaded {} has SHA256 {actual}, and {} says it should be {expected}. The \
             download is corrupt or not what the release published; it was not installed, \
             nothing was replaced, and the download was discarded",
            latest.tarball_name,
            update::SUMS_NAME
        );
    }

    let unpacked = unpack(runner, &tarball, work)?;
    the_binary_says_its_version(runner, latest, &unpacked)?;
    // Beside the binaries' `.old` copies, so the rollback recipe restores the versions *and* the
    // record that says which version this is. Renaming a binary back while the marker keeps the new
    // version produced an install that `upgrade` reported as "already up to date" for ever.
    let kept_marker = keep_the_marker(setup)?;
    // Re-check here, not only before the fetch: a session started during the download must not
    // have its binary replaced out from under it. The same wait-or-refuse dispatch as above, so a
    // run that began during the download is waited for when that is what was asked (`#2050`).
    wait_or_refuse(opts, setup, term)?;
    // `#3018`: that check is a snapshot, and this channel had the same window the source one did —
    // a run starting a moment after it was not stopped and its binary was replaced underneath it.
    // The swap lock is held across the swap and `upgrade_in_progress` is what a run about to start
    // asks, so neither side can slip through the other's check.
    let _swap_locks = crate::upgrade::take_swap_locks(setup)?;
    let swapped = swap(bin_dir, &unpacked)?;
    // The marker is the commit point, so a record that cannot be written takes the binaries back
    // with it: new binaries beside a marker naming the old version is the install `upgrade` calls
    // up to date for ever, and it is the one failure the next run cannot see (`#599`).
    if let Err(e) = write_marker(setup, marker, latest) {
        return Err(roll_back(bin_dir, &swapped, e));
    }
    // Add-only, and after the marker: a release that ships a skill reaches an existing install the
    // same way it reaches a fresh one. Before this, the tarball carried `skills/<name>/` and the
    // upgrade copied only binaries, so the skill arrived at fresh installs and nowhere else (#1237).
    match add_new_skills(&unpacked.join("skills"), &marker.prefix.join("skills")) {
        Ok(added) if !added.is_empty() => {
            writeln!(
                term.out,
                "{} {}",
                term.style.green("skills added:"),
                added.join(", ")
            )?;
        }
        Ok(_) => {}
        // A skill that cannot be copied does not make the upgrade a failure: the binaries are in.
        // Saying so beats a silent half-upgrade.
        Err(e) => writeln!(term.out, "{} {e:#}", term.style.yellow("skills not added:"))?,
    }

    writeln!(
        term.out,
        "{} {} \u{2192} {} ({}).",
        term.style.green("upgraded:"),
        marker.version.as_deref().unwrap_or("?"),
        latest.version,
        latest.tag
    )?;
    // The binaries are new; a process that is already running is not. The restart belongs to this
    // half of the upgrade, not to a reminder printed at the end of it.
    // (It is called by the caller once `perform` has returned `Upgraded`.)
    // Both halves of a rollback, in one place: the binaries carry their `.old` beside them and the
    // record is kept as `install.json.old`. Restoring only the binaries left the marker naming the
    // new version, and the next `upgrade` called that install up to date.
    writeln!(
        term.out,
        "{} rename each {}/<name>.old back over <name>, then restore {} from {} — without the \
         record the next upgrade thinks it is already on {}.",
        term.style.dim("to roll back:"),
        bin_dir.display(),
        setup.marker.display(),
        kept_marker.display(),
        latest.version
    )?;
    Ok(Verdict::Upgraded)
}

/// Add-only: a skill the tarball ships that `to` does not already have is copied in, and one that is
/// there is the user's and is left exactly as it is. `install.sh` already merges them, so the two
/// paths now agree, and a release that adds a skill (the documented way to ship conditional
/// behaviour) reaches every install rather than only a fresh one (`#1237`).
fn add_new_skills(from: &Path, to: &Path) -> Result<Vec<String>> {
    if !from.is_dir() {
        return Ok(Vec::new());
    }
    let mut added = Vec::new();
    for entry in std::fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let entry = entry?;
        let source = entry.path();
        if !source.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let dest = to.join(&name);
        if dest.exists() {
            continue;
        }
        // `#1298`: a copy that died half-way used to leave `dest` behind, and the check above then
        // skipped the skill forever. Copy beside it and rename only when the tree is whole: an
        // interrupted copy leaves a temporary sibling, which the next run replaces.
        std::fs::create_dir_all(to)?;
        let temp = to.join(format!(
            ".{}.incoming-{}",
            name.to_string_lossy(),
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temp);
        let copied = copy_tree(&source, &temp)
            .and_then(|()| std::fs::rename(&temp, &dest).map_err(anyhow::Error::from));
        if let Err(e) = copied {
            let _ = std::fs::remove_dir_all(&temp);
            return Err(e).with_context(|| format!("copying {}", source.display()));
        }
        added.push(name.to_string_lossy().to_string());
    }
    Ok(added)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        let dest = to.join(entry.file_name());
        if source.is_dir() {
            copy_tree(&source, &dest)?;
        } else {
            std::fs::copy(&source, &dest)?;
        }
    }
    Ok(())
}

/// Ask the releases question. The runtime is short-lived and lives on its own thread so this
/// module stays synchronous inside an `async fn main` that has its own runtime.
fn fetch(asked: &str, cfg: &UpdateConfig) -> std::result::Result<Release, String> {
    let cfg = cfg.clone();
    let result = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(update::fetch_release(&cfg))
            })
            .join()
    });
    match result {
        Ok(r) => r,
        Err(_) => Err(format!("the request to {asked} could not be run")),
    }
}

/// Fetch the tarball and its digests into `work`. Both, or neither is used: a tarball with no
/// `SHA256SUMS` cannot be checked and is not installed.
fn download(latest: &Release, work: &Path) -> Result<(PathBuf, PathBuf)> {
    // `#1061`, defence in depth beside `parse_release`'s refusal: the join is where the escape
    // happens, and `http::download` creates and truncates whatever the join names before the
    // digest is checked. A name that is not one plain file name never reaches it.
    if !update::is_one_file_name(&latest.tarball_name) {
        bail!(
            "could not download {:?}: it is not one file name. Nothing was replaced",
            latest.tarball_name
        );
    }
    let tarball = work.join(&latest.tarball_name);
    let sums = work.join(update::SUMS_NAME);
    let (want_tar, want_sums) = (tarball.clone(), sums.clone());
    let (tar_url, sums_url) = (latest.tarball_url.clone(), latest.sums_url.clone());
    let result = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                rt.block_on(async move {
                    http::download(&tar_url, DOWNLOAD_TIMEOUT, MAX_TARBALL_BYTES, &want_tar)
                        .await?;
                    http::download(&sums_url, DOWNLOAD_TIMEOUT, MAX_SUMS_BYTES, &want_sums).await?;
                    Ok::<(), String>(())
                })
            })
            .join()
    });
    match result {
        Ok(Ok(())) => Ok((tarball, sums)),
        Ok(Err(e)) => {
            let _ = std::fs::remove_file(&tarball);
            let _ = std::fs::remove_file(&sums);
            bail!(
                "could not download {}: {e}. Nothing was replaced",
                latest.tarball_name
            )
        }
        Err(_) => {
            let _ = std::fs::remove_file(&tarball);
            let _ = std::fs::remove_file(&sums);
            bail!(
                "could not download {}: the download could not be run. Nothing was replaced",
                latest.tarball_name
            )
        }
    }
}

/// The digest `SHA256SUMS` gives for `name`. Anything unparsable is a refusal, never a skip:
/// a checksum file this cannot read is the same as no checksum file.
fn expected_digest(sums: &Path, name: &str) -> Result<String> {
    let text =
        std::fs::read_to_string(sums).with_context(|| format!("reading {}", sums.display()))?;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(digest), Some(file)) = (parts.next(), parts.next()) else {
            continue;
        };
        // `sha256sum` writes "hex  name"; some tools mark binary mode with "hex *name".
        if file.trim_start_matches('*') != name {
            continue;
        }
        if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(digest.to_ascii_lowercase());
        }
    }
    bail!(
        "{} names no SHA256 for {name}, so the download cannot be checked. Nothing was \
         replaced",
        sums.display()
    )
}

/// `sha256sum`. In-process digest code would be one more thing to get wrong; coreutils has been
/// right for decades, and a missing one is a sentence rather than a silent skip.
fn sha256_of(runner: &dyn Runner, path: &Path) -> Result<String> {
    let cmd = Cmd {
        program: "sha256sum".into(),
        args: vec![path.display().to_string()],
        dir: None,
        stream: false,
        no_prompt: false,
    };
    let out = runner.run(&cmd).map_err(|e| {
        anyhow!(
            "could not run `{}`: {e}. An upgrade of a release install needs sha256sum \
             (coreutils) to verify the download",
            cmd.display()
        )
    })?;
    if !out.success {
        bail!("`{}` failed: {}", cmd.display(), out.stderr.trim());
    }
    let digest = out
        .stdout
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "`{}` printed something that is not a SHA256: {:?}",
            cmd.display(),
            out.stdout.trim()
        );
    }
    Ok(digest)
}

/// `tar -xzf` under `into`, then the single directory a release tarball carries.
fn unpack(runner: &dyn Runner, tarball: &Path, into: &Path) -> Result<PathBuf> {
    let cmd = Cmd {
        program: "tar".into(),
        args: vec![
            // The archive's own uid/gid and modes are not the installing user's business: a
            // release tarball built on a runner that ran as root would otherwise try to reproduce
            // that, and `tar` warns (or, as root, obeys).
            "--no-same-owner".into(),
            "--no-same-permissions".into(),
            "-xzf".into(),
            tarball.display().to_string(),
            "-C".into(),
            into.display().to_string(),
        ],
        dir: None,
        stream: false,
        no_prompt: false,
    };
    let out = runner.run(&cmd).map_err(|e| {
        anyhow!(
            "could not run `{}`: {e}. An upgrade of a release install needs tar.",
            cmd.display()
        )
    })?;
    if !out.success {
        bail!(
            "`{}` failed: {}. Nothing was replaced",
            cmd.display(),
            out.stderr.trim()
        );
    }
    let dirs: Vec<PathBuf> = std::fs::read_dir(into)
        .with_context(|| format!("reading {}", into.display()))?
        .flatten()
        .map(|e| e.path())
        // `file_type()` rather than `is_dir()`: the latter follows a symlink, and the one
        // directory this tarball carries must be a directory, not a link to somewhere else.
        .filter(|p| {
            std::fs::symlink_metadata(p)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false)
        })
        .collect();
    match dirs.as_slice() {
        [one] => Ok(one.clone()),
        _ => bail!(
            "the tarball did not unpack to one directory ({} found). Nothing was replaced",
            dirs.len()
        ),
    }
}

/// The unpacked binary has to name the version the release claims. A tarball for another
/// platform, or a truncated one, is caught here rather than after the swap.
fn the_binary_says_its_version(runner: &dyn Runner, latest: &Release, dir: &Path) -> Result<()> {
    let binary = dir.join("eclipse");
    let missing: Vec<&str> = BINARIES
        .iter()
        .copied()
        .filter(|name| !dir.join(name).is_file())
        .collect();
    if !missing.is_empty() {
        // `#412`: this used to name two of the three binaries it checks, so a tarball missing only
        // `eclipse-gateway` was described as though the other two were wrong — at the one moment
        // when nothing has been replaced and the message is all the reader has.
        bail!(
            "the tarball for {} has no {} at its top level. Nothing was replaced",
            latest.tag,
            missing.join(" or ")
        );
    }
    let cmd = Cmd {
        program: binary.display().to_string(),
        args: vec!["--version".into()],
        dir: None,
        stream: false,
        no_prompt: false,
    };
    let out = runner
        .run(&cmd)
        .map_err(|e| anyhow!("could not run `{}`: {e}", cmd.display()))?;
    let said = out.stdout.trim();
    let want = format!("eclipse {}", latest.version);
    if !out.success || said != want {
        bail!(
            "the tarball for {} unpacks to a binary that says {said:?}, not {want:?}. That is \
             not the release it claims to be; nothing was replaced",
            latest.tag
        );
    }
    Ok(())
}

/// One binary a swap replaced.
#[derive(Debug)]
struct Moved {
    name: &'static str,
    /// Whether the install had this binary before the swap. A target the swap introduced has
    /// nothing to restore, so undoing it is removing it — leaving it behind is a mixed install
    /// with an extra binary, which is the state this file exists to keep out of (`#599`).
    existed: bool,
}

/// What a swap changed, so a failure after it can undo exactly that and nothing else.
#[derive(Debug, Default)]
struct Swap {
    /// Every target the swap replaced, in the order it did so.
    moved: Vec<Moved>,
}

/// Stage every binary first, then replace them: a staging copy that fails leaves the install
/// untouched, and each replacement is a rename over the old file, so nothing ever runs without a
/// binary.
///
/// Replacing is the part that can stop half-way. `stage_and_swap` puts back what it already swapped
/// before returning an error, so the only thing left to clean here is the staging copies.
fn swap(bin_dir: &Path, from: &Path) -> Result<Swap> {
    let result = stage_and_swap(bin_dir, from);
    if result.is_err() {
        // Staging copies are junk whatever happened: either they were never renamed over anything,
        // or they were and the target holds the same bytes now. They are not the rollback.
        for name in BINARIES {
            let _ = std::fs::remove_file(bin_dir.join(format!(".{name}.new")));
        }
    }
    result
}

fn stage_and_swap(bin_dir: &Path, from: &Path) -> Result<Swap> {
    let mut staged = Vec::new();
    for name in BINARIES {
        let source = from.join(name);
        let new = bin_dir.join(format!(".{name}.new"));
        std::fs::copy(&source, &new)
            .with_context(|| format!("staging {} from {}", new.display(), source.display()))?;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))
            .with_context(|| format!("making {} executable", new.display()))?;
        staged.push((name, new));
    }
    // Every `.old` before the first rename, not one per target as it is reached. A backup that
    // cannot be kept is then a refusal while the install is still whole, instead of a swap already
    // under way with nothing to put back; and `existed` below is a fact about the install rather
    // than about a `.old` an earlier upgrade happened to leave lying there (`#599`).
    let mut plan = Vec::new();
    for (name, new) in staged {
        let target = bin_dir.join(name);
        let existed = target.is_file();
        if existed {
            let old = bin_dir.join(format!("{name}.old"));
            std::fs::copy(&target, &old).with_context(|| {
                format!(
                    "keeping {} as {}; nothing was replaced",
                    target.display(),
                    old.display()
                )
            })?;
        }
        plan.push((name, new, existed));
    }
    let mut swap = Swap::default();
    for (name, new, existed) in plan {
        let target = bin_dir.join(name);
        if let Err(e) = std::fs::rename(&new, &target) {
            return Err(roll_back(
                bin_dir,
                &swap,
                anyhow!("replacing {}: {e}", target.display()),
            ));
        }
        swap.moved.push(Moved { name, existed });
    }
    Ok(swap)
}

/// Put the install back the way the swap found it, and report the failure that caused it.
///
/// Two shapes of undo, because a swap changes two things: a target that was there is restored from
/// its `.old`, and a target the swap introduced is removed — it was not in this install before, and
/// leaving it is the mixed set this file exists to avoid. Without this a failure on the third
/// binary left `eclipse` and `eclipse-web` new and `eclipse-gateway` old — a set that cannot be
/// upgraded out of, because the marker still named the old version. A restore that fails is named:
/// an install that is genuinely mixed must say which binary it is, not return a clean-looking error.
fn roll_back(bin_dir: &Path, swapped: &Swap, cause: anyhow::Error) -> anyhow::Error {
    let mut stuck = Vec::new();
    for moved in swapped.moved.iter().rev() {
        let target = bin_dir.join(moved.name);
        if !moved.existed {
            if let Err(e) = std::fs::remove_file(&target) {
                stuck.push(format!("{} ({e})", moved.name));
            }
            continue;
        }
        let old = bin_dir.join(format!("{}.old", moved.name));
        if !old.is_file() {
            // It was there, and the copy that would put it back is not: say so rather than skip it
            // and report the install whole.
            stuck.push(format!("{} ({} is missing)", moved.name, old.display()));
            continue;
        }
        if let Err(e) = std::fs::rename(&old, &target) {
            stuck.push(format!("{} ({e})", moved.name));
        }
    }
    if stuck.is_empty() {
        cause.context("the swap was undone; the install still runs what it ran before")
    } else {
        cause.context(format!(
            "the swap could not be undone for {}: that binary is the new one and this install is \
             mixed — reinstall from a tarball by hand",
            stuck.join(", ")
        ))
    }
}

/// Rewrite the install record, atomically and last: an upgrade that crashed before this would
/// still be reported as the version it replaced.
/// Keep the current install record as `install.json.old` before it is rewritten.
///
/// The binaries' rollback keeps `<name>.old` beside each target, and this is the same idea for the
/// marker: renaming a binary back without it leaves an install whose record names the version it no
/// longer runs, and `upgrade` refuses to offer that version again.
fn keep_the_marker(setup: &Setup) -> Result<PathBuf> {
    let kept = setup.marker.with_extension("json.old");
    std::fs::copy(&setup.marker, &kept).with_context(|| {
        format!(
            "keeping {} as {}; nothing was replaced",
            setup.marker.display(),
            kept.display()
        )
    })?;
    Ok(kept)
}

fn write_marker(setup: &Setup, old: &InstallMarker, latest: &Release) -> Result<()> {
    let marker = InstallMarker {
        channel: Channel::Release,
        prefix: old.prefix.clone(),
        workspace: None,
        commit: None,
        installed_at: update::rfc3339_utc(eclipse_core::session::now_ms()),
        build: old.build.clone(),
        version: Some(latest.version.to_string()),
    };
    let text =
        serde_json::to_string_pretty(&marker).context("writing the install record as JSON")? + "\n";
    let tmp = setup
        .marker
        .with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)
        .inspect_err(|_| {
            // A record that never became the marker is not one: leaving a truncated
            // `install.json.<pid>.tmp` beside it invites the next reader to take a half-written
            // file for the install.
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &setup.marker)
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
        .with_context(|| format!("replacing {}", setup.marker.display()))?;
    Ok(())
}

/// A major jump says what it is and asks; refused rather than assumed when nobody can answer.
fn major_gate(term: &mut Term, installed: Version, latest: &Release) -> Result<()> {
    writeln!(
        term.out,
        "{} {installed} to {} crosses a major version, and a major release may change \
         behaviour or configuration. Nothing has been replaced yet.",
        term.style.yellow("major version:"),
        latest.version
    )?;
    match &latest.page {
        Some(page) => writeln!(term.out, "  what changed: {page}")?,
        None => writeln!(term.out, "  the release is {}", latest.tag)?,
    }
    term.out.flush()?;
    if !std::io::stdin().is_terminal() {
        bail!(
            "{} crosses a major version and this run has no terminal to ask in. Run `eclipse \
             upgrade` from an interactive shell to confirm it. Nothing was changed",
            latest.tag
        );
    }
    let ok = crate::setup::confirm(
        &format!("Upgrade to {} across a major version?", latest.tag),
        false,
    )?
    .unwrap_or(false);
    if !ok {
        bail!("nothing was changed: {} was not confirmed", latest.tag);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upgrade_adds_the_skills_it_does_not_have_and_leaves_the_rest_alone() {
        let work = std::env::temp_dir().join(format!("eclipse-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        let (from, to) = (work.join("tarball/skills"), work.join("prefix/skills"));
        std::fs::create_dir_all(from.join("verify-recipe")).unwrap();
        std::fs::write(from.join("verify-recipe/SKILL.md"), "shipped").unwrap();
        std::fs::create_dir_all(from.join("mine")).unwrap();
        std::fs::write(from.join("mine/SKILL.md"), "from the tarball").unwrap();
        // This one the user already has, and edited: the upgrade must not touch it.
        std::fs::create_dir_all(to.join("mine")).unwrap();
        std::fs::write(to.join("mine/SKILL.md"), "edited by hand").unwrap();

        let added = add_new_skills(&from, &to).unwrap();
        assert_eq!(added, vec!["verify-recipe".to_string()]);
        assert_eq!(
            std::fs::read_to_string(to.join("verify-recipe/SKILL.md")).unwrap(),
            "shipped"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("mine/SKILL.md")).unwrap(),
            "edited by hand",
            "an existing skill is the user's, not the tarball's"
        );
        assert!(
            add_new_skills(&from, &to).unwrap().is_empty(),
            "a second upgrade has nothing to add"
        );
    }
    use crate::ui::Style;
    use crate::upgrade::SystemRunner;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    fn chmod_x(path: &Path) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A failed marker write must not leave a half-written `install.json.<pid>.tmp` beside the
    /// real marker: the cleanup used to cover only a failed rename, and `fs::write` can leave a
    /// partial file when the disk is full or the quota is hit.
    #[test]
    fn a_failed_marker_write_leaves_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("install.json");
        let tmp = marker.with_extension(format!("json.{}.tmp", std::process::id()));
        // Pre-create the tmp with the partial content a failed write would leave, then make it
        // unwritable so the write fails deterministically, like a full disk.
        std::fs::write(&tmp, "{\"partial\"").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444)).unwrap();
        let setup = Setup {
            marker: marker.clone(),
            session_dirs: Vec::new(),
            update: UpdateConfig::default(),
        };
        let old = InstallMarker {
            channel: Channel::Release,
            prefix: dir.path().to_path_buf(),
            workspace: None,
            commit: None,
            installed_at: String::new(),
            build: None,
            version: None,
        };
        let latest = Release {
            tag: "v0.20.0".to_string(),
            version: Version::parse("0.20.0").unwrap(),
            tarball_url: String::new(),
            tarball_name: String::new(),
            sums_url: String::new(),
            page: None,
        };
        let err = write_marker(&setup, &old, &latest).unwrap_err();
        assert!(
            err.to_string().contains("install.json") || err.to_string().contains("writing"),
            "the error must name the file that could not be written: {err}"
        );
        assert!(
            !tmp.exists(),
            "the partial tmp file must be removed on a failed write"
        );
    }

    /// A tarball built here, shaped like the release workflow's: one directory holding the two
    /// binaries, each a stub that says what version it is. Named exactly as the asset the JSON
    /// advertises, because the download path is the name.
    ///
    /// `doctor_json`, when given, is what the `eclipse` stub answers `doctor --json --offline` with
    /// instead of its version line, exiting `1` the way a `doctor` with a finding does (`#2827`).
    fn build_tarball_answering_doctor(
        dir: &Path,
        name: &str,
        says: &str,
        doctor_json: Option<&str>,
    ) -> PathBuf {
        let staging = dir.join("staging");
        let inside = staging.join(name);
        std::fs::create_dir_all(&inside).unwrap();
        let eclipse = match doctor_json {
            None => {
                format!("#!/bin/sh\necho \"$@\" >> \"${{0%/*}}/calls\"\necho \"eclipse {says}\"\n")
            }
            Some(json) => format!(
                "#!/bin/sh\necho \"$@\" >> \"${{0%/*}}/calls\"\n\
                 if [ \"$1\" = doctor ]; then printf '%s\\n' '{json}'; exit 1; fi\n\
                 echo \"eclipse {says}\"\n"
            ),
        };
        for (file, body) in [
            // Records how it was called: the upgrade runs `config migrate` through the binary it
            // just installed, so "was it called, and with what" is the only observable.
            ("eclipse", eclipse),
            ("eclipse-web", "#!/bin/sh\nexit 0\n".to_string()),
            ("eclipse-gateway", "#!/bin/sh\nexit 0\n".to_string()),
        ] {
            let path = inside.join(file);
            std::fs::write(&path, body).unwrap();
            chmod_x(&path);
        }
        std::fs::write(inside.join("VERSION"), format!("{says}\n")).unwrap();
        let tarball = dir.join(format!("{name}.tar.gz"));
        let out = std::process::Command::new("tar")
            .current_dir(&staging)
            .args(["-czf", tarball.to_str().unwrap(), name])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        tarball
    }

    fn digest(path: &Path) -> String {
        let out = std::process::Command::new("sha256sum")
            .arg(path)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    }

    fn release_json(port: u16, tag: &str, name: &str) -> Vec<u8> {
        format!(
            r#"{{"tag_name":"{tag}","html_url":"http://127.0.0.1:{port}/page",
                 "assets":[
                   {{"name":"{name}.tar.gz","browser_download_url":"http://127.0.0.1:{port}/dl/{name}.tar.gz"}},
                   {{"name":"SHA256SUMS","browser_download_url":"http://127.0.0.1:{port}/dl/SHA256SUMS"}}
                 ]}}"#
        )
        .into_bytes()
    }

    /// One loopback server: `/latest` answers the releases question, `/dl/<name>` serves a file
    /// out of `dir`, and every path asked for is recorded.
    fn serve(
        dir: PathBuf,
        tag: &'static str,
        name: &'static str,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                counted.lock().unwrap().push(path.clone());
                let (status, body): (&str, Vec<u8>) = if path == "/latest" {
                    ("200 OK", release_json(port, tag, name))
                } else if let Some(file) = path.strip_prefix("/dl/") {
                    match std::fs::read(dir.join(file)) {
                        Ok(bytes) => ("200 OK", bytes),
                        Err(_) => ("404 Not Found", b"no such asset".to_vec()),
                    }
                } else {
                    ("404 Not Found", b"nothing here".to_vec())
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\ncontent-type: application/octet-stream\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(&body);
            }
        });
        (format!("http://127.0.0.1:{port}/latest"), hits)
    }

    struct Install {
        _root: tempfile::TempDir,
        /// One at a time, like the source-channel fixtures: these tests start real processes.
        _serial: std::sync::MutexGuard<'static, ()>,
        prefix: PathBuf,
        marker: PathBuf,
        state: PathBuf,
        url: String,
        hits: Arc<Mutex<Vec<String>>>,
    }

    impl Install {
        /// An install of `installed` with a release served at `tag`; `says` is what the tarball's
        /// binary reports, which is the tag unless a test is lying.
        fn new(installed: &str, tag: &'static str, says: &str) -> Install {
            Self::with_digest_of(installed, tag, says, None)
        }

        /// The same, with `SHA256SUMS` naming a digest that is not the tarball's.
        fn with_digest_of(
            installed: &str,
            tag: &'static str,
            says: &str,
            corrupt_sums: Option<String>,
        ) -> Install {
            Self::build(installed, tag, says, corrupt_sums, None)
        }

        /// [`Install::new`], with the new binary answering `doctor --json --offline` with
        /// `doctor_json` (`#2827`).
        fn answering_doctor(
            installed: &str,
            tag: &'static str,
            says: &str,
            doctor_json: &'static str,
        ) -> Install {
            Self::build(installed, tag, says, None, Some(doctor_json))
        }

        fn build(
            installed: &str,
            tag: &'static str,
            says: &str,
            corrupt_sums: Option<String>,
            doctor_json: Option<&'static str>,
        ) -> Install {
            let serial = crate::repl::serial();
            let root = tempfile::tempdir().unwrap();
            let base = root.path().to_path_buf();
            let (prefix, state, assets) =
                (base.join("prefix"), base.join("state"), base.join("assets"));
            for d in [prefix.join("bin"), state.clone(), assets.clone()] {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(prefix.join("bin/eclipse"), "old eclipse\n").unwrap();
            std::fs::write(prefix.join("bin/eclipse-web"), "old web\n").unwrap();

            let name = format!("eclipse-{tag}-x86_64-unknown-linux-gnu");
            let tarball = build_tarball_answering_doctor(&assets, &name, says, doctor_json);
            let digest = corrupt_sums.unwrap_or_else(|| digest(&tarball));
            std::fs::write(
                assets.join("SHA256SUMS"),
                format!("{digest}  {name}.tar.gz\n"),
            )
            .unwrap();

            let name_static: &'static str = Box::leak(name.clone().into_boxed_str());
            let (url, hits) = serve(assets, tag, name_static);
            let marker = state.join("install.json");
            std::fs::write(
                &marker,
                format!(
                    r#"{{"channel":"release","prefix":{},"workspace":null,"commit":null,"installed_at":"2026-01-01T00:00:00Z","build":"release","version":"{installed}"}}"#,
                    serde_json::to_string(&prefix).unwrap()
                ),
            )
            .unwrap();
            Install {
                _root: root,
                _serial: serial,
                prefix,
                marker,
                state,
                url,
                hits,
            }
        }

        /// What the installed binary was called with, one invocation per line.
        fn calls(&self) -> String {
            std::fs::read_to_string(self.prefix.join("bin/calls")).unwrap_or_default()
        }

        fn setup(&self) -> Setup {
            Setup {
                marker: self.marker.clone(),
                session_dirs: Vec::new(),
                update: UpdateConfig {
                    check: eclipse_core::config::UpdateCheck::Off,
                    track: eclipse_core::config::Track::Release,
                    remote: None,
                    releases: Some(self.url.clone()),
                },
            }
        }

        fn go(&self, opts: Opts) -> (Result<Verdict>, String, String) {
            // The same dispatch `upgrade::run` does, from the record on disk.
            let setup = self.setup();
            let marker = InstallMarker::load(&setup.marker).unwrap().unwrap();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let verdict = run(
                &opts,
                &setup,
                &marker,
                &SystemRunner,
                &mut Term {
                    out: &mut out,
                    err: &mut err,
                    style: Style::plain(),
                    err_style: Style::plain(),
                },
            );
            (
                verdict,
                String::from_utf8_lossy(&out).into_owned(),
                String::from_utf8_lossy(&err).into_owned(),
            )
        }

        fn binary(&self) -> String {
            std::fs::read_to_string(self.prefix.join("bin/eclipse")).unwrap()
        }

        fn marker_json(&self) -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(&self.marker).unwrap()).unwrap()
        }

        fn asked_for(&self, needle: &str) -> usize {
            self.hits
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.contains(needle))
                .count()
        }
    }

    const UPGRADE: Opts = Opts {
        check: false,
        dry_run: false,
        no_restart: false,
        wait_for_idle: 0,
    };
    const CHECK: Opts = Opts {
        check: true,
        dry_run: false,
        no_restart: false,
        wait_for_idle: 0,
    };
    const PLAN: Opts = Opts {
        check: false,
        dry_run: true,
        no_restart: false,
        wait_for_idle: 0,
    };

    fn refusal(r: Result<Verdict>) -> String {
        format!("{:#}", r.expect_err("expected a refusal"))
    }

    /// `#2050`: this channel called the refusing guard alone, so a `/upgrade` — which asks for a
    /// wait because a refusal inside its detached unit reaches nobody — failed at once on a held
    /// session while the source channel waited. It now makes the same dispatch: no wait refuses
    /// and names the session, a wait waits and gives up with the sentence that says the binary was
    /// not replaced.
    #[cfg(unix)]
    #[test]
    fn the_release_channel_waits_or_refuses_like_the_source_channel() {
        use std::os::unix::io::AsRawFd;
        let f = Install::new("0.2.0", "0.2.0", "0.2.0");
        let sessions = f.state.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let lock = std::fs::File::create(sessions.join("busy-1.lock")).unwrap();
        // SAFETY: `lock` owns a valid descriptor; this is the lock a real run takes.
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);

        let mut setup = f.setup();
        setup.session_dirs = vec![sessions];
        let marker = InstallMarker::load(&setup.marker).unwrap().unwrap();
        let attempt = |opts: Opts| -> String {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let verdict = run(
                &opts,
                &setup,
                &marker,
                &SystemRunner,
                &mut Term {
                    out: &mut out,
                    err: &mut err,
                    style: Style::plain(),
                    err_style: Style::plain(),
                },
            );
            refusal(verdict)
        };

        let refused = attempt(UPGRADE);
        assert!(
            refused.contains("a run is in progress") && refused.contains("busy-1"),
            "{refused}"
        );
        let waited = attempt(Opts {
            wait_for_idle: 1,
            ..UPGRADE
        });
        assert!(
            waited.contains("gave up after 1s") && waited.contains("busy-1"),
            "a `--wait-for-idle` run has to wait, not refuse: {waited}"
        );
        drop(lock);
    }

    /// `#412`: the check requires three binaries and the message named two, so a tarball missing
    /// only `eclipse-gateway` was described as though `eclipse` and `eclipse-web` were wrong — at
    /// the one moment when nothing has been replaced and the message is all the reader has.
    /// `#1061`: the second line of defence. Even a `Release` built by hand (or by a future caller
    /// that skips `parse_release`) cannot make the downloader write outside its work dir.
    #[test]
    fn a_tarball_name_that_leaves_the_work_dir_is_refused_before_the_fetch() {
        let work = tempfile::tempdir().unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let leaf = format!("eclipse-batch-c-victim-{}-{stamp}", std::process::id());
        let outside = work.path().parent().unwrap().join(&leaf);
        std::fs::write(&outside, b"untouched").unwrap();
        let latest = Release {
            tag: "v0.3.0".into(),
            version: Version::parse("0.3.0").unwrap(),
            tarball_url: "https://example.invalid/linux".into(),
            tarball_name: format!("../{leaf}"),
            sums_url: "https://example.invalid/sums".into(),
            page: None,
        };
        let refused = download(&latest, work.path())
            .expect_err("an escaping name must be refused")
            .to_string();
        assert!(refused.contains("not one file name"), "{refused}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn a_tarball_missing_one_binary_names_the_one_it_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        let latest = Release {
            tag: "v0.12.3".into(),
            version: Version::parse("v0.12.3").unwrap(),
            tarball_url: "https://example.invalid/t.tgz".into(),
            tarball_name: "t.tar.gz".into(),
            sums_url: "https://example.invalid/t.tgz.sha256".into(),
            page: None,
        };
        for name in BINARIES {
            if name == "eclipse-gateway" {
                continue;
            }
            std::fs::write(dir.path().join(name), "#!/bin/sh\nexit 0\n").unwrap();
        }
        let msg = format!(
            "{:#}",
            the_binary_says_its_version(&SystemRunner, &latest, dir.path())
                .expect_err("a tarball with two of three binaries is refused")
        );
        assert!(
            msg.contains("eclipse-gateway"),
            "the message names the one that is missing: {msg}"
        );
        assert!(
            !msg.contains("does not hold eclipse and"),
            "and does not blame the two that are there: {msg}"
        );
    }

    /// A swap is three renames, so it can stop after the first. `eclipse` new and `eclipse-web` old
    /// is an install that cannot be upgraded out of — the marker still names the old version — so the
    /// binaries already replaced are put back before the error is returned.
    #[test]
    fn a_swap_that_stops_half_way_puts_back_what_it_already_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        let from = dir.path().join("unpacked");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&from).unwrap();
        for (name, body) in [
            ("eclipse", "old eclipse\n"),
            ("eclipse-web", "old web\n"),
            ("eclipse-gateway", "old gateway\n"),
        ] {
            std::fs::write(bin_dir.join(name), body).unwrap();
            std::fs::write(from.join(name), body.replace("old", "new")).unwrap();
        }
        // Make the second replacement impossible: rename(2) over a non-empty directory fails, and by
        // then `eclipse` has already been swapped.
        std::fs::remove_file(bin_dir.join("eclipse-web")).unwrap();
        std::fs::create_dir(bin_dir.join("eclipse-web")).unwrap();
        std::fs::write(bin_dir.join("eclipse-web/keep"), "x").unwrap();

        let err = swap(&bin_dir, &from).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("eclipse-web"),
            "the error names the binary: {msg}"
        );
        assert!(
            msg.contains("undone"),
            "and says the install was put back: {msg}"
        );
        assert_eq!(
            std::fs::read_to_string(bin_dir.join("eclipse")).unwrap(),
            "old eclipse\n",
            "the binary that was already swapped is the old one again"
        );
        assert_eq!(
            std::fs::read_to_string(bin_dir.join("eclipse-gateway")).unwrap(),
            "old gateway\n",
            "and the one that was never reached is untouched"
        );
        assert!(
            !bin_dir.join(".eclipse.new").exists(),
            "no staging copy is left behind"
        );
        assert!(
            !bin_dir.join("eclipse.old").exists(),
            "the .old was consumed by the rollback, so nothing points at a binary that is now the target"
        );
    }

    /// `#599`: the marker is written last, so a marker that cannot be written used to leave three
    /// new binaries beside a record naming the old version — the one state this file's own comment
    /// calls un-upgradeable-out-of. The swap goes back with it, and so does a binary the swap
    /// introduced: this install had two, and a third left behind is a mixed install by another name.
    #[test]
    fn a_marker_that_cannot_be_written_takes_the_new_binaries_back_with_it() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        // The record is written to `install.json.<pid>.tmp` and renamed over the marker, so a
        // directory at that exact path is a write that fails after the swap has already happened.
        let blocked = i
            .marker
            .with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::create_dir(&blocked).unwrap();

        let (verdict, _out, _err) = i.go(UPGRADE);
        let msg = refusal(verdict);
        assert!(
            msg.contains("install.json"),
            "the failure names the record: {msg}"
        );
        assert!(msg.contains("undone"), "and says the swap went back: {msg}");
        assert_eq!(
            i.binary(),
            "old eclipse\n",
            "the binary that ran before is the one in place"
        );
        assert_eq!(
            std::fs::read_to_string(i.prefix.join("bin/eclipse-web")).unwrap(),
            "old web\n"
        );
        assert!(
            !i.prefix.join("bin/eclipse-gateway").exists(),
            "the binary the swap introduced is gone again — this install had two, not three"
        );
        assert_eq!(
            i.marker_json()["version"],
            "0.2.0",
            "and the record still names the version that is running"
        );
        assert!(
            !i.prefix.join("bin/eclipse.old").exists(),
            "the rollback consumed the copy it made, so nothing points at a binary that is now the target"
        );
    }

    /// A backup that cannot be kept is a refusal while the install is still whole: every `.old` is
    /// taken before the first rename, so `nothing was replaced` is a promise about the tree rather
    /// than only about the message. Without that, this same failure was found after `eclipse` had
    /// already been renamed and put back — a swap that happened and left no trace a reader can see.
    #[test]
    fn a_backup_that_cannot_be_kept_refuses_before_any_binary_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (bin_dir, from) = (dir.path().join("bin"), dir.path().join("unpacked"));
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&from).unwrap();
        for name in BINARIES {
            std::fs::write(bin_dir.join(name), format!("old {name}\n")).unwrap();
            std::fs::write(from.join(name), format!("new {name}\n")).unwrap();
        }
        // A directory where the last binary's `.old` belongs: that backup cannot be kept.
        std::fs::create_dir(bin_dir.join("eclipse-gateway.old")).unwrap();

        let err = swap(&bin_dir, &from).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("nothing was replaced"),
            "the refusal says the install is whole: {msg}"
        );
        for name in BINARIES {
            assert_eq!(
                std::fs::read_to_string(bin_dir.join(name)).unwrap(),
                format!("old {name}\n"),
                "{name} is the one that was there"
            );
        }
        assert!(
            !bin_dir.join(".eclipse.new").exists(),
            "no staging copy is left behind"
        );
    }

    /// `#601`: `--dry-run` is documented as running nothing that changes anything, and the
    /// up-to-date branch returns *before* the dry-run check — so a plan printed a migration it then
    /// performed. The sibling above proves the migration is wanted when nothing is being installed;
    /// this one proves a plan is a plan.
    #[test]
    fn a_dry_run_of_an_up_to_date_install_migrates_nothing() {
        let i = Install::new("0.3.0", "v0.3.0", "0.3.0");
        let script = i.prefix.join("bin/eclipse");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\n",
                i.prefix.join("bin/calls").display()
            ),
        )
        .unwrap();
        chmod_x(&script);

        let (verdict, out, err) = i.go(PLAN);
        assert_eq!(verdict.unwrap(), Verdict::Current, "err: {err}");
        assert!(out.contains("already up to date"), "{out}");
        assert!(
            !i.prefix.join("bin/calls").exists(),
            "a dry run ran the migration: {}",
            i.calls()
        );
    }

    /// The rollback the upgrade prints used to name only the binary: rename `eclipse.old` back and
    /// the record still said 0.3.0, so `upgrade` answered "already up to date" for ever and the
    /// release it had just refused was never offered again. Both halves are kept now, and the
    /// recipe is followed here exactly as it is printed.
    #[test]
    fn the_printed_rollback_restores_the_record_too_so_the_release_is_offered_again() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        let (verdict, out, err) = i.go(UPGRADE);
        assert_eq!(verdict.unwrap(), Verdict::Upgraded, "err: {err}");
        assert!(i.binary().contains("eclipse 0.3.0"), "{:?}", i.binary());

        let kept = i.state.join("install.json.old");
        assert!(
            kept.is_file(),
            "the record the upgrade replaced is kept beside it: {out}"
        );
        assert!(
            out.contains("install.json.old") && out.contains("rename each"),
            "the recipe names both halves: {out}"
        );

        // Do what it says: every `<name>.old` back over its target, and the record with them.
        for name in BINARIES {
            let old = i.prefix.join("bin").join(format!("{name}.old"));
            if old.is_file() {
                std::fs::rename(&old, i.prefix.join("bin").join(name)).unwrap();
            }
        }
        std::fs::rename(&kept, &i.marker).unwrap();

        assert_eq!(
            i.binary(),
            "old eclipse\n",
            "the rollback puts the old binary back"
        );
        assert_eq!(i.marker_json()["version"], "0.2.0");
        // The freeze this issue is about: the next run has to offer the release again.
        let (verdict, out, err) = i.go(CHECK);
        assert_eq!(verdict.unwrap(), Verdict::Behind, "err: {err}");
        assert!(out.contains("v0.3.0"), "{out}");
    }

    #[test]
    fn an_upgrade_installs_the_tag_keeps_the_old_binary_and_records_the_new_version() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        let (verdict, out, err) = i.go(UPGRADE);
        assert_eq!(verdict.unwrap(), Verdict::Upgraded, "err: {err}");
        assert!(out.contains("upgraded:"), "{out}");
        assert!(
            i.binary().contains("eclipse 0.3.0"),
            "the new binary is in place: {:?}",
            i.binary()
        );
        assert_eq!(
            std::fs::read_to_string(i.prefix.join("bin/eclipse.old")).unwrap(),
            "old eclipse\n",
            "the old one is kept for a rollback"
        );
        assert_ne!(i.state.join("upgrade-0"), i.prefix, "nothing else moved");
        let marker = i.marker_json();
        assert_eq!(marker["channel"], "release");
        assert_eq!(marker["version"], "0.3.0");
        assert!(marker["commit"].is_null());
        assert!(marker["workspace"].is_null());
        let at = marker["installed_at"].as_str().unwrap();
        assert_eq!(at.len(), 20, "RFC 3339 UTC: {at}");
        assert_eq!(i.asked_for("SHA256SUMS"), 1, "the digests were fetched");
        // The scratch tree is scaffolding: it does not outlive the upgrade.
        let leftovers: Vec<_> = std::fs::read_dir(&i.state)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            leftovers.iter().all(|n| !n.starts_with("upgrade-")),
            "{leftovers:?}"
        );
    }

    #[test]
    fn a_checksum_that_does_not_match_is_refused_and_nothing_is_replaced() {
        let wrong = "0".repeat(64);
        let i = Install::with_digest_of("0.2.0", "v0.3.0", "0.3.0", Some(wrong.clone()));
        let msg = refusal(i.go(UPGRADE).0);
        assert!(msg.contains(&wrong), "it prints what the file said: {msg}");
        assert!(msg.contains("0000") || msg.contains("SHA256"), "{msg}");
        assert_eq!(i.binary(), "old eclipse\n", "the binary is untouched");
        assert!(
            !i.prefix.join("bin/eclipse.old").exists(),
            "and there is nothing to roll back from"
        );
        assert_eq!(
            i.marker_json()["version"],
            "0.2.0",
            "the record is untouched"
        );
    }

    /// The release channel has its own "already current" return, so the source-channel fix does not
    /// reach it: a machine that took 0.10.1's binaries from `install.sh` has the new build and an
    /// old file, and this is the channel it upgrades on. Found by running the released binary.
    #[test]
    fn an_upgrade_with_nothing_to_install_migrates_the_config_on_the_release_channel() {
        let i = Install::new("0.3.0", "v0.3.0", "0.3.0");
        // A stand-in for the installed build, since the fixture's is not executable.
        let script = i.prefix.join("bin/eclipse");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$@\" >> {}\necho 'migrated: wrote something'\n",
                i.prefix.join("bin/calls").display()
            ),
        )
        .unwrap();
        chmod_x(&script);

        let (verdict, out, err) = i.go(UPGRADE);
        assert_eq!(verdict.unwrap(), Verdict::Current, "err: {err}");
        assert!(out.contains("already up to date"), "{out}");
        assert_eq!(
            i.calls().trim(),
            "config migrate\nconfig docs\ndoctor --json --offline",
            "the config catches up, the manual is the new binary's, and `doctor` says whether the \
             install is healthy — even when no binary moved (#2715)"
        );

        // `--check` is a question and writes nothing.
        std::fs::remove_file(i.prefix.join("bin/calls")).unwrap();
        let (verdict, _out, err) = i.go(CHECK);
        assert_eq!(verdict.unwrap(), Verdict::Current, "err: {err}");
        assert!(
            !i.prefix.join("bin/calls").exists(),
            "--check must not run the migration"
        );
    }

    /// And after a real upgrade the same step runs, through the tarball's binary — which is what the
    /// source channel does too.
    #[test]
    fn a_release_upgrade_migrates_the_config_after_the_swap() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        let (verdict, out, err) = i.go(UPGRADE);
        assert_eq!(verdict.unwrap(), Verdict::Upgraded, "out: {out} err: {err}");
        assert_eq!(
            i.calls().trim(),
            "config migrate\nconfig docs\ndoctor --json --offline",
            "the binary that was just installed brings the file forward, writes the manual and \
             answers for its own health (#2715): {out}"
        );
    }

    /// `#2827`: the post-upgrade `doctor` notice is filed under `upgrade:<version>:doctor` and its
    /// sentence names the version — and the old code passed `marker.version`, which `write_marker`
    /// had not yet moved off the version we were upgrading *from*. So upgrading `0.2.0` to `0.3.0`
    /// filed `upgrade:0.2.0:doctor` and told the reader "Upgrade to 0.2.0 left 1 finding(s)", and
    /// the notice deduped against any notice an earlier `0.2.0` upgrade had already raised.
    #[test]
    fn a_doctor_finding_after_a_release_upgrade_is_filed_under_the_installed_version() {
        let i = Install::answering_doctor(
            "0.2.0",
            "v0.3.0",
            "0.3.0",
            r#"{"findings":[{"level":"warn","area":"config","detail":"a key is behind","fix":"eclipse config migrate"}]}"#,
        );
        let sessions = i.state.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        // The store has to exist before the notice can land in it, which is the same order a real
        // install has.
        let store = eclipse_core::session::SessionStore::new(sessions.clone());
        assert!(store.notices().expect("the store opens").is_empty());

        let mut setup = i.setup();
        setup.session_dirs = vec![sessions];
        let marker = InstallMarker::load(&setup.marker).unwrap().unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let verdict = run(
            &UPGRADE,
            &setup,
            &marker,
            &SystemRunner,
            &mut Term {
                out: &mut out,
                err: &mut err,
                style: Style::plain(),
                err_style: Style::plain(),
            },
        );
        assert_eq!(
            verdict.unwrap(),
            Verdict::Upgraded,
            "out: {} err: {}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err)
        );
        let feed = store.notices().expect("the feed reads");
        assert_eq!(feed.len(), 1, "one notice: {feed:?}");
        assert_eq!(
            feed[0].id, "upgrade:0.3.0:doctor",
            "filed under the version that was installed, not the one we came from: {:?}",
            feed[0]
        );
        assert!(
            feed[0].title.contains("Upgrade to 0.3.0"),
            "and the sentence names it too: {:?}",
            feed[0].title
        );
    }

    #[test]
    fn a_tarball_whose_binary_does_not_name_the_tag_is_refused_before_the_swap() {
        let i = Install::new("0.2.0", "v0.3.0", "9.9.9");
        let msg = refusal(i.go(UPGRADE).0);
        assert!(msg.contains("9.9.9") && msg.contains("0.3.0"), "{msg}");
        assert_eq!(i.binary(), "old eclipse\n");
        assert_eq!(i.marker_json()["version"], "0.2.0");
    }

    #[test]
    fn check_names_the_newer_tag_and_downloads_nothing() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        let (verdict, out, err) = i.go(CHECK);
        assert_eq!(verdict.unwrap(), Verdict::Behind, "err: {err}");
        assert!(out.contains("v0.3.0") && out.contains("0.2.0"), "{out}");
        assert_eq!(i.asked_for("/dl/"), 0, "only the question, no assets");
        assert_eq!(i.binary(), "old eclipse\n");
    }

    #[test]
    fn a_current_install_says_so_and_downloads_nothing() {
        let i = Install::new("0.3.0", "v0.3.0", "0.3.0");
        for opts in [UPGRADE, CHECK] {
            let (verdict, out, _err) = i.go(opts);
            assert_eq!(verdict.unwrap(), Verdict::Current);
            assert!(out.contains("already up to date"), "{out}");
        }
        assert_eq!(i.asked_for("/dl/"), 0);
        assert_eq!(i.binary(), "old eclipse\n");
    }

    #[test]
    fn a_dry_run_prints_the_plan_and_downloads_nothing() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        let (verdict, out, _err) = i.go(PLAN);
        assert_eq!(verdict.unwrap(), Verdict::Planned);
        for needle in ["sha256sum", "tar -xzf", "--version", "eclipse.old"] {
            assert!(out.contains(needle), "plan names {needle}: {out}");
        }
        assert_eq!(i.asked_for("/dl/"), 0);
        assert_eq!(i.binary(), "old eclipse\n");
    }

    #[test]
    fn a_major_jump_with_nobody_to_ask_is_refused_rather_than_assumed() {
        // `cargo test` gives the binary no terminal, which is the case this guards.
        let i = Install::new("0.9.0", "v1.0.0", "1.0.0");
        let msg = refusal(i.go(UPGRADE).0);
        assert!(msg.contains("major"), "{msg}");
        assert!(msg.contains("v1.0.0"), "{msg}");
        assert_eq!(i.binary(), "old eclipse\n");
        assert_eq!(
            i.asked_for("/dl/"),
            0,
            "nothing is downloaded to ask a question"
        );
    }

    #[test]
    fn a_marker_from_before_versions_were_recorded_is_refused_naming_the_fix() {
        let i = Install::new("0.2.0", "v0.3.0", "0.3.0");
        std::fs::write(
            &i.marker,
            format!(
                r#"{{"channel":"release","prefix":{},"installed_at":"t"}}"#,
                serde_json::to_string(&i.prefix).unwrap()
            ),
        )
        .unwrap();
        let msg = refusal(i.go(UPGRADE).0);
        assert!(msg.contains("does not say which version"), "{msg}");
        assert!(msg.contains("install.sh"), "{msg}");
        assert_eq!(i.asked_for("/latest"), 0, "a refusal costs no request");
    }

    #[test]
    fn a_checksum_file_is_read_by_name_and_nothing_unparsable_is_believed() {
        let dir = tempfile::tempdir().unwrap();
        let sums = dir.path().join(update::SUMS_NAME);
        let hex = "a".repeat(64);
        let other = "b".repeat(64);
        std::fs::write(
            &sums,
            format!(
                "{hex}  eclipse-v0.2.0-x86_64-unknown-linux-gnu.tar.gz\n{other} *eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz\n"
            ),
        )
        .unwrap();
        assert_eq!(
            expected_digest(&sums, "eclipse-v0.3.0-x86_64-unknown-linux-gnu.tar.gz").unwrap(),
            other,
            "the binary-mode marker is not part of the name"
        );
        let missing = expected_digest(&sums, "eclipse-v0.9.0-x86_64-unknown-linux-gnu.tar.gz")
            .unwrap_err()
            .to_string();
        assert!(missing.contains("no SHA256"), "{missing}");

        // A short or non-hex digest next to the right name is a refusal, not a pass.
        std::fs::write(&sums, "deadbeef  eclipse.tar.gz\n").unwrap();
        assert!(expected_digest(&sums, "eclipse.tar.gz").is_err());
    }

    /// `#1298`: a copy that dies half-way used to leave `dest` behind, and `dest.exists()` then
    /// skipped the skill on every later upgrade. The copy lands in a sibling and is renamed only
    /// when the whole tree is there, so an interruption leaves nothing a later run mistakes for
    /// installed.
    #[test]
    fn an_interrupted_skill_copy_is_retried_by_the_next_upgrade() {
        let work = tempfile::tempdir().unwrap();
        let (from, to) = (
            work.path().join("tarball/skills"),
            work.path().join("prefix/skills"),
        );
        std::fs::create_dir_all(from.join("verify-recipe")).unwrap();
        std::fs::write(from.join("verify-recipe/SKILL.md"), "shipped").unwrap();
        // A dangling symlink makes `copy_tree` fail after it has started, the shape of a copy that
        // dies mid-way.
        std::os::unix::fs::symlink(
            work.path().join("does-not-exist"),
            from.join("verify-recipe/broken"),
        )
        .unwrap();
        assert!(
            add_new_skills(&from, &to).is_err(),
            "the copy with a dangling entry fails"
        );
        assert!(
            !to.join("verify-recipe").exists(),
            "a failed copy must not leave a directory the next upgrade skips"
        );

        std::fs::remove_file(from.join("verify-recipe/broken")).unwrap();
        let added = add_new_skills(&from, &to).unwrap();
        assert_eq!(
            added,
            vec!["verify-recipe".to_string()],
            "the next upgrade retries the copy"
        );
        assert_eq!(
            std::fs::read_to_string(to.join("verify-recipe/SKILL.md")).unwrap(),
            "shipped"
        );
    }
}
