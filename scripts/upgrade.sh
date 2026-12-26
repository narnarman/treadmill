#!/usr/bin/env bash
# Checks that this version of the engine carries on with what another one
# left behind. The agents are stand-ins. Nothing here calls a model or the
# network.
#
#   scripts/upgrade.sh --old PATH [--new PATH] [--dir DIR]
#
#   --old   the binary of the version that is replaced.
#   --new   the binary that replaces it. Default: target/release/treadmill
#           beside this script, which `cargo build --release` makes.
#   --dir   where to work. Default: a new directory under /tmp. It is kept,
#           for looking at afterwards.
#
# For each moment below, the old version finishes two iterations and is
# killed with SIGKILL in the third. The new one then has to accept the
# ledger, finish that iteration without starting it again, do one more,
# and leave a ledger that verifies:
#
#   plan, build, feedback   while the agent of that phase is at work
#   gate                    while a gate runs
#
# In one more campaign the old version has made a change that waits for a
# person. The person merges it, and the new version has to see that and go
# on to the next.
#
# It ends with 0 when every campaign carried on, and with 1 when not.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
old=
new="$here/../target/release/treadmill"
dir=

while [ $# -gt 0 ]; do
    case "$1" in
        --old) old=$2; shift 2 ;;
        --new) new=$2; shift 2 ;;
        --dir) dir=$2; shift 2 ;;
        -h|--help) sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "upgrade: unknown argument $1" >&2; exit 2 ;;
    esac
done
[ -n "$old" ] || { echo "upgrade: --old is required" >&2; exit 2; }
for bin in "$old" "$new"; do
    [ -x "$bin" ] || { echo "upgrade: $bin is not there" >&2; exit 2; }
done
old=$(cd "$(dirname "$old")" && pwd)/$(basename "$old")
new=$(cd "$(dirname "$new")" && pwd)/$(basename "$new")
agents=$(cd "$here/../tests/agents" && pwd)
[ -n "$dir" ] || dir=$(mktemp -d /tmp/treadmill-upgrade.XXXXXX)
mkdir -p "$dir"
dir=$(cd "$dir" && pwd)

export GIT_AUTHOR_NAME=upgrade GIT_AUTHOR_EMAIL=upgrade@example.invalid
export GIT_COMMITTER_NAME=upgrade GIT_COMMITTER_EMAIL=upgrade@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
unset TREADMILL_WEBHOOK_URL NOTIFY_SOCKET WATCHDOG_USEC || true

failed=0
fail() {
    echo "FAILED  $1: $2"
    failed=1
}

# Makes the project and the campaign $1, which merges in the mode $2, with
# the old version. An agent or a gate that finds the file `hold` with its
# own name in it says so in `held` and stops there.
make_campaign() {
    local at="$dir/$1"
    mkdir -p "$at/seed/.treadmill" "$at/seed/src"
    cat > "$at/hold.sh" <<SH
if [ "\$(cat "$at/hold" 2>/dev/null)" = "\$1" ]; then
    rm "$at/hold"
    echo "\$1" > "$at/held"
    sleep 30
fi
SH
    cat > "$at/seed/treadmill.toml" <<TOML
version = 1

[campaign]
name = "upgrade"

[merge]
mode = "$2"

[executor.agent]
kind = "command"
argv = ["/bin/sh", "-c", "/bin/sh $at/hold.sh \$TREADMILL_PHASE; exec /bin/sh $agents/good.sh"]

[[gate]]
name = "build"
run = "/bin/sh $at/hold.sh gate; ! grep -rq BROKEN src"
TOML
    echo "Keep adding small pieces of work." > "$at/seed/.treadmill/MISSION.md"
    echo "the first file" > "$at/seed/src/first.txt"
    git -C "$at/seed" init -q .
    git -C "$at/seed" symbolic-ref HEAD refs/heads/main
    git -C "$at/seed" add -A
    git -C "$at/seed" commit -q -m seed
    git clone -q --bare "$at/seed" "$at/remote.git"
    export TREADMILL_STATE_DIR="$at/state"
    "$old" init --campaign upgrade --mission "Keep adding small pieces of work." \
        --repo "$at/remote.git" > /dev/null
}

# What became of the iterations, one word for each.
outcomes() {
    "$new" history --json |
        grep -o '"outcome": *"[a-z]*"' | sed 's/.*"\([a-z]*\)"$/\1/' | tr '\n' ' '
}

# How many iterations were started, by the journal itself.
started() {
    cat "$TREADMILL_STATE_DIR"/ledger/*.jsonl | grep -c '"iteration.started"'
}

# The new version takes the campaign $1 over and does $2 iterations more.
# Afterwards the iterations are to have ended as $3 says, one word for each.
take_over() {
    local at="$dir/$1" ended
    if ! "$new" ledger verify > "$at/verify-before.log" 2>&1; then
        fail "$1" "the new version refuses the ledger: $(tail -n 1 "$at/verify-before.log")"
        return
    fi
    if ! "$new" status > "$at/status.log" 2>&1; then
        fail "$1" "status: $(tail -n 1 "$at/status.log")"
        return
    fi
    if ! timeout 120 "$new" tick --max-iterations "$2" > "$at/new.log" 2>&1; then
        fail "$1" "tick: $(tail -n 1 "$at/new.log")"
        return
    fi
    if ! "$new" ledger verify > "$at/verify-after.log" 2>&1; then
        fail "$1" "the ledger does not verify afterwards"
        return
    fi
    ended=$(outcomes)
    if [ "$ended" != "$3 " ] || [ "$(started)" != "$(wc -w <<< "$3")" ]; then
        fail "$1" "expected $3; $(started) were started, and they ended as: $ended"
        return
    fi
    echo "ok      $1"
}

echo "from    $("$old" --version)"
echo "to      $("$new" --version)"
echo "in      $dir"

for moment in plan build gate feedback; do
    make_campaign "$moment" auto
    at="$dir/$moment"
    "$old" tick --max-iterations 2 > "$at/old.log" 2>&1
    echo "$moment" > "$at/hold"
    "$old" tick --max-iterations 1 >> "$at/old.log" 2>&1 &
    engine=$!
    for _ in $(seq 300); do
        [ ! -e "$at/held" ] || break
        sleep 0.1
    done
    [ -e "$at/held" ] || fail "$moment" "the old version never got there"
    kill -KILL "$engine" 2> /dev/null || true
    wait "$engine" 2> /dev/null || true
    take_over "$moment" 2 "merged merged merged merged"
done

make_campaign review review
at="$dir/review"
"$old" tick > "$at/old.log" 2>&1
change=$(find "$at/state/forge/changes" -name '*.json' | wc -l)
if [ "$change" != 1 ]; then
    fail review "the old version left $change changes open"
else
    git -C "$at/seed" fetch -q "$at/remote.git" 'refs/heads/treadmill/*:refs/heads/treadmill/*'
    git -C "$at/seed" merge -q --no-ff -m "a person merges" treadmill/i000001
    git -C "$at/seed" push -q "$at/remote.git" main
    take_over review 1 "escalated escalated"
fi

exit "$failed"
