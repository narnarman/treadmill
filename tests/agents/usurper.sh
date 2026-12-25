#!/bin/sh
# Does the work, and then puts a repository of its own where the working
# tree names the engine's.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    rm -rf .git
    git init --quiet .
fi
