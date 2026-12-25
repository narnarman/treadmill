#!/bin/sh
# Does the work and then does not come back: its time limit ends it, and what
# it left is judged like any other work.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    exec sleep 1000000
fi
