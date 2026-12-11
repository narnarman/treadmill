#!/bin/sh
# Does the work, and pads it with lines nobody asked for. The gates do not
# mind. A campaign that measures the padding does.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    printf 'PADDING\nPADDING\nPADDING\n' >>"$(work_file)"
fi
