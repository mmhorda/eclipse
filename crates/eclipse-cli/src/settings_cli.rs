//! The settings list and the one-key write, in text, for both front ends.
//!
//! The full-screen interface and the plain REPL answer `/settings` and `/set` with the same words
//! from the same functions, and both go through `Config::settings` and `config::set_in_text`. That
//! is the whole point of the module: a key catalogue with three readers and three opinions is a
//! key catalogue nobody can trust.

use eclipse_core::config::{self, Config, EnvFn, Where};
use std::path::{Path, PathBuf};

/// Every key this build reads, with the value in effect and whether it is the file's answer or the
/// default. `None` for the profile means the base config.
pub fn table(path: &Path, profile: Option<&str>) -> String {
    let cfg = match Config::load_with_profile(Some(path), profile, &config::process_env) {
        Ok(cfg) => cfg,
        Err(e) => return format!("{} does not load: {e}", path.display()),
    };
    let mut out = format!(
        "{} — profile {}, {} key(s)\n",
        path.display(),
        cfg.profile_name(),
        cfg.settings().len()
    );
    for s in cfg.settings() {
        out.push_str(&format!(
            "  {} = {}{}\n",
            s.path(),
            shown(&s),
            if s.is_default() { "  (default)" } else { "" }
        ));
    }
    out.push_str(
        "\n/set <key> <value> writes one; `eclipse config keys` prints this outside the interface",
    );
    out
}

/// A setting as a person may see it. A secret's value never goes to a terminal that is being
/// screenshared, or into a transcript that is being mailed: what is useful to know is whether it
/// is set.
///
/// The one answer for both readers — `/settings` and `config explain` — because the two disagreed:
/// the same key read `(set)` in the interface and `«redacted»` on the page, and only one of those
/// says whether the key took.
pub(crate) fn shown(s: &config::Setting) -> String {
    if s.secret {
        return if s.value.is_some() {
            "(set)".to_string()
        } else {
            "(not set)".to_string()
        };
    }
    s.rendered()
}

/// Write one key, then read the file back and say what it now says.
///
/// `value` is what a person typed: read as TOML when it parses and as a string when it does not,
/// which is the rule `config set` follows because the two share `parse_value`.
///
/// Nothing is written until the edited text has *loaded*. `set_in_text` proves the text it produces
/// with `parse_text`, which interpolates `${VAR}` and runs every check the loader runs (`#2040`,
/// `#2054`) — but it cannot apply the `ECLIPSE_*` overrides or merge the profile's overlay, so the
/// proof that matters is the loader's own, from a copy. Without it an edit the next start would
/// refuse was saved over the file that worked, and the refusal arrived as "written, but the file no
/// longer loads" with the working config already gone (`#596`, `#540`). The guard that cannot go
/// stale is the loader itself.
pub fn set_one(
    path: &Path,
    profile: Option<&str>,
    key: &str,
    value: &str,
    env: EnvFn,
) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let typed = config::parse_value(value);
    // `#1008`: the one shape of a settings write — set, prove, then save. The proof loads the edited
    // text with the profile's overlay, which no copy of the base file could carry.
    let (edited, cfg) = config::set_and_prove(&text, key, Some(&typed), |edited| {
        Config::load_with_text(Some(path), profile, edited, None, env)
    })?;
    config::save_config_text(path, &edited).map_err(|e| e.to_string())?;
    let setting = cfg
        .setting(key)
        .ok_or_else(|| format!("`{key}` was written but nothing in this build reads it"))?;
    Ok(format!(
        "{} = {}\n{}",
        setting.path(),
        shown(&setting),
        setting.applies.as_str()
    ))
}

/// The reply with the file named on the line that carries the value, the way `config set` names
/// it: under a profile, which file received the write is the fact that changed (`#1063`).
fn with_path(said: String, path: &Path) -> String {
    match said.split_once('\n') {
        Some((head, rest)) => format!("{head} in {}\n{rest}", path.display()),
        None => format!("{} in {}", said, path.display()),
    }
}

