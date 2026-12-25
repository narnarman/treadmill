#!/usr/bin/env bash
# Tries a treadmill binary on this machine: a campaign on a new repository,
# with stand-in agents, gets one change merged. Nothing here calls a model
# or the network. Needs git, a shell and nothing else.
#
#   packaging/smoke.sh [BINARY]      default: treadmill, from the PATH

set -euo pipefail

bin=$(command -v "${1:-treadmill}") || { echo "smoke: no ${1:-treadmill} here" >&2; exit 2; }
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
agents=$(cd "$(dirname "$0")/../tests/agents" && pwd)
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT

export GIT_AUTHOR_NAME=smoke GIT_AUTHOR_EMAIL=smoke@example.invalid
export GIT_COMMITTER_NAME=smoke GIT_COMMITTER_EMAIL=smoke@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export TREADMILL_STATE_DIR="$dir/state"
unset TREADMILL_CAMPAIGN TREADMILL_WEBHOOK_URL NOTIFY_SOCKET || true

"$bin" --version
mkdir -p "$dir/seed/.treadmill" "$dir/seed/src"
cat > "$dir/seed/treadmill.toml" <<TOML
version = 1

[campaign]
name = "smoke"

[merge]
mode = "auto"

[executor.agent]
kind = "command"
argv = ["/bin/sh", "$agents/good.sh"]

[[gate]]
name = "build"
run = "! grep -rq BROKEN src"
TOML
echo "Keep adding small pieces of work." > "$dir/seed/.treadmill/MISSION.md"
echo "the first file" > "$dir/seed/src/first.txt"
git -C "$dir/seed" init -q .
git -C "$dir/seed" symbolic-ref HEAD refs/heads/main
git -C "$dir/seed" add -A
git -C "$dir/seed" commit -q -m seed
git clone -q --bare "$dir/seed" "$dir/remote.git"

"$bin" init --campaign smoke --mission "Keep adding small pieces of work." --repo "$dir/remote.git"
"$bin" doctor
"$bin" tick --max-iterations 1
"$bin" ledger verify
git -C "$dir/remote.git" show main:src/task-000001.txt
echo "smoke: one change was built, judged and merged"
