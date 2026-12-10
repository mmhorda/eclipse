#!/usr/bin/env bash
# Eclipse installer: build from source and put it in one directory, or remove it.
#
#   ./install.sh                        # install into ~/.eclipse
#   ./install.sh --prefix /opt/eclipse  # install elsewhere (needs write access)
#   ./install.sh --track develop        # follow develop: check the checkout out onto it and
#                                       # write [update] track into the config
#   ./install.sh --uninstall            # remove the binaries and the symlinks
#   ./install.sh --uninstall --purge    # remove the whole directory
#
# One directory, everything in it:
#
#   ~/.eclipse/bin/       eclipse, eclipse-web, eclipse-gateway   (symlinked from ~/.local/bin)
#   ~/.eclipse/config.toml, .env
#   ~/.eclipse/memory/    AGENT.md, USER.md, MEMORY.md
#   ~/.eclipse/{skills,plugins,profiles,workspace}/
#   ~/.eclipse/state/     sessions, history, install.json
#
# Every install records itself in <root>/state/install.json (which checkout it was built from,
# at which commit); `eclipse upgrade` reads that file to know what to rebuild and where. The
# checkout may live anywhere — it is recorded, not copied, so a working tree stays where you
# edit it.
#
# Nothing runs as root unless you point --prefix somewhere only root can write.
# Re-exec under bash if someone ran `sh install.sh`: the script uses arrays and process
# substitution, and failing on a missing `pipefail` would be a confusing first impression.
if [ -z "${BASH_VERSION:-}" ]; then
    exec bash "$0" "$@"
fi

set -euo pipefail

NAME="eclipse"
WEB="eclipse-web"
GATEWAY="eclipse-gateway"
PREFIX="${ECLIPSE_PREFIX:-${ECLIPSE_HOME:-$HOME/.eclipse}}"
ACTION="install"
PURGE=0
DRY_RUN=0
FORCE=0
PROFILE="release"
SKIP_BUILD=0
UPGRADE=0
WITH_TIMER=0
TRACK=""

usage() {
    cat <<'EOF'
Usage: ./install.sh [options]

  --prefix DIR     install into DIR (default: $ECLIPSE_PREFIX, $ECLIPSE_HOME or ~/.eclipse)
  --uninstall      remove the installed binaries
  --purge          with --uninstall: also delete the whole prefix — config, .env, memory, skills,
                   plugins, profiles, sessions and workspace — after refusing a prefix that is a
                   system directory, contains $HOME, or is not an Eclipse install
  --debug          install the debug build instead of release
  --no-build       do not run cargo; install whatever is already in target/ (so after a
                   `git pull` it installs the OLD build; omit it to rebuild first)
  --upgrade        refresh an existing install: build, replace the binaries, rewrite
                   install.json. Never creates a config; prints no first-run hints.
                   This is what `eclipse upgrade` runs.
  --track WHICH    which branch `eclipse upgrade` and the update notice follow: `release`
                   (the default: main) or `develop` (the branch work lands on). Writes
                   [update] track into the config, and for `develop` checks the checkout out
                   onto that branch first. A release tarball has no develop track.
  --with-timer     also install and enable the systemd user timer that runs
                   `eclipse cron run` every minute (jobs you add run without you)
  --dry-run        print what would happen, change nothing
  --force          do not ask before deleting (for --purge)
  -h, --help       this text

Run this script from an unpacked release tarball and it installs the binaries that tarball
ships and records a `release` install, which `eclipse upgrade` follows to later tags. Run it
from a git checkout and it builds from source and records a `source` install.

Everything lives in DIR: DIR/bin holds the binaries, DIR/config.toml and DIR/.env the config,
DIR/memory the context files, DIR/state the sessions and the install marker. DIR/bin/eclipse is
symlinked from ~/.local/bin so it is on your PATH without a second location to remember.
EOF
}

