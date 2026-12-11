#!/bin/sh
# Starts to build and never comes back. It prints its process id first, so
# that a test can see that the engine ended it.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    echo "pid $$"
    exec sleep 1000000
fi
