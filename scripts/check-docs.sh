#!/usr/bin/env bash
# Runs the commands the documents tell people to type, so that they do not
# rot: the walk through in tests/agents/README.md, and every toml example of
# the English README through `treadmill config check`.
#
#   scripts/check-docs.sh
#
# Works in a temporary directory. Uses no model and no network.

set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export GIT_AUTHOR_NAME=docs GIT_AUTHOR_EMAIL=docs@example.invalid
export GIT_COMMITTER_NAME=docs GIT_COMMITTER_EMAIL=docs@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null
# The walk through names target/debug.
unset CARGO_TARGET_DIR TREADMILL_STATE_DIR TREADMILL_CAMPAIGN TREADMILL_WEBHOOK_URL || true

# The blocks of language $1 in the section of file $3 that starts with
# heading $2 (all of the file if that is empty).
blocks() {
    awk -v lang="$1" -v head="$2" '
        head != "" && index($0, "## ") == 1 { inside = ($0 == head) }
        head == "" { inside = 1 }
        !inside { next }
        $0 == "```" lang { block = 1; next }
        $0 == "```" { block = 0; next }
        block { print }
    ' "$3"
}

echo "check-docs: the walk through of tests/agents/README.md"
blocks sh "## 손으로 돌려 보기" "$root/tests/agents/README.md" | sed "s#/tmp/demo#$work/demo#g" > "$work/walk.sh"
grep -q "treadmill tick" "$work/walk.sh" || { echo "check-docs: the commands are gone" >&2; exit 1; }
(cd "$root" && bash -euo pipefail "$work/walk.sh")
merged=$(git -C "$work/demo/remote.git" rev-list --count main)
[ "$merged" -eq 4 ] || { echo "check-docs: main has $merged commits, not the seed and 3" >&2; exit 1; }

echo "check-docs: the configuration in README.en.md"
blocks toml "" "$root/README.en.md" > "$work/treadmill.toml"
"$root/target/debug/treadmill" config check --config "$work/treadmill.toml"
echo "check-docs: ok"
