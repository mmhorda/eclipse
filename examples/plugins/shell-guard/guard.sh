#!/bin/sh
# A `before_tool` guard for `shell`: the agent's own rules are policies, this is yours.
#
# Input: one JSON object on stdin ({"event","tool","arguments","workspace","profile"}).
# Output: exit 0 to allow the call; anything else refuses it and stderr is the reason the
# model is given.
payload=$(cat)

refuse() {
    printf '%s\n' "$1" >&2
    exit 1
}

case "$payload" in
    *"rm -rf"* | *"rm -fr"*) refuse "refusing a recursive delete; ask the user to run it themselves" ;;
    *"git push"*)            refuse "this workspace does not push; commit locally instead" ;;
    *"> /dev/sd"*)           refuse "refusing to write to a raw device" ;;
esac

exit 0
