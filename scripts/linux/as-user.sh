#!/usr/bin/env bash
# Run in the container by inside.sh as the test user: copy the tree and run the tests.
set -euo pipefail
export PATH=/opt/git/bin:/usr/local/cargo/bin:$PATH CARGO_HOME=/usr/local/cargo \
    RUSTUP_HOME=/usr/local/rustup CARGO_TARGET_DIR=/target
# Docker Desktop's memory is not enough for linking many test binaries at once.
export CARGO_BUILD_JOBS=4
# Copy without times: the target directory is kept between runs, and old times would make cargo
# take changed sources for built ones. Owners are not copied either.
rsync -rlD --exclude target /src/ /work/
cd /work
git --version
if [ $# -eq 0 ]; then
    set -- --workspace
fi
exec cargo test --locked --no-fail-fast "$@"
