#!/bin/sh
# The one definition of "green".
#
# CI runs this, and so does anyone working on the tree. It exists because the same four commands
# were written out in three places — the workflow, the contributor notes and a person's shell
# history — which is three chances for them to drift apart and one of them to be wrong.
#
#   ./verify.sh                  everything
#   CARGO_NET_OFFLINE=1 ./verify.sh   ditto, without touching the network
#
# The exit status is the answer: 0 means every step passed, anything else means the named step
# failed. Nothing here is clever on purpose — a check that needs explaining is a check nobody
# runs.
set -eu

cd "$(dirname "$0")"

step() {
    printf '\n== %s ==\n' "$1"
}

# rustfmt and clippy are the two steps whose absence is invisible until review, so they are
# first: failing the style gate after a four-minute test run wastes the four minutes.
# The cheapest check first: a message that tells a person to run a command this build does not
# have is a sentence they cannot follow, and a grep is all it takes to catch one (#992, #1008).
step "printed command names"
sh scripts/check-command-words.sh

step "format"
cargo fmt --all -- --check

step "clippy (warnings are errors)"
cargo clippy --workspace --all-targets --locked -- -D warnings

# CI separates build from test; keeping the split here means a compile error reads as a compile
# error rather than as a wall of failing tests.
step "build"
cargo build --workspace --locked

step "tests"
cargo test --workspace --locked

printf '\n== ok ==\nall checks passed\n'
