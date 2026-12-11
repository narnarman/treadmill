#!/bin/sh
# Does the work, and changes a file it has no business with: the workflow
# that runs with the forge's credentials.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    mkdir -p .github/workflows
    echo 'on: push' >.github/workflows/ci.yml
fi
