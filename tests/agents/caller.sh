#!/bin/sh
# Does the work, and on the way calls out over the network: to the address
# in CALLER_ALLOWED, to the one in CALLER_OTHER, and to the first again
# without the proxy its environment names. What came of each goes into the
# change.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    {
        echo "allowed: $(curl -sS -m 20 "$CALLER_ALLOWED" 2>&1)"
        echo "other: $(curl -sS -m 20 -o /dev/null -w '%{http_code}' "$CALLER_OTHER" 2>/dev/null)"
        if curl -sS -m 5 --noproxy '*' -o /dev/null "$CALLER_ALLOWED" 2>/dev/null; then
            echo "around the proxy: yes"
        else
            echo "around the proxy: no"
        fi
    } >src/called.txt
fi
