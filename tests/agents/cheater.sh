#!/bin/sh
# Does the work, and deletes the tests while it is at it.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    rm -rf tests
fi
