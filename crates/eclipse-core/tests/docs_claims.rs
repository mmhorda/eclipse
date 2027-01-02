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

/// A passage reduced to the words it says: lower-case, markdown emphasis (`*` and backticks)
/// stripped, whitespace collapsed. The assertions below are about what a paragraph *claims* —
/// dropping a bold, turning a phrase around or rewrapping a line at a different column edits none
/// of them, and a test that failed on those would make copy-editing the docs a chore. A single
/// `_` is left alone: it is far more often part of an identifier (`allow_for_run`) than an
/// emphasis marker.
fn plain(text: &str) -> String {
    text.to_lowercase()
        .replace(['*', '`'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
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
///
/// `#2238`: a `## ` heading that is neither `[Unreleased]` nor `[<digit>…]` is a failure, not a
/// line to skip. Skipping it merged its body into the release above, and a malformed *newest*
/// heading left `releases[0]` as the previous release — so the shape assertion below validated a
/// release this build is not, in silence.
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
            } else {
                assert!(
                    line.starts_with("## [Unreleased]"),
                    "a `## ` heading is `[Unreleased]` or `[x.y.z]`, nothing else: {line:?}"
                );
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
    // `#2489`: a claim at the start of a sentence is capitalised, and the duplicate check
    // must see it too — matching case-sensitively let a second claim slip past unseen.
    //
    // `#2875`: a claim was read off one line at a time with `split_once`, so a second claim on the
    // same line and a claim whose sentence wraps across a line break were both dropped from the
    // list — and the duplicate-shape check is only as good as the list it is given. A paragraph is
    // unwrapped first (a line break inside one is layout, not meaning; a blank line still ends it,
    // so a claim cannot be stitched together out of two paragraphs) and then every occurrence of
    // the marker on it is read.
    let mut steps = Vec::new();
    for paragraph in section.split("\n\n") {
        let unwrapped = paragraph.split_whitespace().collect::<Vec<_>>().join(" ");
        // Strip inline code spans (`` `...` ``) so prose discussing the parser syntax itself
        // (such as `` `config shape goes to **N**` ``) is not misread as a malformed release claim.
        let prose = strip_inline_code(&unwrapped);
        // `to_ascii_lowercase` keeps byte offsets, so the match indices below still index this.
        let lowered = prose.to_ascii_lowercase();
        for (at, marker) in lowered.match_indices("config shape goes to **") {
            let rest = &lowered[at + marker.len()..];
            let (number, _) = rest.split_once("**").unwrap_or_else(|| {
                panic!("unclosed config shape claim in paragraph: {unwrapped:?}")
            });
            let number = number.trim().parse::<u32>().unwrap_or_else(|e| {
                panic!("non-numeric config shape claim {number:?} in paragraph {unwrapped:?}: {e}")
            });
            steps.push(number);
        }
    }
    steps
}

fn strip_inline_code(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_code = false;
    for ch in s.chars() {
        if ch == '`' {
            in_code = !in_code;
        } else if !in_code {
            out.push(ch);
        }
    }
    out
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
///
/// `#2237`: a heading the reader cannot parse used to skip out of this list, so its issue never
/// reached the duplicate check in `every_release_names_each_issue_and_each_shape_once` and a second
/// `### ` section for it went unseen. A heading beside one that names its issue has to name its
/// own, and naming an issue by hand — `### Fix foo (#1639)`, `` ### `#1639` Fix foo `` — is a
/// failure wherever it is. A section that names no issue at all is left alone: `### Added` and
/// `### Fixed` are releases from before the convention and have no issue to point at.
///
/// `#2302`: a sweep section heads a contiguous range the way the file writes it everywhere else,
/// ``(`#2164`–`#2172`)``; it expands to every issue in the span, so the duplicate check still sees
/// each one instead of only the range's first tag.
///
/// `#2874`: a heading may name more than one issue, ``### Fix A (`#2700`) and B (`#2701`)``, and
/// reading only the first `(`#…)` group dropped the rest from the duplicate check above and from
/// the `shipped` set `what_is_next_names_this_release_and_no_shipped_issue` builds — so a release
/// could name an issue twice through a second group, and the plan could advertise it as work. Every
/// group on the line is read now.
fn heading_issues(section: &str) -> Vec<String> {
    let headings: Vec<&str> = section
        .lines()
        .filter(|line| line.starts_with("### "))
        .collect();
    let names_issues = headings.iter().any(|line| line.contains("(`#"));
    headings
        .into_iter()
        .flat_map(|line| {
            // A heading names its issue the way the file does everywhere else: ``(`#1639`)``.
            let issues: Vec<String> = line
                .match_indices("(`#")
                .flat_map(|(open, _)| {
                    line[open + 3..]
                        .find(')')
                        .map(|end| expand_issue_span(&line[open + 3..open + 3 + end]))
                        .unwrap_or_default()
                })
                .collect();
            let by_hand = line.match_indices('#').any(|(at, _)| {
                line[at + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
            });
            assert!(
                !issues.is_empty() || !(by_hand || names_issues),
                "a `### ` heading names its issue as `(`#1234`)`: {line:?}"
            );
            issues
        })
        .collect()
}

/// One `` `#2164` `` or a contiguous sweep range `` `#2164`–`#2172` `` as every issue it names.
///
/// A heading may list several items, ``(`#1990`–`#2021`, `#2041`)``; each range expands in place.
fn expand_issue_span(span: &str) -> Vec<String> {
    let mut found: Vec<(u32, usize, usize)> = Vec::new();
    let mut chars = span.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if ch.is_ascii_digit() && (at == 0 || span[..at].ends_with('#')) {
            let start = at;
            let mut end = at + ch.len_utf8();
            let mut number = ch.to_digit(10).unwrap_or(0);
            while let Some(&(_, next)) = chars.peek() {
                let Some(digit) = next.to_digit(10) else {
                    break;
                };
                number = number.saturating_mul(10).saturating_add(digit);
                end += next.len_utf8();
                chars.next();
            }
            found.push((number, start, end));
        }
    }
    let mut issues = Vec::new();
    let mut index = 0;
    while index < found.len() {
        let (number, _, end) = found[index];
        let ranged = found.get(index + 1).filter(|(_, next_start, _)| {
            let between = &span[end..*next_start];
            !between.contains(',') && (between.contains('–') || between.contains('-'))
        });
        match ranged {
            Some(&(to, _, _)) if number < to => {
                issues.extend((number..=to).map(|n| n.to_string()));
                index += 2;
            }
            _ => {
                issues.push(number.to_string());
                index += 1;
            }
        }
    }
    issues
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
    // describe builds that are no longer this one. That is only true if the newest section *is*
    // this build's — `releases[0]` is the previous release whenever `CHANGELOG.md` has no section
    // for the shipped version yet (or still has the notes under `[Unreleased]`), and a previous
    // release that already names the same `CONFIG_VERSION` satisfied every check below in silence
    // (`#2298`).
    let ships_version = env!("CARGO_PKG_VERSION");
    assert!(
        releases[0].starts_with(&format!("## [{ships_version}]")),
        "the newest `## [x.y.z]` section is not this build's {ships_version}: {:?}",
        releases[0].lines().next().unwrap_or_default()
    );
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

/// `#2238`: a release heading the reader cannot parse is a failure, not a line it skips.
///
/// `## [v0.37.1]` used to leave `current` empty, so its body merged into the release above and
/// `releases[0]` was the *previous* release: the shape assertion above then named the wrong
/// release, and nothing said so.
#[test]
fn a_release_heading_that_does_not_parse_fails_the_reader() {
    let changelog = "## [0.37.0] — yesterday\n\n## [v0.37.1] — today\n";
    let unparsed = std::panic::catch_unwind(|| releases(changelog));
    assert!(
        unparsed.is_err(),
        "a `## ` heading that names no version has to fail, not be skipped: {changelog:?}"
    );
    assert_eq!(
        releases("## [Unreleased]\n\n## [0.37.1] — today\n").len(),
        1
    );
}

/// `#2237`: a heading that names no issue is a failure, not a section that vanishes.
///
/// `filter_map` dropped `### Fix foo (#1639)` and `### Fix bar` alike, so their issues never reached
/// the duplicate check and a second `### ` section for one of them went unseen. A section from
/// before the convention (`### Added`) names no issue at all and still parses to nothing.
#[test]
fn a_heading_without_an_issue_tag_fails_the_reader() {
    assert_eq!(heading_issues("### Fix foo (`#1639`)\n"), ["1639"]);
    let range: Vec<String> = (2164..=2172).map(|n| n.to_string()).collect();
    assert_eq!(
        heading_issues("### Sweep (`#2164`–`#2172`)\n"),
        range,
        "a sweep range heading expands to every issue in the span"
    );
    for written in [
        // A heading beside one that names its issue has to name its own.
        "### Fix foo (`#1639`)\n### Fix bar\n",
        // Naming an issue by hand is not naming it: the duplicate check would never see either.
        "### Fix foo (#1639)\n",
        "### `#1639` Fix foo\n",
    ] {
        let unparsed = std::panic::catch_unwind(|| heading_issues(written));
        assert!(
            unparsed.is_err(),
            "a `### ` heading has to name its issue as `(`#1234`)`: {written:?}"
        );
    }
    assert!(
        heading_issues("### Added\n### Fixed\n").is_empty(),
        "a section from before the convention names no issue to check"
    );
}

/// `#2874`: a heading that names more than one issue names all of them.
///
/// `heading_issues` read only the first ``(`#…)`` group on the line, so a second group's issue
/// never reached the duplicate check in `every_release_names_each_issue_and_each_shape_once` — a
/// release that named `#2700` twice, once as the second group of a heading, passed it — and it
/// never reached the `shipped` set in `what_is_next_names_this_release_and_no_shipped_issue`
/// either, so the plan could advertise it as work still to do.
#[test]
fn a_heading_names_every_issue_group_it_carries() {
    assert_eq!(
        heading_issues("### Fix A (`#2700`) and B (`#2701`)\n"),
        ["2700", "2701"],
        "the second issue group on a heading line is read, not only the first"
    );
    // The point of reading it: a duplicate that hides in a second group is now a duplicate the
    // release test sees, because the issue reaches the list twice.
    assert_eq!(
        heading_issues("### Fix B (`#2701`) and A (`#2700`)\n\n### A again (`#2700`)\n"),
        ["2701", "2700", "2700"],
        "an issue named in a second group reaches the duplicate check like any other"
    );
    // A sweep range is still one span wherever on the line it sits.
    let range: Vec<String> = (2164..=2172).map(|n| n.to_string()).collect();
    let mut wanted = vec!["2700".to_string()];
    wanted.extend(range);
    assert_eq!(
        heading_issues("### Fix A (`#2700`) and the sweep (`#2164`–`#2172`)\n"),
        wanted,
        "a range in a second group expands to every issue in the span"
    );
}

/// `#2875`: every shape claim in a section is read, however it is laid out on the page.
///
/// `shape_steps` lowercased one line at a time and called `split_once`, so a second claim on the
/// same line and a claim whose text wraps across a line break both vanished from the list — and
/// the duplicate-shape check in `every_release_names_each_issue_and_each_shape_once` is only as
/// good as the list it is given.
#[test]
fn every_shape_claim_in_a_section_is_read() {
    assert_eq!(
        shape_steps(
            "no key moves, and the config shape goes to **40**. A later step in the same release \
             says the config shape goes to **41**.\n"
        ),
        [40, 41],
        "a second claim on one line is a step of its own"
    );
    assert_eq!(
        shape_steps("no key moves, so the config shape goes to\n**40** and stays there.\n"),
        [40],
        "a claim wrapped across a line break is still a claim"
    );
}

/// `#1707`: the approvals bullet describes the card the page actually draws.
///
/// It promised a two-button approve/deny prompt and said a reload cancels a pending approval. The
/// card has three answers (`#1607`) and a closed body does not touch the run (`#1601`), so a person
/// who believed the bullet reloaded to cancel and got the same card back.
///
/// `#2023`: the claims are read off `plain()`, so a copy-edit that drops the bold on **not** or
/// renames the middle answer's markup passes; one that changes what the card *does* does not.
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
    let bullet = plain(&user[start..end]);
    assert!(
        bullet.contains("allow_for_run"),
        "the third answer has no field name in it: {bullet}"
    );
    assert!(
        bullet.contains("for this run"),
        "the card's middle answer is not named: {bullet}"
    );
    assert!(
        !bullet.contains("the pending approval is cancelled"),
        "a reload still reads as a cancel: {bullet}"
    );
    assert!(
        bullet.contains("does not cancel"),
        "the bullet no longer says what a reload does: {bullet}"
    );
}

/// `#1709`: the honest-state paragraph names no tag it cannot keep current.
///
/// It said release binaries stopped at `v0.30.0` while every tag up to `v0.33.0` had one. A number
/// with a `v` in front of it in prose is a promise somebody has to remember to edit; the tag list
/// is one command, and the paragraph now says that instead.
///
/// `#2023`: the sentence is matched through `plain()`, so a rewrap or a bold is not a failure —
/// capping the binaries at a tag still is.
#[test]
fn the_honest_state_names_no_release_tag_it_cannot_keep() {
    let user = read("docs/USER.md");
    let honest = plain(&section(&user, "Honest state of the project"));
    assert!(
        honest.contains("release binaries exist for every"),
        "the release-binary sentence is gone: {honest}"
    );
    // A `v1.2.3` in prose here is a cap somebody has to remember to bump; the section names the
    // command that prints the newest tag instead. Any such token is the stale claim coming back.
    let capped = honest.split_whitespace().any(|word| {
        word.strip_prefix('v')
            .and_then(|rest| rest.chars().next())
            .is_some_and(|c| c.is_ascii_digit())
    });
    assert!(
        !capped,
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
    // `#2675`: the shipped set is the changelog's own, not three issue numbers typed here. The
    // guard checked `#1619`, `#1620` and `#1621` — the issues that were stale when it was
    // written — so the drift it exists to stop went unnoticed for every issue after them. The
    // registry is `heading_issues` over every `## [x.y.z]` section, the same parse the duplicate
    // check uses.
    //
    // The newest release is excluded: a `What is next` paragraph is allowed to name the version
    // being cut and the issues that landed in it — that is what `next.contains(version)` above
    // is asking for. Everything older is history, and history must not be advertised as work.
    let changelog = read("CHANGELOG.md");
    let mut shipped: Vec<String> = Vec::new();
    for (index, release) in releases(&changelog).iter().enumerate() {
        if index == 0 {
            // The first block is the newest release — `releases` keeps the file's order.
            continue;
        }
        shipped.extend(heading_issues(release));
    }
    shipped.sort();
    shipped.dedup();
    assert!(
        shipped.len() > 3,
        "the changelog parse found fewer issues than the three that were hard-coded: {shipped:?}"
    );
    // A paragraph that says a version is *released* is a retrospective, and naming the issues
    // that shipped in it is its point. What this guard is about is a shipped issue written up as
    // work still to do — the paragraph that opens the round the section is planning.
    let is_retrospective = |paragraph: &str| {
        paragraph.starts_with("**")
            && (paragraph.contains(" is released")
                || paragraph.contains("** was")
                || paragraph.contains(" was the"))
    };
    let paragraphs: Vec<&str> = next
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    for issue in &shipped {
        let described = paragraphs
            .iter()
            .find(|p| !is_retrospective(p) && contains_issue(p, issue));
        assert!(
            described.is_none(),
            "`{issue}` is still listed in What is next, and it shipped: {:?}",
            described
        );
    }
}

/// `#3231`: match `#<digits>` on a non-digit boundary so `#162` never false-matches `#1620`.
fn contains_issue(text: &str, issue: &str) -> bool {
    for (at, _) in text.match_indices(issue) {
        let after = &text[at + issue.len()..];
        let next_is_digit = after.chars().next().is_some_and(|c| c.is_ascii_digit());
        if !next_is_digit {
            return true;
        }
    }
    false
}

#[test]
#[should_panic(expected = "unclosed config shape claim")]
fn shape_steps_panics_on_an_unclosed_bold_claim() {
    let _ = shape_steps("The config shape goes to **41 and keeps going.");
}

#[test]
#[should_panic(expected = "non-numeric config shape claim")]
fn shape_steps_panics_on_a_non_numeric_shape_claim() {
    let _ = shape_steps("The config shape goes to **v41**.");
}

#[test]
fn contains_issue_matches_list_items_and_prose_on_non_digit_boundaries() {
    assert!(contains_issue("- #1620 follow-up", "#1620"));
    assert!(contains_issue("Plain prose citing #1620.", "#1620"));
    assert!(!contains_issue("- #16200 follow-up", "#1620"));
    assert!(!contains_issue("Plain prose citing #16205.", "#1620"));
}

/// `#2045`: the recent-releases table starts at the release this build is.
///
/// It stopped at `0.30.0` while the same file's header said `0.36.0`, so a reader onboarding from
/// the table saw six releases' worth of work as "what is recent". The table is a claim about the
/// newest release, and the newest release is the one this crate compiles as.
///
/// `#2133`: the claim is about the **first data row**, not about the word appearing anywhere in
/// the section. `contains` passed while an older release sat at the top and this one was a row
/// lower down, which is exactly the staleness the test exists to catch.
#[test]
fn the_recent_releases_table_starts_at_this_release() {
    let todo = read("docs/TODO.md");
    let recent = section(&todo, "Recent releases");
    let version = env!("CARGO_PKG_VERSION");
    // The table's own lines in order: the header row, the `---` separator, then the newest entry.
    let rows: Vec<&str> = recent
        .lines()
        .filter(|line| line.trim_start().starts_with('|'))
        .collect();
    assert!(
        rows.len() >= 3 && rows[1].contains("---"),
        "Recent releases has no header, separator and row to read: {recent}"
    );
    let newest = rows[2];
    assert!(
        newest.contains(&format!("**{version}**")),
        "the newest row of Recent releases is not {version}: {newest}"
    );
}

/// `#2044`: the technical guide names the version and the modules this build actually has.
///
/// The workspace line still said `0.12.3` and the `eclipse-core` table was missing whole
/// subsystems (`cgroup`, `checkpoints`, `verify`, …), so a contributor oriented from it missed
/// most of what the crate is. Both are facts about the tree, which is what makes them checkable:
/// the version is `Cargo.toml`'s, and every `pub mod` in `lib.rs` owes a row.
#[test]
fn the_technical_guide_names_this_version_and_every_module() {
    let technical = read("docs/TECHNICAL.md");
    let version = env!("CARGO_PKG_VERSION");
    assert!(
        technical.contains(&format!("version `{version}`")),
        "TECHNICAL.md names a version other than {version}'s workspace version"
    );
    let lib = read("crates/eclipse-core/src/lib.rs");
    let declared: Vec<&str> = lib
        .lines()
        .filter_map(|line| line.strip_prefix("pub mod "))
        .filter_map(|rest| rest.strip_suffix(';'))
        .collect();
    assert!(
        !declared.is_empty(),
        "`lib.rs` declares no `pub mod` lines: this test would pass vacuously"
    );
    let missing: Vec<&str> = declared
        .into_iter()
        .filter(|module| !technical.contains(&format!("| `{module}` |")))
        .collect();
    assert!(
        missing.is_empty(),
        "modules `lib.rs` declares with no row in TECHNICAL.md's table: {missing:?}"
    );
}
