#!/usr/bin/env bash
# Measures how many iterations a campaign gets done with one lane, two
# lanes and so on. The engine, the repository and the lanes are the real
# ones; the agents are stand-ins that sleep for as long as they are told
# and then do their work. Nothing here calls a model or the network.
#
#   scripts/throughput.sh [--lanes "1 2 4"] [--plan S] [--build S]
#                         [--feedback S] [--gate S] [--rounds COUNT]
#                         [--at-once COUNT] [--dir DIR] [--bin PATH]
#
#   --lanes     the numbers of lanes to measure. Default "1 2 3 4 6 8".
#   --plan, --build, --feedback
#               how long an agent takes in that phase, in seconds.
#               Default 1, 10 and 1.
#   --gate      how long the gate takes, in seconds. Default 0.5.
#   --rounds    how many iterations each lane gets on average. Default 6.
#   --at-once   how many measurements run at the same time. The agents
#               only sleep, so more than one is fine as long as the
#               machine is not busy. Default 2.
#   --dir       where to work. Default: a new directory under /tmp. It is
#               kept, for looking at afterwards.
#   --bin       the treadmill binary. Default: target/release/treadmill
#               beside this script, which `cargo build --release` makes.
#
# It prints a line for each number of lanes: iterations an hour, how many
# times that is what the first number of lanes got done, and for which
# share of the time somebody was planning and somebody was in the feedback
# phase. Of each of these there is never more than one: when a share comes
# near 100%, more lanes do not help any more. The beginning, until as many
# iterations have ended as there are lanes, is not counted.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
lanes="1 2 3 4 6 8"
plan=1
build=10
feedback=1
gate=0.5
rounds=6
at_once=2
dir=
bin="$here/../target/release/treadmill"

while [ $# -gt 0 ]; do
    case "$1" in
        --lanes) lanes=$2; shift 2 ;;
        --plan) plan=$2; shift 2 ;;
        --build) build=$2; shift 2 ;;
        --feedback) feedback=$2; shift 2 ;;
        --gate) gate=$2; shift 2 ;;
        --rounds) rounds=$2; shift 2 ;;
        --at-once) at_once=$2; shift 2 ;;
        --dir) dir=$2; shift 2 ;;
        --bin) bin=$2; shift 2 ;;
        -h|--help) sed -n '2,33p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "throughput: unknown argument $1" >&2; exit 2 ;;
    esac
done
[ -x "$bin" ] || { echo "throughput: $bin is not there; run cargo build --release" >&2; exit 2; }
[ "$rounds" -ge 2 ] || { echo "throughput: --rounds is at least 2" >&2; exit 2; }
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
agents=$(cd "$here/../tests/agents" && pwd)
[ -n "$dir" ] || dir=$(mktemp -d /tmp/treadmill-throughput.XXXXXX)
mkdir -p "$dir"
dir=$(cd "$dir" && pwd)

export GIT_AUTHOR_NAME=throughput GIT_AUTHOR_EMAIL=throughput@example.invalid
export GIT_COMMITTER_NAME=throughput GIT_COMMITTER_EMAIL=throughput@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
unset TREADMILL_STATE_DIR TREADMILL_CAMPAIGN TREADMILL_WEBHOOK_URL NOTIFY_SOCKET || true

cat > "$dir/agent.sh" <<SH
#!/bin/sh
case \$TREADMILL_PHASE in
    plan) sleep $plan ;;
    build) sleep $build ;;
    feedback) sleep $feedback ;;
esac
exec /bin/sh "$agents/good.sh"
SH

# One campaign with \$1 lanes, from its first iteration to its last.
measure() {
    local count=$1 at="$dir/lanes-$1"
    mkdir -p "$at/seed/.treadmill" "$at/seed/src"
    cat > "$at/seed/treadmill.toml" <<TOML
version = 1

[campaign]
name = "lanes-$count"

[loop]
lanes = $count

[merge]
mode = "auto"

[executor.agent]
kind = "command"
argv = ["/bin/sh", "$dir/agent.sh"]

[[gate]]
name = "build"
run = "sleep $gate; ! grep -rq BROKEN src"
TOML
    echo "Keep adding small pieces of work." > "$at/seed/.treadmill/MISSION.md"
    echo "the first file" > "$at/seed/src/first.txt"
    git -C "$at/seed" init -q .
    git -C "$at/seed" symbolic-ref HEAD refs/heads/main
    git -C "$at/seed" add -A
    git -C "$at/seed" commit -q -m seed
    git clone -q --bare "$at/seed" "$at/remote.git"
    "$bin" init --campaign "lanes-$count" --state-dir "$at/state" \
        --mission "Keep adding small pieces of work." --repo "$at/remote.git" > /dev/null
    "$bin" run --state-dir "$at/state" --poll 1s \
        --max-iterations $((count * rounds)) > "$at/engine.log" 2>&1
}

# Each is waited for by its number, the oldest first: `wait -n` may pass
# over one that ended while nobody was waiting.
pids=()
for count in $lanes; do
    if [ "${#pids[@]}" -ge "$at_once" ]; then
        wait "${pids[0]}"
        pids=("${pids[@]:1}")
    fi
    measure "$count" &
    pids+=("$!")
done
for pid in "${pids[@]}"; do
    wait "$pid"
done

# Reads a journal. Phases of one kind never overlap, so their lengths can
# be added up.
read_journal() {
    cat "$1"/state/ledger/*.jsonl | awk -v lanes="$2" '
        function text(name,    at) {
            at = index($0, "\"" name "\":\"")
            if (!at) return ""
            at = substr($0, at + length(name) + 4)
            return substr(at, 1, index(at, "\"") - 1)
        }
        function seconds(ts,    day) {
            day = substr(ts, 9, 2) * 86400
            return day + substr(ts, 12, 2) * 3600 + substr(ts, 15, 2) * 60 + substr(ts, 18, length(ts) - 18)
        }
        { kind = text("kind"); now = seconds(text("ts")); phase = text("phase") }
        kind == "phase.started" || kind == "phase.resumed" { began[phase] = now }
        kind == "phase.finished" || kind == "phase.suspended" {
            if (counting) {
                from = began[phase] > first ? began[phase] : first
                busy[phase] += now - from
            }
        }
        kind == "iteration.finished" {
            ended++
            if (text("outcome") == "merged") merged++
            if (ended == lanes) { first = now; counting = 1 }
            last = now
        }
        END {
            span = last - first
            if (span <= 0) exit 1
            printf "%.1f %.0f %.0f %d %d\n", (ended - lanes) * 3600 / span,
                busy["plan"] * 100 / span, busy["feedback"] * 100 / span, merged, ended
        }'
}

echo "plan ${plan}s, build ${build}s, feedback ${feedback}s, gate ${gate}s; $dir"
printf '%5s %12s %7s %9s %13s %7s\n' lanes per_hour times planning in_feedback merged
echo "lanes,per_hour,times,planning_percent,feedback_percent,merged,iterations" > "$dir/throughput.csv"
one=
for count in $lanes; do
    result=$(read_journal "$dir/lanes-$count" "$count")
    read -r rate planning merging merged ended <<< "$result"
    [ -n "$one" ] || one=$rate
    times=$(awk -v rate="$rate" -v one="$one" 'BEGIN { printf "%.2f", rate / one }')
    printf '%5s %12s %7s %8s%% %12s%% %7s\n' "$count" "$rate" "$times" "$planning" "$merging" "$merged/$ended"
    echo "$count,$rate,$times,$planning,$merging,$merged,$ended" >> "$dir/throughput.csv"
done
