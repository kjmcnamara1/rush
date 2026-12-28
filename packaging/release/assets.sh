#!/usr/bin/env bash
# Adds SHA256SUMS for release archives in dist/.
set -euo pipefail
cd "$(dirname "$0")/../.."
(cd dist && sha256sum rush-*.tar.gz > SHA256SUMS)
cat dist/SHA256SUMS
