#!/usr/bin/env bash
# Prints what CHANGELOG.md says about a version, and fails if that version
# is not the one in Cargo.toml or the changelog says nothing about it.
#
#   packaging/release-notes.sh vX.Y.Z

set -euo pipefail

cd "$(dirname "$0")/.."
version=${1#v}
declared=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
if [ "$version" != "$declared" ]; then
    echo "release-notes: the tag says $version, Cargo.toml says $declared" >&2
    exit 1
fi
notes=$(awk -v head="## [$version]" '
    index($0, "## [") == 1 { inside = (index($0, head) == 1); next }
    inside { print }
' CHANGELOG.md)
if [ -z "${notes//[[:space:]]/}" ]; then
    echo "release-notes: CHANGELOG.md has no section \"## [$version]\", or an empty one" >&2
    exit 1
fi
printf '%s\n' "$notes"