say() { printf '%s\n' "$*"; }
step() { printf '\n==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
run() {
    if [ "$DRY_RUN" = 1 ]; then
        printf '  would run: %s\n' "$*"
    else
        "$@"
    fi
}

while [ $# -gt 0 ]; do
    case "$1" in
        --prefix)    [ $# -ge 2 ] || die "--prefix needs a directory"; PREFIX="$2"; shift 2 ;;
        --prefix=*)  PREFIX="${1#*=}"; shift ;;
        --uninstall) ACTION="uninstall"; shift ;;
        --purge)     PURGE=1; shift ;;
        --debug)     PROFILE="debug"; shift ;;
        --no-build)  SKIP_BUILD=1; shift ;;
        --upgrade)   UPGRADE=1; shift ;;
        --track)     [ $# -ge 2 ] || die "--track needs a value: release or develop"; TRACK="$2"; shift 2 ;;
        --track=*)   TRACK="${1#*=}"; shift ;;
        --with-timer) WITH_TIMER=1; shift ;;
        --dry-run)   DRY_RUN=1; shift ;;
        --force|-y)  FORCE=1; shift ;;
        -h|--help)   usage; exit 0 ;;
        *)           die "unknown option '$1' (try --help)" ;;
    esac
done

[ -n "$PREFIX" ] || die "--prefix must not be empty"
# --prefix with a relative path would install somewhere surprising; resolve it now.
case "$PREFIX" in
    /*) ;;
    *) PREFIX="$PWD/$PREFIX" ;;
esac
PREFIX="${PREFIX%/}"
# Trimming the slash is what turns `/` into nothing at all, so the emptiness check above cannot see
# it: BIN_DIR became `/bin` and STATE_DIR `/state`. As root that writes into the OS it is running on.
case "$PREFIX" in
    "" | /) die "--prefix must be a directory to install into, not the filesystem root" ;;
esac
BIN_DIR="$PREFIX/bin"

# The root *is* the config directory; `state/` inside it is what the old layout called the state
# directory. Named separately so the rest of this script reads the way the layout does.
CONFIG_DIR="$PREFIX"
STATE_DIR="$PREFIX/state"
LINK_DIR="${XDG_BIN_HOME:-$HOME/.local/bin}"

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$here"

# A release tarball ships the binaries beside this script and no sources at all. Installing
# those is a copy, not a build, and the record says `release` so `eclipse upgrade` fetches the
# next tag instead of trying to rebuild a tree that has no Cargo.toml in it.
CHANNEL="source"
RELEASE_VERSION=""
if [ -x "$here/$NAME" ] && [ -x "$here/$WEB" ] && [ -x "$here/$GATEWAY" ] && [ ! -f "$here/Cargo.toml" ]; then
    CHANNEL="release"
    SKIP_BUILD=1
    [ -f "$here/VERSION" ] || die "this is a release tarball but it carries no VERSION file — download it again"
    RELEASE_VERSION="$(tr -d '[:space:]' < "$here/VERSION")"
    [ -n "$RELEASE_VERSION" ] || die "VERSION in $here is empty — download the tarball again"
fi

case "$TRACK" in
    "" | release | develop) ;;
    *) die "--track takes release or develop, not '$TRACK'" ;;
esac
# A track names a branch, and a release tarball has none: the release workflow builds a tag and
# attaches its artefacts to it, so there is no develop build to download.
if [ "$TRACK" = "develop" ] && [ "$CHANNEL" = "release" ]; then
    die "this is a release tarball, and there is no develop track for one: the release workflow builds tags only, so there is no develop build to download. Install from a clone of the repository with --track develop to follow develop"
fi
# `--track` writes the setting, and `--upgrade` promises never to touch the config.
if [ -n "$TRACK" ] && [ "$UPGRADE" = 1 ]; then
    die "--track writes [update] track into $CONFIG_DIR/config.toml, and --upgrade never touches the config. Run '$BIN_DIR/$NAME config set update.track $TRACK' when this finishes, or install without --upgrade"
fi

version() {
    # First `version = "..."` under [workspace.package] in the root manifest.
    awk '/^\[workspace.package\]/ { f=1 } f && /^version *=/ { gsub(/[",]/, "", $3); print $3; exit }' \
        "$here/Cargo.toml"
}

# A JSON string literal for $1. Paths are the only thing that can need escaping here.
json_str() {
    local s="$1"
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    s="${s//$'\n'/\\n}"
    s="${s//$'\t'/\\t}"
    s="${s//$'\r'/\\r}"
    printf '"%s"' "$s"
}

# HEAD of the checkout being installed, or nothing. Only when $here is the top of a git work
# tree: a source tarball unpacked inside somebody else's repository must not record that
# repository's HEAD as its own.
checkout_commit() {
    command -v git >/dev/null 2>&1 || return 0
    local top
    top="$(git -C "$here" rev-parse --show-toplevel 2>/dev/null)" || return 0
    [ "$(cd "$top" && pwd -P)" = "$(pwd -P)" ] || return 0
    git -C "$here" rev-parse HEAD 2>/dev/null || true
}

# <state>/install.json: what `eclipse upgrade` and the update notice read. `workspace` is
# recorded rather than derived from the prefix because the two are unrelated: --prefix says
# where the binaries went, not where the sources live. `commit` is null without a checkout.
write_marker() {
    local file="$STATE_DIR/install.json" commit commit_json version_json workspace_json
    commit="$(checkout_commit)"
    if [ -n "$commit" ]; then commit_json="$(json_str "$commit")"; else commit_json="null"; fi
    if [ "$CHANNEL" = "release" ]; then
        # A tarball has no checkout: the version is what identifies it, and what a later upgrade
        # compares the newest tag against.
        commit_json="null"
        workspace_json="null"
        version_json="$(json_str "$RELEASE_VERSION")"
    else
        workspace_json="$(json_str "$here")"
        version_json="$(json_str "$(version)")"
    fi
    if [ "$DRY_RUN" = 1 ]; then
        printf '  would write %s (channel %s, commit %s, version %s)\n' \
            "$file" "$CHANNEL" "${commit:-null}" "${RELEASE_VERSION:-$(version)}"
        return 0
    fi
    mkdir -p "$STATE_DIR"
    local tmp="$file.$$.tmp"
    {
        printf '{\n'
        printf '  "channel": "%s",\n' "$CHANNEL"
        printf '  "prefix": %s,\n' "$(json_str "$PREFIX")"
        printf '  "workspace": %s,\n' "$workspace_json"
        printf '  "commit": %s,\n' "$commit_json"
        printf '  "installed_at": "%s",\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf '  "build": "%s",\n' "$PROFILE"
        printf '  "version": %s\n' "$version_json"
        printf '}\n'
    } > "$tmp"
    mv -f "$tmp" "$file"
    say "  wrote $file"
}

installed_paths() {
    # `.old` is the previous binary a release upgrade kept for a rollback: removing the install
    # means removing it, or a stale executable stays behind with nothing pointing at it.
    printf '%s\n%s\n%s\n%s\n%s\n%s\n' \
        "$BIN_DIR/$NAME" "$BIN_DIR/$WEB" "$BIN_DIR/$GATEWAY" \
        "$BIN_DIR/$NAME.old" "$BIN_DIR/$WEB.old" "$BIN_DIR/$GATEWAY.old"
}

# What is on PATH: a symlink in ~/.local/bin pointing into the root. One directory to keep, and
# `eclipse` still on PATH without anyone adding a new entry to it. A file that is already there
# and is not ours is left alone and named — this script does not overwrite things it did not make.
link_binary() {
    local name="$1" from="$2" to="$3"
    if [ "$from" = "$to" ]; then
        return 0
    fi
    if [ -e "$to" ] && [ ! -L "$to" ]; then
        say "  not linked: $to exists and is not a symlink"
        return 0
    fi
    # A symlink is only ours if it points into this install — the same test `--uninstall` uses
    # before it removes one. A link a dev checkout or a distro package put on PATH is not this
    # script's to re-point, and silently repointing it is how someone's working binary vanishes.
    if [ -L "$to" ]; then
        local existing
        existing="$(readlink -- "$to")"
        case "$existing" in
            "$BIN_DIR"/*) ;;
            *)
                say "  not linked: $to points at $existing, not into $BIN_DIR"
                return 0
                ;;
        esac
    fi
    run mkdir -p "$(dirname -- "$to")"
    run ln -sfn "$from" "$to"
    if [ "$DRY_RUN" = 1 ]; then
        say "  would link $to → $from"
    else
        say "  linked $to → $from"
    fi
}

# A binary is this script's to remove only when the root still looks like one of ours — the same
# marker test `--purge` makes before it deletes the whole tree. A distro package or a
# `cargo install` puts an `eclipse` in `bin/` that this installer never wrote, and
# `--uninstall --prefix /usr/local` deleted all three of them and reported each one as `removed`,
# while the guard that refuses `/usr/local` never ran because it belongs to `--purge` (#1444).
uninstall_target_is_ours() {
    [ -f "$STATE_DIR/install.json" ] || [ -f "$CONFIG_DIR/config.toml" ] || die \
        "--uninstall refuses $BIN_DIR: no state/install.json and no config.toml in $PREFIX, so these binaries are not this installer's. Remove them yourself if you mean it."
}

# `--purge` deletes $PREFIX itself, and the prefix is the whole install root — config, `.env`,
# memory, skills, plugins, profiles, sessions, workspace — not a bin directory. That is what turned
# the documented `--prefix /usr/local` into a system-wide deletion, so a purge has to recognise the
# tree it is about to remove and refuse anything that is not an Eclipse install of ours.
#
# Checked before anything else happens, and on `--dry-run` too: a refused command that still prints
# a simulated deletion of /usr/local would read like it worked.
purge_target_is_ours() {
    case "$PREFIX" in
        /usr | /usr/local | /opt | /etc | /var | /home | /root)
            die "--purge refuses $PREFIX: that is a system directory, not an Eclipse root. Delete it yourself if you mean it." ;;
    esac
    # `$HOME/` against `$PREFIX/*` is also true when the two are equal, which is the worst case.
    case "$HOME/" in
        "$PREFIX"/*)
            die "--purge refuses $PREFIX: it contains \$HOME ($HOME). Delete it yourself if you mean it." ;;
    esac
    [ -f "$STATE_DIR/install.json" ] || [ -f "$CONFIG_DIR/config.toml" ] || die \
        "--purge refuses $PREFIX: no state/install.json and no config.toml there, so it does not look like an Eclipse install. Delete it yourself if you mean it."
}

do_uninstall() {
    if [ "$PURGE" = 1 ]; then
        purge_target_is_ours
    else
        # `--purge` makes this test on its own way to deleting the tree; a plain `--uninstall`
        # deletes binaries, which is just as final for somebody else's copy of them.
        uninstall_target_is_ours
    fi
    step "uninstalling from $BIN_DIR"
    local removed=0 p
    while IFS= read -r p; do
        if [ -e "$p" ]; then
            if [ "$DRY_RUN" = 1 ]; then
                printf '  would remove %s\n' "$p"
            else
                rm -f "$p" && printf '  removed %s\n' "$p"
            fi
            removed=$((removed + 1))
        else
            # The rollback copies are absent on every install that never had a release upgrade;
            # saying so twice is noise, not information.
            case "$p" in
                *.old) ;;
                *) printf '  not installed: %s\n' "$p" ;;
            esac
        fi
    done < <(installed_paths)
    [ "$removed" -gt 0 ] || say "  nothing to remove"

    # The symlinks are ours to take back: a dangling link on PATH is the worst of both worlds.
    for p in "$LINK_DIR/$NAME" "$LINK_DIR/$WEB" "$LINK_DIR/$GATEWAY"; do
        [ -L "$p" ] || continue
        local target
        target="$(readlink -- "$p")"
        case "$target" in
            "$BIN_DIR"/*)
                if [ "$DRY_RUN" = 1 ]; then
                    printf '  would unlink %s\n' "$p"
                else
                    rm -f "$p" && printf '  unlinked %s\n' "$p"
                fi
                ;;
            *) say "  left $p — it points at $target, not into $BIN_DIR" ;;
        esac
    done

    # The marker describes the binaries just removed; leaving it would send `eclipse upgrade`
    # looking for an install that is gone. The cache beside it is derived and disposable.
    for p in "$STATE_DIR/install.json" "$STATE_DIR/update.json"; do
        [ -e "$p" ] || continue
        if [ "$DRY_RUN" = 1 ]; then
            printf '  would remove %s\n' "$p"
        else
            rm -f "$p" && printf '  removed %s\n' "$p"
        fi
    done

    if [ "$PURGE" = 1 ]; then
        step "purging the whole directory"
        # One directory now, so this is one deletion: config, memory, skills, plugins, sessions.
        for d in "$PREFIX"; do
            if [ ! -e "$d" ]; then
                printf '  not present: %s\n' "$d"
                continue
            fi
            printf '  %s contains:\n' "$d"
            du -sh "$d" 2>/dev/null | sed 's/^/    /' || true
            if [ "$DRY_RUN" = 1 ]; then
                printf '  would delete %s\n' "$d"
                continue
            fi
            if [ "$FORCE" = 1 ]; then
                rm -rf "$d"
            else
                printf '  delete the whole prefix %s and everything in it? [y/N] ' "$d"
                read -r answer || answer=""
                case "$answer" in
                    y|Y|yes|YES) rm -rf "$d" ;;
                    *) say "  kept $d" ;;
                esac
            fi
        done
    else
        say ""
        say "Kept: $PREFIX (config, memory, skills, plugins, profiles, sessions, workspace)"
        say "Re-run with --purge to delete it too."
    fi
    say ""
    say "Done. Binaries removed from $BIN_DIR."
}

# `--track develop` follows the branch work lands on, and `eclipse upgrade` refuses a checkout
# that is on any other branch — so the tree is moved onto `develop` now, while a person is
# watching, rather than leaving an install whose first upgrade refuses. Never over edits: a dirty
# tree is a refusal naming the command to run, not a stash.
follow_track_branch() {
    command -v git >/dev/null 2>&1 || die "--track develop needs git: it checks the checkout out onto develop"
    local top cur
    top="$(git -C "$here" rev-parse --show-toplevel 2>/dev/null)" ||
        die "--track develop records a track this checkout cannot follow: $here is not a git checkout"
    [ "$(cd "$top" && pwd -P)" = "$(pwd -P)" ] ||
        die "--track develop needs $here to be the top of its own checkout, not a directory inside another one"
    cur="$(git -C "$here" rev-parse --abbrev-ref HEAD 2>/dev/null || true)"
    if [ "$cur" = "develop" ]; then
        say "  checkout is on develop"
        return 0
    fi
    if [ -n "$(git -C "$here" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
        die "the checkout at $here has local changes on ${cur:-no branch}, and --track develop will not switch over them. Commit or discard them and run this again, or switch yourself: git -C $here switch develop"
    fi
    if git -C "$here" rev-parse --verify --quiet refs/heads/develop >/dev/null; then
        run git -C "$here" switch develop
    elif git -C "$here" rev-parse --verify --quiet refs/remotes/origin/develop >/dev/null; then
        run git -C "$here" switch -c develop --track origin/develop
    else
        die "the checkout at $here has no develop branch to switch to, and no origin/develop to make one from. Run: git -C $here fetch origin develop"
    fi
    if [ "$DRY_RUN" = 1 ]; then
        say "  would switch the checkout from ${cur:-a detached HEAD} to develop"
    else
        say "  switched the checkout from ${cur:-a detached HEAD} to develop"
    fi
}

do_install() {
    local v src
    if [ "$CHANNEL" = "release" ]; then
        v="$RELEASE_VERSION"
    else
        v="$(version)" || true
        [ -n "${v:-}" ] || die "could not read the version from Cargo.toml"
    fi

    step "installing Eclipse $v ($CHANNEL, $PROFILE)"
    if [ "$CHANNEL" = "release" ]; then
        say "  release: $here"
    else
        say "  source:  $here"
    fi
    say "  prefix:  $PREFIX"
    say "  config:  $CONFIG_DIR"
    say "  state:   $STATE_DIR"

    local -a build_flags=()
    if [ "$PROFILE" = "release" ]; then
        build_flags=(--release)
    fi
    if [ "$CHANNEL" = "release" ]; then
        say "  a release tarball: installing the binaries it ships, not building anything"
    elif [ "$DRY_RUN" = 1 ]; then
        say "  would run: cargo build ${build_flags[*]-} --locked -p eclipse-cli -p eclipse-web -p eclipse-gateway"
    elif [ "$SKIP_BUILD" = 0 ]; then
        command -v cargo >/dev/null 2>&1 || die "cargo not found: install Rust from https://rustup.rs (or re-run with --no-build to install a build you already have)"
        # A rustup with no default toolchain answers every command with an error that does not
        # say what to do. Ask it once, here, so the answer is one line instead of a stack of them.
        if ! cargo --version >/dev/null 2>&1; then
            die "cargo is installed but has no toolchain to run — run: rustup default stable"
        fi
        step "building (cargo build $PROFILE)"
        cargo build ${build_flags[@]+"${build_flags[@]}"} --locked -p eclipse-cli -p eclipse-web -p eclipse-gateway
    else
        say "  --no-build: using whatever is already in target/$PROFILE"
    fi

    if [ "$CHANNEL" = "release" ]; then
        src="$here"
    else
        src="$here/target/$PROFILE"
    fi
    [ "$DRY_RUN" = 1 ] || {
        [ -x "$src/$NAME" ] || die "build produced no $src/$NAME"
        [ -x "$src/$WEB" ] || die "build produced no $src/$WEB"
        [ -x "$src/$GATEWAY" ] || die "build produced no $src/$GATEWAY"
    }

    step "installing binaries into $BIN_DIR"
    run mkdir -p "$BIN_DIR"
    run install -m 0755 "$src/$NAME" "$BIN_DIR/$NAME"
    run install -m 0755 "$src/$WEB" "$BIN_DIR/$WEB"
    run install -m 0755 "$src/$GATEWAY" "$BIN_DIR/$GATEWAY"
    step "linking into $LINK_DIR"
    link_binary "$NAME" "$BIN_DIR/$NAME" "$LINK_DIR/$NAME"
    link_binary "$WEB" "$BIN_DIR/$WEB" "$LINK_DIR/$WEB"
    link_binary "$GATEWAY" "$BIN_DIR/$GATEWAY" "$LINK_DIR/$GATEWAY"

    # The shipped provider profiles: the wire shape and the reasoning levels each backend takes,
    # as editable manifests rather than code. Never overwritten — an install that quietly replaced
    # a file somebody tuned is worse than one that ships nothing.
    step "provider profiles"
    profiles="$here/plugins"
    if [ -d "$profiles" ]; then
        while IFS= read -r manifest; do
            dir="$(dirname "$manifest")"
            name="$(basename "$dir")"
            to="$CONFIG_DIR/plugins/$name"
            if [ -e "$to/plugin.toml" ]; then
                say "  kept $to/plugin.toml (it is yours to edit)"
            else
                run mkdir -p "$to"
                run cp "$manifest" "$to/plugin.toml"
                [ "$DRY_RUN" = 1 ] || say "  wrote $to/plugin.toml"
            fi
        done <<EOF
$(find "$profiles" -mindepth 2 -maxdepth 2 -name plugin.toml | sort)
EOF
    else
        say "  no shipped profiles in $profiles"
    fi

    # What a fresh install knows about itself before its first prompt: where things live, which
    # tool for what, and how to prove a change instead of assuming it. An install with no skills
    # makes its model rediscover all of it every session — and write the rediscovery, occasionally
    # wrong, into MEMORY.md. Copied only where nothing is there, for the same reason as the
    # profiles: a skill somebody has edited is theirs.
    step "skills"
    shipped="$here/skills"
    if [ -d "$shipped" ]; then
        while IFS= read -r src; do
            name="$(basename "$(dirname "$src")")"
            to="$CONFIG_DIR/skills/$name"
            if [ -e "$to/SKILL.md" ]; then
                say "  kept $to/SKILL.md (it is yours to edit)"
            else
                run mkdir -p "$to"
                run cp "$src" "$to/SKILL.md"
                [ "$DRY_RUN" = 1 ] || say "  wrote $to/SKILL.md"
            fi
        done <<EOF
$(find "$shipped" -mindepth 2 -maxdepth 2 -name SKILL.md | sort)
EOF
    else
        say "  no shipped skills in $shipped"
    fi

    step "config"
    if [ "$UPGRADE" = 1 ]; then
        say "  --upgrade: config and sessions are not touched"
    elif [ -e "$CONFIG_DIR/config.toml" ]; then
        say "  existing config kept: $CONFIG_DIR/config.toml"
    else
        run mkdir -p "$CONFIG_DIR"
        # The starter, not the wizard: a script (or --dry-run) cannot answer questions, and
        # `eclipse setup` fills this same file in interactively right after.
        if [ "$DRY_RUN" = 1 ]; then
            say "  would run: $BIN_DIR/$NAME config init"
        else
            ECLIPSE_HOME="$PREFIX" "$BIN_DIR/$NAME" config init
        fi
    fi
    # The manual, beside the config — `config init` writes it on a fresh install, and an install that
    # already had a config gets it here. Two files, two readers: the html page for a person,
    # `configuration.txt` for the agent, which should not have to strip tags or run a program to read
    # the documentation for that program. `--upgrade` skips it: `eclipse upgrade` refreshes the manual
    # itself once the new binary is in place, and that is the build the manual has to describe.
    if [ "$UPGRADE" = 1 ]; then
        :
    elif [ "$DRY_RUN" = 1 ]; then
        say "  would run: $BIN_DIR/$NAME config docs"
    elif [ -e "$CONFIG_DIR/config.toml" ]; then
        if ECLIPSE_HOME="$PREFIX" "$BIN_DIR/$NAME" config docs >/dev/null 2>&1; then
            say "  manual: $CONFIG_DIR/docs/configuration.html and configuration.txt"
        else
            say "  could not write the manual beside $CONFIG_DIR/config.toml"
        fi
    fi

    step "recording the install"
    write_marker

    # The track is a config key, so it is written where the config is: an install that records it
    # in this run is one whose first `eclipse upgrade` already follows the branch it was built
    # from, rather than something to hand-edit after reading the docs.
    if [ -n "$TRACK" ]; then
        step "update track"
        if [ "$DRY_RUN" = 1 ]; then
            say "  would run: $BIN_DIR/$NAME config set update.track $TRACK"
        else
            ECLIPSE_HOME="$PREFIX" "$BIN_DIR/$NAME" config set update.track "$TRACK"
            say "  [update] track = \"$TRACK\" in $CONFIG_DIR/config.toml"
        fi
    fi

    step "done"
    if [ "$DRY_RUN" = 1 ]; then
        say "  would install $NAME $v"
    else
        say "  $("$BIN_DIR/$NAME" --version 2>/dev/null || echo "$NAME $v")"
    fi
    # An upgrade is not a first run: no PATH lecture, no "next steps". `--with-timer` is not
    # ignored on the way out, though: it used to return here and leave the flag doing nothing,
    # which reads as "installed the timer" when no timer was installed.
    if [ "$UPGRADE" = 1 ]; then
        if [ "$WITH_TIMER" = 1 ]; then
            say ""
            step "scheduled prompts (--with-timer)"
            run "$PREFIX/bin/$NAME" cron install-timer
        fi
        return 0
    fi
    case ":$PATH:" in
        *":$LINK_DIR:"*) ;;
        *) say ""
           say "  $LINK_DIR is not on your PATH. Add it:"
           say "    echo 'export PATH=\"$LINK_DIR:\$PATH\"' >> ~/.profile" ;;
    esac
    if [ "$WITH_TIMER" = 1 ]; then
        say ""
        step "scheduled prompts (--with-timer)"
        run "$PREFIX/bin/$NAME" cron install-timer
    fi
    say ""
    say "Next:"
    say "  1. $NAME setup     # server, model, key, tools, dashboard (asks; or just run $NAME)"
    say "  2. $NAME           # full-screen interface"
    say "  3. $NAME-web       # dashboard on http://127.0.0.1:8787"
    say ""
    say "  Everything lives in $PREFIX — config.toml, .env, memory/, skills/, plugins/,"
    say "  profiles/, workspace/ and state/ (sessions). Move or back up that one directory."
}

if [ "$ACTION" = "uninstall" ]; then
    do_uninstall
else
    if [ "$TRACK" = "develop" ]; then
        step "update track: develop"
        follow_track_branch
    fi
    do_install
fi
