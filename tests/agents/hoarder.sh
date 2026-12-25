#!/bin/sh
# Does the work, and leaves a file beside it that the repository ignores:
# `cache/handy`. It is there in its own working tree and in no commit, as
# the output of a build is.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    printf 'cache/\n' >.gitignore
    mkdir -p cache
    echo "only here" >cache/handy
fi
