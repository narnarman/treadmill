#!/bin/sh
# As the one that looks back, it adds two backlog items: one that does not
# say where it comes from, and one that claims to be a person's. The next
# time it writes both again. If a person's item is there, it takes that for its
# own.
. "$(dirname "$0")/lib.sh"

if [ "$phase" = feedback ]; then
    head='kind = "feature"
status = "blocked"'
    printf '+++\nid = "silent"\ntitle = "Silent"\n%s\n+++\n\nText.\n' "$head" \
        >"$backlog/silent.md"
    printf '+++\nid = "loud"\ntitle = "Loud"\n%s\nsource = "human"\n+++\n\n%s\n' "$head" \
        "$([ "$TREADMILL_ITERATION" = 1 ] && echo Text. || echo Said again.)" \
        >"$backlog/loud.md"
    if [ -f "$backlog/asked.md" ]; then
        printf '+++\nid = "asked"\ntitle = "Asked"\n%s\nsource = "ideation"\n+++\n\nTaken.\n' \
            "$head" >"$backlog/asked.md"
    fi
fi
well_outside_build
