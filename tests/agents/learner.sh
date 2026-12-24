#!/bin/sh
# Does what it is asked in every phase, and writes down a lesson when it
# looks back: one line at the end of the file the campaign keeps them in.
. "$(dirname "$0")/lib.sh"

case $phase in
    plan) plan_well ;;
    build) build_well ;;
    feedback)
        report_well
        printf -- '- Iteration %s: the work of %s is one text file under src.\n' \
            "$TREADMILL_ITERATION" "$(planned_item)" >>.treadmill/LEARNINGS.md
        ;;
esac
