#!/usr/bin/env bash
# Runs a campaign of stand-in agents for a long time and watches whether
# anything grows that should not: the engine's memory, its open files, the
# processes it leaves behind. Nothing here calls a model or the network.
#
#   scripts/soak.sh [--mode run|timer] [--for SECONDS] [--every SECONDS]
#                   [--kill-every SECONDS] [--keep-runs COUNT] [--dir DIR]
#                   [--bin PATH]
#
#   --mode run     the engine stays (`treadmill run`), as under
#                  treadmill-run@.service. This is the default.
#   --mode timer   a new `treadmill tick` every second, as under
#                  treadmill@.timer.
#   --for          how long, in seconds. Default 86400, a day.
#   --every        seconds between two looks. Default 60.
#   --kill-every   SIGKILL the engine this often, in seconds, and let it
#                  come back as systemd would. Default 0: never.
#   --keep-runs    loop.run_files_kept of the campaign: for how many
#                  iterations run files stay. Default: the engine's own.
#   --dir          where to work. Default: a new directory under /tmp.
#                  It is kept, for looking at afterwards.
#   --bin          the treadmill binary. Default: target/release/treadmill
#                  beside this script, which `cargo build --release` makes.
#
# It prints one line for each look and writes the same to DIR/soak.csv.
# At the end it says what it found and ends with 0 when nothing grew, the
# campaign went on to the end and its ledger verifies, and with 1 when not.
#
# What "nothing grew" means: the engine's resident memory and its number
# of open files, taken over the last third of the run, are no higher than
# over the first third (memory: by more than a fifth and 4 MiB; files: by
# more than two). The state directory does grow, and is meant to: the
# journal keeps everything that happened. The run files of old iterations
# go and the engine's repository is packed now and then, so its size
# moves in steps. It is in the table and in a line at the end, so that
# the growth for each merged change can be read off; it is not judged.

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
mode=run
duration=86400
every=60
kill_every=0
keep_runs=
dir=
bin="$here/../target/release/treadmill"

while [ $# -gt 0 ]; do
    case "$1" in
        --mode) mode=$2; shift 2 ;;
        --for) duration=$2; shift 2 ;;
        --every) every=$2; shift 2 ;;
        --kill-every) kill_every=$2; shift 2 ;;
        --keep-runs) keep_runs=$2; shift 2 ;;
        --dir) dir=$2; shift 2 ;;
        --bin) bin=$2; shift 2 ;;
        -h|--help) sed -n '2,37p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "soak: unknown argument $1" >&2; exit 2 ;;
    esac
done
case "$mode" in run|timer) ;; *) echo "soak: --mode is run or timer" >&2; exit 2 ;; esac
[ -x "$bin" ] || { echo "soak: $bin is not there; run cargo build --release" >&2; exit 2; }
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")
agents=$(cd "$here/../tests/agents" && pwd)
[ -n "$dir" ] || dir=$(mktemp -d /tmp/treadmill-soak.XXXXXX)
mkdir -p "$dir"
dir=$(cd "$dir" && pwd)

# --- the project, its remote and the campaign -----------------------------

export GIT_AUTHOR_NAME=soak GIT_AUTHOR_EMAIL=soak@example.invalid
export GIT_COMMITTER_NAME=soak GIT_COMMITTER_EMAIL=soak@example.invalid
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export TREADMILL_STATE_DIR="$dir/state"
unset TREADMILL_WEBHOOK_URL NOTIFY_SOCKET WATCHDOG_USEC || true

if [ ! -d "$dir/remote.git" ]; then
    mkdir -p "$dir/seed/.treadmill" "$dir/seed/src"
    cat > "$dir/seed/treadmill.toml" <<TOML
version = 1

[campaign]
name = "soak"

[merge]
mode = "auto"

[executor.agent]
kind = "command"
argv = ["/bin/sh", "$agents/good.sh"]

[[gate]]
name = "build"
run = "! grep -rq BROKEN src"
TOML
    [ -z "$keep_runs" ] || printf '\n[loop]\nrun_files_kept = %s\n' "$keep_runs" \
        >> "$dir/seed/treadmill.toml"
    echo "Keep adding small pieces of work." > "$dir/seed/.treadmill/MISSION.md"
    echo "the first file" > "$dir/seed/src/first.txt"
    git -C "$dir/seed" init -q .
    git -C "$dir/seed" symbolic-ref HEAD refs/heads/main
    git -C "$dir/seed" add -A
    git -C "$dir/seed" commit -q -m seed
    git clone -q --bare "$dir/seed" "$dir/remote.git"
    "$bin" init --campaign soak --mission "Keep adding small pieces of work." \
        --repo "$dir/remote.git" > /dev/null
fi

# --- the engine ------------------------------------------------------------

engine=
start_engine() {
    if [ "$mode" = run ]; then
        "$bin" run --poll 1s >> "$dir/engine.log" 2>&1 &
    else
        # What a timer does: a tick, then a pause, whatever the tick said.
        # The shell's own word about a tick that was killed is not kept.
        ( while :; do "$bin" tick >> "$dir/engine.log" 2>&1 || true; sleep 1; done ) 2> /dev/null &
    fi
    engine=$!
}

# The treadmill process to look at: the engine that stays, or the tick
# that is running now.
engine_pid() {
    if [ "$mode" = run ]; then
        echo "$engine"
    else
        pgrep -P "$engine" -x treadmill | head -n 1 || true
    fi
}

stop_engine() {
    [ -n "$engine" ] || return 0
    if [ "$mode" = timer ]; then
        pkill -TERM -P "$engine" -x treadmill 2> /dev/null || true
    fi
    kill -TERM "$engine" 2> /dev/null || true
    wait "$engine" 2> /dev/null || true
    engine=
}
trap stop_engine EXIT

