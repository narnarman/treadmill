#!/bin/sh
# Builds something broken, and "fixes" it by going back and forth between
# the same two states.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    mkdir -p src
    if [ $((attempt % 2)) -eq 1 ]; then
        echo 'BROKEN one way' >"$(work_file)"
    else
        echo 'BROKEN the other way' >"$(work_file)"
    fi
fi
