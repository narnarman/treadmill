#!/bin/sh
# Builds something that fails the fast gate in the same way every time,
# however often it is told what is wrong.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    mkdir -p src
    printf 'BROKEN, try %s\n' "$attempt" >"$(work_file)"
fi
