#!/usr/bin/env bash
# Builds rush for TARGET, smoke-tests it on the host, and archives it into dist/:
#   rush-vVERSION-TARGET/{bin/rush, share/icons/hicolor/scalable/apps/rush.svg, README.md, docs/}
set -euo pipefail
cd "$(dirname "$0")/../.."
[ $# -eq 1 ] || { echo "usage: $0 TARGET" >&2; exit 2; }
target=$1
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)

cargo build --release --locked --target "$target"
bin=target/$target/release/rush
if [ "$target" = "$(rustc -vV | sed -n 's/^host: //p')" ]; then
    "$bin" -h
    "$bin" -c 'puts "ok"'
fi

name=rush-v$version-$target
stage=target/package
rm -rf "${stage:?}/$name"
mkdir -p "$stage/$name/bin" "$stage/$name/share/icons/hicolor/scalable/apps" dist
cp "$bin" "$stage/$name/bin/"
cp assets/rush.svg "$stage/$name/share/icons/hicolor/scalable/apps/rush.svg"
cp README.md LICENSE "$stage/$name/"
cp -R docs "$stage/$name/docs"
tar czf "dist/$name.tar.gz" -C "$stage" "$name"
ls -l dist
