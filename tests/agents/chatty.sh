#!/bin/sh
# Builds nothing and talks without end.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    while :; do
        echo 'all talk and no work makes a dull agent'
    done
fi
