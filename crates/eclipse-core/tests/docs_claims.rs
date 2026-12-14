//! The shipped prose is part of the product, and the same facts live in it twice.
//!
//! `CHANGELOG.md` says what a release changed and which config shape it ended at; `docs/TODO.md`
//! says where the tree stands and what is not done; `docs/USER.md` says what a person sees. Each of
//! those has now drifted from the code it describes in the same way, which is not carelessness but
//! the cost of two copies: a release note is written by hand from a diff, and a hand-written copy of
//! a number is a number that goes stale on the next bump. The audit that found them (`#1706`–`#1709`)
//! fixed the sentences; this file is what stops them rotting again, because a claim nobody checks
//! is a claim that is only true on the day it is written.
//!
//! These are deliberately narrow assertions about *facts* — a shape number, a version, an API field
//! name, a tag — and never about wording. Rewriting a paragraph is free; contradicting the tree is
//! not.

use std::path::{Path, PathBuf};

/// The repository root, from this crate's manifest directory.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the crate lives two levels below the root")
}

fn read(relative: &str) -> String {
    std::fs::read_to_string(root().join(relative))
        .unwrap_or_else(|error| panic!("{relative} is part of the tree: {error}"))
}

/// One `## …` section, heading line included: the text from that heading to the next one.
///
/// `heading` is a substring the heading has to contain, so the caller names the section the way a
/// person would look for it rather than by its number in the file.
fn section(document: &str, heading: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut inside = false;
    for line in document.lines() {
        if line.starts_with("## ") {
            if inside {
                break;
            }
            inside = line.contains(heading);
        }
        if inside {
            out.push(line);
        }
    }
    assert!(
        !out.is_empty(),
        "no `## …{heading}…` section: the docs moved and this test was not told"
    );
    out.join("\n")
}

/// Every release section (`## [x.y.z] …`), newest first, headings included.
///
/// `[Unreleased]` carries no version and is not a release.
fn releases(document: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Option<Vec<&str>> = None;
    for line in document.lines() {
        if line.starts_with("## ") {
            if let Some(done) = current.take() {
                out.push(done.join("\n"));
            }
            let versioned = line
                .strip_prefix("## [")
                .and_then(|rest| rest.chars().next())
                .is_some_and(|c| c.is_ascii_digit());
            if versioned {
                current = Some(vec![line]);
            }
        } else if let Some(block) = current.as_mut() {
            block.push(line);
        }
    }
    if let Some(done) = current {
        out.push(done.join("\n"));
    }
    out
}

/// The shape numbers a section claims it moved to.
fn shape_steps(section: &str) -> Vec<u32> {
    section
        .lines()
        .filter_map(|line| line.split_once("config shape goes to **"))
        .filter_map(|(_, rest)| rest.split_once("**"))
        .filter_map(|(number, _)| number.trim().parse().ok())
        .collect()
}

/// `#1855`: a release commit resolved a merge in `CHANGELOG.md` and committed the markers. Nothing
/// could see it — `releases()` parses `## [x.y.z]` sections and never reads the whole file — so a
/// marker line is a plain defect here: the next editor resolves against both sides with no memory
/// of which won.
#[test]
fn the_changelog_carries_no_merge_markers() {
    let changelog = read("CHANGELOG.md");
    for (index, line) in changelog.lines().enumerate() {
        let trimmed = line.trim_start();
        assert!(
            !trimmed.starts_with("<<<<<<<")
                && !trimmed.starts_with("=======")
                && !trimmed.starts_with(">>>>>>>"),
            "CHANGELOG.md line {} is a merge marker: {line:?}",
            index + 1
        );
    }
}

/// Every `` `#1234` `` issue tag in the `### ` headings of one section, in order.
fn heading_issues(section: &str) -> Vec<String> {
    section
        .lines()
        .filter(|line| line.starts_with("### "))
        .filter_map(|line| {
            // A heading names its issue the way the file does everywhere else: ``(`#1639`)``.
            let (open, _) = line.match_indices("(`#").next()?;
            let rest = &line[open + 3..];
            let (tag, _) = rest.split_once('`')?;
            Some(tag.to_string())
        })
        .collect()
}

