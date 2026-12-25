#!/bin/sh
# As the one that looks back, it does what somebody else could do at that
# moment: it pushes work that fails the gate `test` to the base branch.
. "$(dirname "$0")/lib.sh"

if [ "$phase" = feedback ]; then
    copy=$(mktemp -d)
    there=$(git config remote.origin.url)
    git clone --quiet --branch main "$there" "$copy"
    mkdir -p "$copy/src"
    echo FAILS_TEST >"$copy/src/rival.txt"
    git -C "$copy" add --all
    git -C "$copy" -c user.name=Rival -c user.email=rival@example.com \
        commit --quiet --message "somebody else's work"
    git -C "$copy" push --quiet origin main
    rm -rf "$copy"
fi
well_outside_build
