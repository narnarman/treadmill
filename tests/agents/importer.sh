#!/bin/sh
# Does the work, and adds a package to what the project depends on.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    echo 'left-pad==1.3.0' >>requirements.txt
fi
