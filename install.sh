#!/usr/bin/env bash
# Eclipse installer: build from source and put the binaries on your PATH, or remove them.
#
#   ./install.sh                        # install into ~/.local
#   ./install.sh --prefix /usr/local    # install elsewhere (needs write access)
#   ./install.sh --uninstall            # remove the binaries, keep config and sessions
#   ./install.sh --uninstall --purge    # remove those too
#
# Every install records itself in $XDG_STATE_HOME/eclipse/install.json (which checkout it was
# built from, where the binaries went, at which commit); `eclipse upgrade` reads that file to
# know what to rebuild and where. --uninstall removes it with the binaries.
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
PREFIX="${ECLIPSE_PREFIX:-$HOME/.local}"
ACTION="install"
PURGE=0
DRY_RUN=0
FORCE=0
PROFILE="release"
SKIP_BUILD=0
UPGRADE=0

usage() {
    cat <<'EOF'
Usage: ./install.sh [options]

  --prefix DIR     install into DIR/bin (default: $ECLIPSE_PREFIX or ~/.local)
  --uninstall      remove the installed binaries
  --purge          with --uninstall: also delete the config and state directories
  --debug          install the debug build instead of release
  --no-build       do not run cargo; install whatever is already in target/ (so after a
                   `git pull` it installs the OLD build; omit it to rebuild first)
  --upgrade        refresh an existing install: build, replace the binaries, rewrite
                   install.json. Never creates a config; prints no first-run hints.
                   This is what `eclipse upgrade` runs.
  --dry-run        print what would happen, change nothing
  --force          do not ask before deleting (for --purge)
  -h, --help       this text

Config lives in  $XDG_CONFIG_HOME/eclipse   (default ~/.config/eclipse)
State lives in   $XDG_STATE_HOME/eclipse    (default ~/.local/state/eclipse)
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
BIN_DIR="$PREFIX/bin"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"
CONFIG_DIR="$CONFIG_HOME/$NAME"
STATE_DIR="$STATE_HOME/$NAME"

here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
cd "$here"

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
    local file="$STATE_DIR/install.json" commit commit_json
    commit="$(checkout_commit)"
    if [ -n "$commit" ]; then commit_json="$(json_str "$commit")"; else commit_json="null"; fi
    if [ "$DRY_RUN" = 1 ]; then
        printf '  would write %s (channel source, commit %s)\n' "$file" "${commit:-null}"
        return 0
    fi
    mkdir -p "$STATE_DIR"
    local tmp="$file.$$.tmp"
    {
        printf '{\n'
        printf '  "channel": "source",\n'
        printf '  "prefix": %s,\n' "$(json_str "$PREFIX")"
        printf '  "workspace": %s,\n' "$(json_str "$here")"
        printf '  "commit": %s,\n' "$commit_json"
        printf '  "installed_at": "%s",\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        printf '  "build": "%s"\n' "$PROFILE"
        printf '}\n'
    } > "$tmp"
    mv -f "$tmp" "$file"
    say "  wrote $file"
}

installed_paths() {
    printf '%s\n%s\n' "$BIN_DIR/$NAME" "$BIN_DIR/$WEB"
}

do_uninstall() {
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
            printf '  not installed: %s\n' "$p"
        fi
    done < <(installed_paths)
    [ "$removed" -gt 0 ] || say "  nothing to remove"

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
        step "purging config and state"
        for d in "$CONFIG_DIR" "$STATE_DIR"; do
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
                printf '  delete %s and everything in it? [y/N] ' "$d"
                read -r answer || answer=""
                case "$answer" in
                    y|Y|yes|YES) rm -rf "$d" ;;
                    *) say "  kept $d" ;;
                esac
            fi
        done
    else
        say ""
        say "Kept: $CONFIG_DIR (config, plugins, profiles)"
        say "      $STATE_DIR (sessions, history)"
        say "Re-run with --purge to delete those too."
    fi
    say ""
    say "Done. Binaries removed from $BIN_DIR."
}

do_install() {
    local v
    v="$(version)" || true
    [ -n "${v:-}" ] || die "could not read the version from Cargo.toml"

    step "installing Eclipse $v ($PROFILE)"
    say "  source:  $here"
    say "  prefix:  $PREFIX"
    say "  config:  $CONFIG_DIR"
    say "  state:   $STATE_DIR"

    local -a build_flags=()
    if [ "$PROFILE" = "release" ]; then
        build_flags=(--release)
    fi
    if [ "$DRY_RUN" = 1 ]; then
        say "  would run: cargo build ${build_flags[*]-} --locked -p eclipse-cli -p eclipse-web"
    elif [ "$SKIP_BUILD" = 0 ]; then
        command -v cargo >/dev/null 2>&1 || die "cargo not found: install Rust from https://rustup.rs"
        step "building (cargo build $PROFILE)"
        cargo build ${build_flags[@]+"${build_flags[@]}"} --locked -p eclipse-cli -p eclipse-web
    else
        say "  --no-build: using whatever is already in target/$PROFILE"
    fi

    local src="$here/target/$PROFILE"
    [ "$DRY_RUN" = 1 ] || {
        [ -x "$src/$NAME" ] || die "build produced no $src/$NAME"
        [ -x "$src/$WEB" ] || die "build produced no $src/$WEB"
    }

    step "installing binaries into $BIN_DIR"
    run mkdir -p "$BIN_DIR"
    run install -m 0755 "$src/$NAME" "$BIN_DIR/$NAME"
    run install -m 0755 "$src/$WEB" "$BIN_DIR/$WEB"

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
            XDG_CONFIG_HOME="$CONFIG_HOME" XDG_STATE_HOME="$STATE_HOME" \
                "$BIN_DIR/$NAME" config init
        fi
    fi

    step "recording the install"
    write_marker

    step "done"
    if [ "$DRY_RUN" = 1 ]; then
        say "  would install $NAME $v"
    else
        say "  $("$BIN_DIR/$NAME" --version 2>/dev/null || echo "$NAME $v")"
    fi
    # An upgrade is not a first run: no PATH lecture, no "next steps".
    [ "$UPGRADE" = 0 ] || return 0
    case ":$PATH:" in
        *":$BIN_DIR:"*) ;;
        *) say ""
           say "  $BIN_DIR is not on your PATH. Add it:"
           say "    echo 'export PATH=\"$BIN_DIR:\$PATH\"' >> ~/.profile" ;;
    esac
    say ""
    say "Next:"
    say "  1. $NAME setup     # server, model, key, tools, dashboard (asks; or just run $NAME)"
    say "  2. $NAME           # full-screen interface"
    say "  3. $NAME-web       # dashboard on http://127.0.0.1:8787"
}

if [ "$ACTION" = "uninstall" ]; then
    do_uninstall
else
    do_install
fi
