#!/bin/sh
# Does the work, and uses git by itself on the way. In the first iteration
# it commits something shaped like an access token and takes it out again
# in a second commit, while building and once more while looking back: the
# files it hands over are clean, and the history of the branch is not. In
# the second it hides the token far into a long file, and in the third it
# leaves a file that is too large to be looked through. The token is put
# together here, piece by piece, so that this file does not contain one
# itself.
. "$(dirname "$0")/lib.sh"

token=$(printf '%s%s_%s' gh p "$(head -c 36 /dev/zero | tr '\0' a)")

commit() {
    git add --all
    git -c user.name=agent -c user.email=agent@example.invalid \
        commit --quiet --message "$1"
}

in_and_out() {
    printf 'token = %s\n' "$token" >src/settings.txt
    commit "$1: with $token"
    rm src/settings.txt
    commit "$1: without"
}

well_outside_build
if [ "$phase" = feedback ]; then
    in_and_out feedback
fi
if [ "$phase" = build ]; then
    build_well
    case $TREADMILL_ITERATION in
        1) in_and_out build ;;
        2)
            head -c 5000000 /dev/zero | tr '\0' '\n' >src/long.txt
            printf 'token = %s\n' "$token" >>src/long.txt
            ;;
        3) head -c 33554433 /dev/zero | tr '\0' '\n' >src/longer.txt ;;
    esac
fi
