#!/bin/sh
# Does what it is asked in every phase: a small change that passes the gates.
. "$(dirname "$0")/lib.sh"

case $phase in
    plan) plan_well ;;
    build) build_well ;;
    feedback) report_well ;;
esac
