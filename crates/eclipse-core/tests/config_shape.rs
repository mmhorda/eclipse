//! The file's *shape* is frozen per `CONFIG_VERSION`, and the freeze is checked here.
//!
//! `config_version` says which shape wrote a file, and `eclipse config migrate` uses that stamp to
//! tell an operator their file predates a setting. That only works if the stamp moves whenever the
//! shipped file gains, loses or renames a key — a rule that lives in a doc comment and, until this
//! test, had nothing enforcing it: 0.16.0 added `[search]` and `[tools] search` and left the stamp
//! at `1`, so `config migrate` reported `1 -> 1`, `config check` said the file was fine, and
//! `doctor`'s "written for shape vN" warning could not fire (`#702`).
//!
//! So the set of keys the starter writes is kept in `tests/fixtures/starter-v<CONFIG_VERSION>.keys`
//! and compared verbatim. Adding a key therefore fails the suite until someone bumps
//! `CONFIG_VERSION` and writes the next file — which is the only moment anyone knows they are
//! changing the shape. Older files stay where they are: they are what "a file from shape 1" means
//! when a support question asks.

use eclipse_core::config::{starter_config, CONFIG_VERSION};
use std::path::Path;

/// Every key the starter writes, as `section.key`, in the order the fixture holds it.
///
/// Both live and commented lines count: a commented key (`# provider.temperature =`) is a setting
/// this build reads that ships unset, and a migration adds it exactly like a live one.
fn shape_keys(text: &str) -> Vec<String> {
    let mut section = String::new();
    let mut keys = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            section = name.to_string();
            continue;
        }
        let body = trimmed.strip_prefix('#').map(str::trim).unwrap_or(trimmed);
        let Some((name, _)) = body.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || name.contains(char::is_whitespace) {
            continue;
        }
        // `config_version` is not a setting: it is the stamp this test is about, and it lives
        // above the first table on purpose (`#3232`: skip only `config_version`, not arbitrary
        // top-level keys).
        if section.is_empty() {
            if name == "config_version" {
                continue;
            }
            keys.push(name.to_string());
        } else {
            keys.push(format!("{section}.{name}"));
        }
    }
    keys.sort();
    keys
}

#[test]
fn the_shape_this_version_names_is_frozen() {
    let starter = starter_config().expect("the shipped starter");
    let keys = shape_keys(&starter);
    assert!(!keys.is_empty(), "the starter has no keys at all");

    let name = format!("starter-v{CONFIG_VERSION}.keys");
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(&name);
    let frozen = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "no {name} for shape v{CONFIG_VERSION}. The shape changed, so the stamp has to: bump \
             CONFIG_VERSION in crates/eclipse-core/src/config.rs, write this shape's key list to \
             tests/fixtures/{name}, and leave the older fixtures in place — then `config migrate` \
             reports `{} -> {}` instead of a no-op, and `doctor` warns the files that are behind.",
            CONFIG_VERSION - 1,
            CONFIG_VERSION
        )
    });
    let frozen: Vec<&str> = frozen
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();

    assert_eq!(
        keys,
        frozen,
        "\nthe starter does not match the shape v{CONFIG_VERSION} names. Adding, renaming or \
         removing a key is a shape change: bump CONFIG_VERSION and write the new list to \
         tests/fixtures/starter-v{next}.keys.\n",
        next = CONFIG_VERSION + 1
    );
}

#[test]
fn every_shape_this_build_can_be_asked_about_still_has_its_list() {
    // `config migrate` prints `from -> to`, and the number a user quotes in a bug report is the
    // one their file carries. Keeping every older list is what makes those numbers mean something
    // after the next bump; this fails if one is deleted or renamed in a cleanup.
    for version in 1..=CONFIG_VERSION {
        let name = format!("starter-v{version}.keys");
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(&name);
        assert!(
            path.is_file(),
            "shape v{version} has no {name}: older shapes are the record of what a file's stamp \
             means, so they are not deleted when a new one is written"
        );
    }
}

#[test]
fn top_level_keys_other_than_config_version_are_recorded_in_shape_keys() {
    let sample = "config_version = 42\nextra_top_level = true\n[provider]\nmodel = \"m\"\n";
    let keys = shape_keys(sample);
    assert_eq!(
        keys,
        vec!["extra_top_level".to_string(), "provider.model".to_string()]
    );
}
