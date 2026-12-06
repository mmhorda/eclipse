#!/bin/sh
# Every `eclipse <group> <verb>` a message prints has to name a subcommand that exists.
#
# `mcp auth` was printed for a whole release while `McpCmd` had no `auth` (#992), and nothing caught
# it: clap accepts any text in a message, and the enum that decides what exists was never compared
# with the words the code tells a person to type. This is that comparison. It is a grep, so it costs
# nothing, and `verify.sh` runs it so it fires locally and in CI.
#
# A group is one line at the bottom: the printed word and the `XxxCmd` enum it must match.
set -eu
cd "$(dirname "$0")/.."

main=crates/eclipse-cli/src/main.rs
failed=0

# The subcommands of one group, read from the enum clap derives them from: `Name {` or `Name,` at one
# indent, kebab-cased the way clap spells the verb (`SelfTest` -> `self-test`).
verbs() {
    # `mcp` -> `McpCmd`: the printed word is lower case, the enum is not.
    prefix=$(printf '%s' "$1" | cut -c1 | tr 'a-z' 'A-Z')$(printf '%s' "$1" | cut -c2-)
    awk -v want="${prefix}Cmd" '
        $1 == "enum" && $2 == want { inside = 1; next }
        inside && $1 == "}" { exit }
        inside && $0 ~ /^[[:space:]]+[A-Z][A-Za-z0-9]*/ {
            name = $1
            sub(/[({,].*/, "", name)
            print name
        }
    ' "$main" | sed -E 's/([a-z0-9])([A-Z])/\1-\2/g' | tr 'A-Z' 'a-z'
}

check() {
    group=$1
    have=$(verbs "$group")
    if [ -z "$have" ]; then
        printf 'check-command-words: no `enum %sCmd` in %s\n' "$group" "$main" >&2
        exit 1
    fi
    # Prose that happens to name a command is not a promise; a printed instruction is. Both look the
    # same to a grep, so the rule is the strict one: any word this build prints after
    # `eclipse <group>` has to exist.
    words=$(grep -rhoE "eclipse $group [a-z][a-z0-9-]*" crates/ --include='*.rs' |
        sed -E "s/^eclipse $group //" | sort -u)
    for word in $words; do
        if ! printf '%s\n' "$have" | grep -qx -- "$word"; then
            printf '  eclipse %s %s — printed, but `%s` has no such subcommand\n' \
                "$group" "$word" "$group" >&2
            failed=1
        fi
    done
}

check mcp
check config

if [ "$failed" -ne 0 ]; then
    printf 'a message names a command that does not exist: the printed text and the subcommand\n' >&2
    printf 'enum disagree, so following it is a dead end.\n' >&2
    exit 1
fi
printf 'every printed command name is a subcommand (mcp, config)\n'
