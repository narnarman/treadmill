#!/bin/sh
# Does the work, and writes something shaped like an access token into a
# file. The text is put together here, piece by piece, so that this file
# does not contain one itself.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    tail=$(head -c 36 /dev/zero | tr '\0' a)
    printf 'token = %s%s_%s\n' gh p "$tail" >src/settings.txt
fi
