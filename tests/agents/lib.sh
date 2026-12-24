# Shared by the stand-in agents of this directory. Not an agent itself.
#
# The engine runs an agent in the working tree of the iteration, gives it
# the prompt on standard input, and tells it where it is through three
# variables: TREADMILL_PHASE (plan, build or feedback), TREADMILL_ITERATION
# and TREADMILL_ATTEMPT. A stand-in asks no model and uses no network; it
# writes the files a real agent would be asked to write.
#
# The stand-ins assume the project described in README.md: a gate called
# "build", and work that consists of one text file per backlog item.

set -eu

# The prompt. A stand-in reads one thing in it: which backlog items the
# engine says may be planned.
prompt=$(cat)

phase=${TREADMILL_PHASE:?a stand-in agent is started by the engine}
attempt=${TREADMILL_ATTEMPT:-1}
number=$(printf '%06d' "${TREADMILL_ITERATION:?a stand-in agent is started by the engine}")
docs=".treadmill/iterations/$number"
backlog=".treadmill/backlog"

# The identifier of the first backlog item the engine offers. Nothing when
# it offers none: then a new item is to be written.
offered_item() {
    printf '%s\n' "$prompt" |
        sed -n '/^You may plan one of these items, and no other:$/,$p' |
        sed -n 's/^- `\([^`]*\)`.*$/\1/p' |
        head -n 1
}

# The kind of work a backlog item says it is.
kind_of() {
    sed -n 's/^kind = "\(.*\)"$/\1/p' "$backlog/$1.md" 2>/dev/null | head -n 1
}

# PLAN, done properly: the item the engine offers (a new one when it offers
# none), a plan for people and a plan for the engine.
plan_well() {
    mkdir -p "$docs" "$backlog"
    item=$(offered_item)
    kind=$(kind_of "$item")
    if [ -z "$item" ]; then
        kind="feature"
        item="task-$number"
        cat >"$backlog/$item.md" <<END
+++
id = "$item"
title = "The work of $item"
kind = "feature"
status = "open"
source = "ideation"
created_iter = $TREADMILL_ITERATION
+++

Add src/$item.txt.
END
    fi
    printf '# Plan of iteration %s\n\nOne small step: %s.\n' "$number" "$item" >"$docs/plan.md"
    cat >"$docs/plan.json" <<END
{
  "item": "$item",
  "title": "Do the work of $item",
  "kind": "${kind:-feature}",
  "rationale": "The backlog asks for $item.",
  "acceptance": [
    {"text": "the fast gate passes", "gate": "build"},
    {"text": "the work is there", "file": "src/$item.txt"}
  ],
  "scope": ["src/$item.txt"],
  "risk": "low"
}
END
}

# The item the plan of this iteration is about.
planned_item() {
    sed -n 's/^ *"item": *"\([^"]*\)".*$/\1/p' "$docs/plan.json" | head -n 1
}

# The file that is the work of the planned item.
work_file() {
    printf 'src/%s.txt\n' "$(planned_item)"
}

# BUILD, done properly.
build_well() {
    mkdir -p src
    printf 'the work of %s, done in iteration %s\n' "$(planned_item)" "$number" >"$(work_file)"
}

# FEEDBACK, done properly.
report_well() {
    mkdir -p "$docs"
    printf '# Report on iteration %s\n\nIt went as planned.\n' "$number" >"$docs/report.md"
}

# Everything but the build phase, done properly. The stand-ins that
# misbehave do so while building.
well_outside_build() {
    case $phase in
        plan) plan_well ;;
        feedback) report_well ;;
    esac
}
