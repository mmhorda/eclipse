# Working on eclipse

Two long-lived branches, and one rule that makes the pair worth having.

| branch | what it is |
| --- | --- |
| `main` | released commits only. `eclipse upgrade` follows it, `release.yml` refuses a tag that is not on it, and `git log main..develop` is therefore exactly what the next release contains. |
| `develop` | everything finished. Every issue branch merges here. |

## Day to day

1. Branch from `develop`: `feat/<issue>-<slug>`, `fix/<issue>-<slug>`, `docs/<issue>-<slug>`,
   `chore/<slug>`. One issue per branch; a branch that answers two issues gets two pull requests
   that cannot be reviewed apart.
2. Open the pull request against `develop`. The check that matters is `verify` — the same
   `./verify.sh` anyone can run locally, which is the point of it being one file.
3. Squash-merge with the branch deleted. Squash because a branch's intermediate commits are notes
   to yourself, and the pull request is the record of what changed and why.
4. A merged branch is dead. Pushing to it afterwards re-creates it on the remote with no pull
   request pointing at it, which is how a repository ends up with a hundred branches that look
   unmerged forever: a squash merge leaves no ancestry, so `git branch --merged` cannot see them.

## Releasing

The version is one line — `[workspace.package] version` in `Cargo.toml`; every crate reads
`version.workspace = true` — and the tag is checked against it, so a release is a small,
boring sequence:

1. Pull request into `develop` titled `chore(release): X.Y.Z`, touching `Cargo.toml` and turning
   the CHANGELOG's `## [Unreleased]` into `## [X.Y.Z] — <date>`. That section is what the release
   notes are built from, so it has to say what a person upgrading would notice.
2. Pull request `develop` → `main`, merged with a **merge commit** (`gh pr merge --merge`), not a
   squash: main and develop have to share history, or every release re-offers the previous one.
3. Tag the merge commit on `main`: `git tag vX.Y.Z && git push origin vX.Y.Z`. `release.yml` builds
   the binaries, and it refuses a tag whose commit is not on main.
4. Fast-forward `develop` to `main` (`git checkout develop && git merge --ff-only main`), so the
   next `main..develop` starts from the release and no merge commit sits in between.

## Hotfixes

The one case that does not come from `develop`: a release is broken and `develop` is holding work
that is not ready.

1. Branch `hotfix/X.Y.Z` from `main`, fix it, bump the patch version in the same pull request.
2. Pull request into `main` — `branch-policy` allows it precisely because it is named `hotfix/`.
   Squash-merge, tag, release.
3. **Merge `main` back into `develop` straight away.** Skip this and the next release, built from
   `develop`, silently reverts the fix. There is nothing automated about this step; it is the one
   thing to remember.