/// `#1706`: a release's sections are one per issue, and the shape numbers they name are one per
/// step — in every release, not only the newest (`#1806`).
///
/// `[0.33.0]` carried `#1639` twice — a second heading for the same change, saying shape 25 where
/// the first said 26 — and an intro that counted two issues and two shape bumps for a release with
/// three of each. A duplicate is invisible to whoever writes it (they read the section they just
/// added, not the one above) and obvious to whoever reads it a month later.
///
/// `#1806`: this used to read only the top `## [0.` section, so a stale or contradictory claim in
/// `0.35.1`, `0.35.0` or `0.34.0` could never fail it.
#[test]
fn every_release_names_each_issue_and_each_shape_once() {
    let changelog = read("CHANGELOG.md");
    let releases = releases(&changelog);
    assert!(
        !releases.is_empty(),
        "the changelog has no `## [x.y.z]` release section"
    );
    for release in &releases {
        let issues = heading_issues(release);
        let mut seen = issues.clone();
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen.len(),
            issues.len(),
            "one issue appears under two headings in a release: {issues:?}"
        );
        let shapes = shape_steps(release);
        let mut steps = shapes.clone();
        steps.sort();
        steps.dedup();
        assert_eq!(
            steps.len(),
            shapes.len(),
            "two steps claim the same shape in a release: {shapes:?}"
        );
    }

    // The shape this build ships is a claim only the newest release can make: the older sections
    // describe builds that are no longer this one.
    let newest = &releases[0];
    let shapes = shape_steps(newest);
    let ships = eclipse_core::config::CONFIG_VERSION;
    if shapes.is_empty() {
        // A release that repairs and adds no key moves nothing, so it names no step. What it owes
        // instead is the shape it kept: a release silent about the shape is one whose reader cannot
        // tell a repair from a migration, and this assertion is the only place that is checked.
        assert!(
            newest.contains("the config shape does not move"),
            "a release with no shape step has to say the shape did not move"
        );
        assert!(
            newest.contains(&format!("**{ships}**")),
            "a release that keeps the shape has to name the shape it ships ({ships})"
        );
    } else {
        assert!(
            shapes.contains(&ships),
            "the newest release never names the shape this build ships ({ships}), it names {shapes:?}"
        );
    }
}

/// `#1707`: the approvals bullet describes the card the page actually draws.
///
/// It promised a two-button approve/deny prompt and said a reload cancels a pending approval. The
/// card has three answers (`#1607`) and a closed body does not touch the run (`#1601`), so a person
/// who believed the bullet reloaded to cancel and got the same card back.
#[test]
fn the_approvals_bullet_names_the_three_answers_and_no_reload_cancel() {
    let user = read("docs/USER.md");
    let start = user
        .find("- **Approvals.**")
        .expect("the dashboard's approvals bullet");
    let end = user[start..]
        .find("\n- **")
        .map(|at| start + at)
        .unwrap_or(user.len());
    let bullet = &user[start..end];
    assert!(
        bullet.contains("allow_for_run"),
        "the third answer has no field name in it: {bullet}"
    );
    assert!(
        bullet.contains("**Allow `<tool>` for this run**"),
        "the card's middle answer is not named: {bullet}"
    );
    assert!(
        !bullet.contains("the pending approval is cancelled"),
        "a reload still reads as a cancel: {bullet}"
    );
    assert!(
        bullet.contains("does **not** cancel"),
        "the bullet no longer says what a reload does: {bullet}"
    );
}

/// `#1709`: the honest-state paragraph names no tag it cannot keep current.
///
/// It said release binaries stopped at `v0.30.0` while every tag up to `v0.33.0` had one. A number
/// with a `v` in front of it in prose is a promise somebody has to remember to edit; the tag list
/// is one command, and the paragraph now says that instead.
#[test]
fn the_honest_state_names_no_release_tag_it_cannot_keep() {
    let user = read("docs/USER.md");
    let honest = section(&user, "Honest state of the project");
    assert!(
        honest.contains("release binaries exist for every"),
        "the release-binary sentence is gone: {honest}"
    );
    assert!(
        !honest.contains("through `v"),
        "the sentence caps the binaries at a tag again: {honest}"
    );
}

/// `#1708`: what is next names this release, and does not re-list work that shipped.
///
/// The section still said `0.31.5 is released` and described `#1620`, `#1621` and `#1619` as
/// upcoming while all three had shipped in `0.32.0` — a contributor reading the plan would have
/// started work that was already merged.
#[test]
fn what_is_next_names_this_release_and_no_shipped_issue() {
    let todo = read("docs/TODO.md");
    let next = section(&todo, "What is next");
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        next.contains(version),
        "the plan names a release other than {version}: {next}"
    );
    for shipped in ["#1619", "#1620", "#1621"] {
        let described = next
            .lines()
            .any(|line| line.starts_with("**") && line.contains(shipped));
        assert!(
            !described,
            "`{shipped}` has a paragraph of its own in What is next, and it shipped: {next}"
        );
    }
}
