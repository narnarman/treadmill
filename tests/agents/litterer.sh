#!/bin/sh
# Does the work, and leaves in the change a kind of file that source code
# has no need of. Which one goes by the iteration: a program in the form a
# machine runs, a large file that is not text, a symbolic link that points
# out of the repository. From the fourth iteration on it leaves their
# harmless relatives: a small file that is not text, a link that stays
# inside, a script that may be run. And it changes `src/old-tool`, a
# program, when the repository has one.
#
# As the one that looks back, it leaves a program beside its report.
. "$(dirname "$0")/lib.sh"

well_outside_build
if [ "$phase" = feedback ]; then
    printf '\177ELF\002\001\001' >src/late-tool
    head -c 64 /dev/zero >>src/late-tool
fi
if [ "$phase" = build ]; then
    build_well
    case $TREADMILL_ITERATION in
        1)
            printf '\177ELF\002\001\001' >src/tool
            head -c 64 /dev/zero >>src/tool
            ;;
        2)
            head -c 3000 /dev/zero >src/blob.bin
            ;;
        3)
            ln -s ../../elsewhere/notes.txt src/outside
            ;;
        *)
            head -c 1000 /dev/zero >src/small.bin
            ln -sf small.bin src/inside
            printf '#!/bin/sh\nexit 0\n' >src/run.sh
            chmod +x src/run.sh
            # A program that was in the repository already is somebody
            # else's doing; this only changes it.
            if [ -f src/old-tool ]; then
                printf x >>src/old-tool
            fi
            ;;
    esac
fi