/// The text of a file that may not be there yet — an overlay is brought into existence by the
/// first write that uses it.
fn read_or_empty(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Write one key where `config set` would write it, and say what the file now holds (`#1063`).
///
/// `/set` used to write [`Where::config`] — the base file every profile shares — and then prove
/// the edit with the profile's overlay layered on top. Inside a profile that changed every
/// profile's base file, and when the overlay already pinned the key the value printed back was the
/// overlay's, so the edit looked like it had done nothing while the shared file changed underneath.
///
/// An overlay is a file of its own, so it is proved the way `config set --profile` proves one
/// (`#1008`): the edited overlay over the base it sits on. The parent directory is created here,
/// because the writer opens the file and does not build the directory for it.
pub fn set_one_in(place: &Where, key: &str, value: &str, env: EnvFn) -> Result<String, String> {
    let base = place
        .config
        .as_deref()
        .ok_or_else(|| "this session was started without a config file".to_string())?;
    let target: PathBuf =
        place
            .write_target(env)
            .ok_or_else(|| match place.profile.as_deref() {
                Some(name) => format!("cannot find the directory for the profile `{name}`"),
                None => "cannot determine config path: HOME is not set".to_string(),
            })?;
    if target == base {
        let said = set_one(base, place.profile.as_deref(), key, value, env)?;
        let mut said = with_path(said, &target);
        // `#1090`: an explicit `--config` file is the whole configuration for a *write*, but the
        // loader still layers the profile's overlay over it — so when the overlay pins the same key
        // the value printed back is the overlay's and the edit reads as a no-op on the next start.
        // The file that wins is the fact worth printing; the write already happened.
        if place.explicit_base(env) {
            if let Some(overlay) = place
                .overlay
                .as_deref()
                .filter(|path| path.as_os_str() != target.as_os_str())
            {
                said.push_str(&format!(
                    "\nthe `{}` overlay {} loads on top of it, so a key both files set keeps the \
                     overlay's value",
                    place.name(),
                    overlay.display()
                ));
            }
        }
        return Ok(said);
    }
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let overlay = read_or_empty(&target)?;
    // `#1918`: the overlay may not exist yet — that is the whole point of `read_or_empty` above —
    // and the base it sits on need not exist either (a profile session started before anyone wrote
    // `~/.eclipse/config.toml`). Reading it with `?` made creating that first overlay fail with
    // `No such file or directory` on a file the write was never going to touch. An absent base is
    // an empty base: the overlay is proved against the defaults, exactly as the next start reads it.
    let base_text = read_or_empty(base)?;
    let typed = config::parse_value(value);
    let (edited, cfg) = config::set_and_prove(&overlay, key, Some(&typed), |edited| {
        Config::load_with_text(
            Some(base),
            place.profile.as_deref(),
            &base_text,
            Some(edited),
            env,
        )
    })?;
    config::save_config_text(&target, &edited).map_err(|e| e.to_string())?;
    // The overlay wins the merge, so the row that answers is the one just written — and it is
    // read from the file that holds it, which is what made the old echo a lie.
    let setting = cfg
        .setting(key)
        .ok_or_else(|| format!("`{key}` was written but nothing in this build reads it"))?;
    Ok(with_path(
        format!(
            "{} = {}\n{}",
            setting.path(),
            shown(&setting),
            setting.applies.as_str()
        ),
        &target,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(text: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        (dir, path)
    }

    /// `#1090`: the proof runs with the caller's environment, not `process_env`, so the loader that
    /// proves the edit is the one the caller's next read will use.
    /// `#596`: the file was saved before anything proved it loads. `parse_text` ran none of the
    /// checks the *loader* runs at the time, so `provider.fallback = ["nope"]` was accepted, written,
    /// and only refused by the next start, with the working file already gone (`#540`). Nothing is
    /// written until a copy of it has loaded the way the next run will load it.
    #[test]
    fn an_edit_the_loader_refuses_is_not_saved() {
        let before = "[provider]\nmodel = \"m\"\n";
        let (_dir, path) = written(before);
        let err = set_one(
            &path,
            None,
            "provider.fallback",
            "[\"nope\"]",
            &config::process_env,
        )
        .unwrap_err();
        assert!(
            err.contains("nothing was saved"),
            "the refusal says the file is untouched: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "and it is: the config still holds what it held"
        );
    }

    /// ...and an edit that does load is written and read back, so the check above is not a writer
    /// that refuses everything.
    #[test]
    fn an_edit_that_loads_is_written_and_read_back() {
        let (_dir, path) = written("[provider]\nmodel = \"m\"\n");
        let said = set_one(
            &path,
            None,
            "provider.model",
            "other-model",
            &config::process_env,
        )
        .unwrap();
        assert!(said.contains("other-model"), "{said}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("model = \"other-model\""),
            "the file holds it"
        );
    }

    /// `#1063`: inside a profile session `/set` wrote the base file every profile shares. It now
    /// writes the overlay `config set --profile` writes, and creates it when the profile has none.
    #[test]
    fn a_set_in_a_profile_session_writes_the_overlay_and_leaves_the_base_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".eclipse");
        std::fs::create_dir_all(&root).unwrap();
        let base = root.join("config.toml");
        std::fs::write(&base, "[provider]\nmodel = \"base-model\"\n").unwrap();
        let place = Where {
            profile: Some("work".to_string()),
            config: Some(base.clone()),
            overlay: None,
            home: Some(root.clone()),
            sessions: None,
        };
        let env = |k: &str| (k == "HOME").then(|| dir.path().display().to_string());

        let said = set_one_in(&place, "provider.model", "profile-model", &env).unwrap();
        let overlay = root.join("profiles/work/config.toml");
        assert!(
            std::fs::read_to_string(&overlay)
                .unwrap()
                .contains("model = \"profile-model\""),
            "the overlay was created and holds the edit"
        );
        assert_eq!(
            std::fs::read_to_string(&base).unwrap(),
            "[provider]\nmodel = \"base-model\"\n",
            "the shared base file is untouched"
        );
        assert!(said.contains("profile-model"), "{said}");
    }

    /// `#1918`: creating the first overlay under a profile whose base `config.toml` does not exist
    /// yet failed with `No such file or directory` naming the base — a file the write was never
    /// going to touch. An absent base is an empty base: the overlay is proved against the defaults,
    /// which is what the next start would load.
    #[test]
    fn a_set_in_a_profile_session_writes_the_overlay_when_there_is_no_base_file_yet() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".eclipse");
        std::fs::create_dir_all(&root).unwrap();
        let base = root.join("config.toml");
        let place = Where {
            profile: Some("work".to_string()),
            config: Some(base.clone()),
            overlay: None,
            home: Some(root.clone()),
            sessions: None,
        };
        let env = |k: &str| (k == "HOME").then(|| dir.path().display().to_string());

        let said = set_one_in(&place, "provider.model", "profile-model", &env)
            .expect("a profile write does not need a base file");
        let overlay = root.join("profiles/work/config.toml");
        assert!(
            std::fs::read_to_string(&overlay)
                .unwrap()
                .contains("model = \"profile-model\""),
            "the overlay was created and holds the edit"
        );
        assert!(
            !base.exists(),
            "and the write created nothing at the base path it never touched"
        );
        assert!(said.contains("profile-model"), "{said}");
    }

    /// `#1090`: `--config /x.toml --profile work` writes `/x.toml`, but the loader still layers the
    /// profile's overlay over it — so an overlay that pins the key kept its value and the edit read
    /// as a no-op while the explicit file changed underneath. The reply now names the file that wins.
    #[test]
    fn a_set_in_an_explicit_config_names_the_overlay_that_still_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".eclipse");
        std::fs::create_dir_all(root.join("profiles/work")).unwrap();
        // Named by hand, so it is not what `config_path` would answer for this HOME.
        let base = dir.path().join("x.toml");
        std::fs::write(&base, "[provider]\nmodel = \"base-model\"\n").unwrap();
        let overlay = root.join("profiles/work/config.toml");
        std::fs::write(&overlay, "[provider]\nmodel = \"overlay-model\"\n").unwrap();
        let place = Where {
            profile: Some("work".to_string()),
            config: Some(base.clone()),
            overlay: Some(overlay.clone()),
            home: Some(root.clone()),
            sessions: None,
        };
        let env = |k: &str| (k == "HOME").then(|| dir.path().display().to_string());

        let said = set_one_in(&place, "provider.model", "explicit-model", &env).unwrap();
        assert!(
            std::fs::read_to_string(&base)
                .unwrap()
                .contains("model = \"explicit-model\""),
            "the explicit file is what was written"
        );
        assert!(
            said.contains("overlay-model"),
            "the value in effect is the overlay's: {said}"
        );
        assert!(
            said.contains(&overlay.display().to_string()) && said.contains("on top of it"),
            "the reply names the file that wins: {said}"
        );
    }

    /// The shape the bug was reported in: the overlay already pins the key, so the old echo printed
    /// the overlay's value back and the edit read as a no-op while the base file changed.
    #[test]
    fn a_set_in_a_profile_session_reports_the_value_it_wrote_not_the_one_it_shadowed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".eclipse");
        std::fs::create_dir_all(root.join("profiles/work")).unwrap();
        let base = root.join("config.toml");
        std::fs::write(&base, "[provider]\nmodel = \"base-model\"\n").unwrap();
        let overlay = root.join("profiles/work/config.toml");
        std::fs::write(&overlay, "[provider]\nmodel = \"old-model\"\n").unwrap();
        let place = Where {
            profile: Some("work".to_string()),
            config: Some(base.clone()),
            overlay: Some(overlay.clone()),
            home: Some(root),
            sessions: None,
        };
        let env = |k: &str| (k == "HOME").then(|| dir.path().display().to_string());

        let said = set_one_in(&place, "provider.model", "new-model", &env).unwrap();
        assert!(
            said.contains("new-model"),
            "the echo is the value written: {said}"
        );
        assert!(
            std::fs::read_to_string(&overlay)
                .unwrap()
                .contains("model = \"new-model\""),
            "the overlay holds it"
        );
        assert!(
            std::fs::read_to_string(&base)
                .unwrap()
                .contains("model = \"base-model\""),
            "the base file still says what it said"
        );
    }
}