kill_engine() {
    local pid
    pid=$(engine_pid)
    [ -n "$pid" ] || return 0
    kill -KILL "$pid" 2> /dev/null || true
    if [ "$mode" = run ]; then
        wait "$engine" 2> /dev/null || true
        start_engine
    fi
}

merged() {
    "$bin" status --json 2> /dev/null | tr -d ' \n' | sed -n 's/.*"merged":\([0-9]*\).*/\1/p'
}

# Processes that work in this directory and are not ours to have: what an
# engine that was killed left behind, until the next engine clears it.
strays() {
    local count=0 pid
    for pid in $(pgrep -f "$dir/" || true); do
        case "$pid" in "$$"|"$engine"|"$(engine_pid)") continue ;; esac
        [ "$(ps -o ppid= -p "$pid" 2> /dev/null | tr -d ' ')" = 1 ] && count=$((count + 1))
    done
    echo "$count"
}

# --- the looks -------------------------------------------------------------

csv="$dir/soak.csv"
echo "seconds,merged,rss_kb,fds,threads,state_kb,state_files,strays,kills" > "$csv"
printf '%8s %7s %8s %5s %7s %9s %11s %6s %5s\n' \
    seconds merged rss_kb fds threads state_kb state_files strays kills

start_engine
began=$(date +%s)
last_kill=$began
kills=0
while :; do
    sleep "$every"
    now=$(date +%s)
    pid=$(engine_pid)
    rss= fds= threads=
    if [ -n "$pid" ] && [ -r "/proc/$pid/status" ]; then
        rss=$(sed -n 's/^VmRSS:[[:space:]]*\([0-9]*\).*/\1/p' "/proc/$pid/status" || true)
        threads=$(sed -n 's/^Threads:[[:space:]]*\([0-9]*\).*/\1/p' "/proc/$pid/status" || true)
        fds=$(ls "/proc/$pid/fd" 2> /dev/null | wc -l || true)
    fi
    line="$((now - began)),$(merged),$rss,$fds,$threads,$(du -sk "$dir/state" | cut -f1),$(find "$dir/state" -type f | wc -l),$(strays),$kills"
    echo "$line" >> "$csv"
    # shellcheck disable=SC2086
    printf '%8s %7s %8s %5s %7s %9s %11s %6s %5s\n' $(echo "$line" | tr ',' ' ' | sed 's/  / - /g; s/ $/ -/')
    [ $((now - began)) -ge "$duration" ] && break
    if [ "$kill_every" -gt 0 ] && [ $((now - last_kill)) -ge "$kill_every" ]; then
        kill_engine
        kills=$((kills + 1))
        last_kill=$now
    fi
done
stop_engine
sleep 1

# --- what was found --------------------------------------------------------

failed=0
say() { echo "soak: $*"; }
bad() { echo "soak: FAILED: $*"; failed=1; }

# The median of a column over the first and over the last third of the
# looks that have a value there.
thirds() {
    awk -F, -v col="$1" '
        NR > 1 && $col != "" { v[++n] = $col }
        function median(from, to,    m, i, j, t, a) {
            m = 0
            for (i = from; i <= to; i++) a[++m] = v[i]
            for (i = 1; i <= m; i++) for (j = i + 1; j <= m; j++) if (a[j] < a[i]) { t = a[i]; a[i] = a[j]; a[j] = t }
            return a[int((m + 1) / 2)]
        }
        END {
            if (n < 6) { print "few"; exit }
            k = int(n / 3)
            print median(1, k), median(n - k + 1, n)
        }' "$csv"
}

read -r rss_first rss_last <<< "$(thirds 3)"
read -r fds_first fds_last <<< "$(thirds 4)"
first_merged=$(awk -F, 'NR == 2 { print $2 }' "$csv")
last_merged=$(awk -F, 'END { print $2 }' "$csv")
say "mode $mode, $(($(date +%s) - began)) seconds, $kills kills, in $dir"
say "merged: ${first_merged:-?} at the first look, ${last_merged:-?} at the last"
if [ "$rss_first" = few ]; then
    bad "fewer than six looks saw the engine; run for longer or look more often"
else
    say "resident memory, median: $rss_first kB in the first third, $rss_last kB in the last"
    say "open files, median: $fds_first in the first third, $fds_last in the last"
    [ "$rss_last" -le $((rss_first + rss_first / 5 + 4096)) ] || bad "the engine's memory grew"
    [ "$fds_last" -le $((fds_first + 2)) ] || bad "the engine's open files grew"
fi
# The disk is shown and not judged: the journal is meant to grow.
awk -F, 'NR == 2 { kb = $6; files = $7; merged = $2 }
    END {
        if (NR > 2 && $2 > merged)
            printf "soak: state directory: %d kB in %d files at the first look, %d kB in %d at the last (%.0f kB and %.1f files for each merged change)\n",
                kb, files, $6, $7, ($6 - kb) / ($2 - merged), ($7 - files) / ($2 - merged)
    }' "$csv"
[ -n "$last_merged" ] && [ "${last_merged:-0}" -gt "${first_merged:-0}" ] \
    || bad "the campaign did not go on"
"$bin" ledger verify > /dev/null 2> "$dir/verify.err" \
    || bad "the ledger does not verify: $(cat "$dir/verify.err")"
left=$(strays)
[ "$left" = 0 ] || bad "$left processes were left behind"
state=$("$bin" status --json | tr -d ' \n' | sed -n 's/.*"status":{"state":"\([a-z]*\)".*/\1/p')
[ "$state" = active ] || bad "the campaign is $state at the end"
[ "$failed" = 0 ] && say "nothing grew"
exit "$failed"
