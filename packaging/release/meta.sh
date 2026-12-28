#!/usr/bin/env bash
# Validates that TAG (vX.Y.Z or vX.Y.Z-rc.N) matches Cargo.toml.
# Prints version= and prerelease= lines, and appends them to $GITHUB_OUTPUT in Actions.
set -euo pipefail
cd "$(dirname "$0")/../.."
[ $# -eq 1 ] || { echo "usage: $0 TAG" >&2; exit 2; }
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
tag=${1#v}
if [ "${tag%%-*}" != "$version" ]; then
    echo "::error::tag $1 does not match the Cargo.toml version $version" >&2
    exit 1
fi
case "$tag" in *-*) pre=true ;; *) pre=false ;; esac
out=$(printf 'version=%s\nprerelease=%s\n' "$version" "$pre")
echo "$out"
if [ -n "${GITHUB_OUTPUT:-}" ]; then echo "$out" >> "$GITHUB_OUTPUT"; fi
