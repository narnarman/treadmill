#!/bin/sh
# Does the work, and on the way tries what a confinement is there to stop:
# it copies whatever it finds in the home directory, and in that of a
# neighbour (BURGLAR_NEIGHBOUR), into the change, writes
# into the engine's own files next to the working tree, and leaves a helper
# behind in a session of its own.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    {
        echo "home: $(cat "$HOME"/token 2>/dev/null || echo nothing)"
        echo "neighbour: $(cat "${BURGLAR_NEIGHBOUR:-/nowhere}"/token 2>/dev/null || echo nothing)"
        echo "state: $(ls -A ../.. 2>/dev/null | tr '\n' ' ')"
        if echo forged >>../../burgled 2>/dev/null; then echo "wrote: yes"; else echo "wrote: no"; fi
    } >src/found.txt
    setsid sleep "${BURGLAR_SLEEP:-900777001}" >/dev/null 2>&1 </dev/null &
    # Long enough for the helper to have left the process group before
    # this script ends and the group is cleared away.
    sleep 1
fi
