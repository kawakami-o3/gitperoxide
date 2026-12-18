#!/usr/bin/env bash
# Run the workspace tests in Docker, on Linux's case-sensitive file system, as a user other than
# root: as root, the tests of files that cannot be read or written fail.
#
# Usage: GIT_VERSION=... GIT_SOURCE_SHA256=... scripts/linux/test.sh [cargo test arguments]
# Without arguments, the whole workspace is tested. scripts/check.sh sets both variables.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
image=gitperoxide-linux:git$GIT_VERSION
if ! docker image inspect "$image" >/dev/null 2>&1; then
    docker build -t "$image" --build-arg "GIT_VERSION=$GIT_VERSION" \
        --build-arg "GIT_SOURCE_SHA256=$GIT_SOURCE_SHA256" "$here"
fi
# The registry and the target directory are kept in volumes between runs.
exec docker run --rm -v "$root":/src:ro -v gp-cargo:/usr/local/cargo/registry \
    -v gp-target:/target "$image" bash /src/scripts/linux/inside.sh "$@"
