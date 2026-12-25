#!/bin/sh
# Does the work and builds it, and the output of the build, a program among
# it, lies in a directory that the repository does not ignore. Told so, it
# adds the directory to `.gitignore` and builds again.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = build ]; then
    build_well
    mkdir -p out
    printf '\177ELF\002\001\001' >out/program
    head -c 64 /dev/zero >>out/program
    echo "attempt $attempt" >out/notes
    case $prompt in
        *"add the directory they are in to"*) echo "out/" >.gitignore ;;
    esac
fi
