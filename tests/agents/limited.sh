#!/bin/sh
# Has used up its allowance: says so and fails, in every phase. The
# executor that runs it needs this line among its limit_patterns:
#
#   limit_patterns = ["usage limit reached"]
cat >/dev/null
echo 'usage limit reached; try again later' >&2
exit 1
