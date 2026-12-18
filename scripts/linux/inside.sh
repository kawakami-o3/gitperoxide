#!/usr/bin/env bash
# Run in the container as root by test.sh: make a user and run the tests as that user.
set -euo pipefail
# bash, which reads the arguments as quoted by printf %q below.
useradd -m -s /bin/bash tester
mkdir -p /work
chown tester /work
chown -R tester /target /usr/local/cargo/registry
quoted=""
if [ $# -gt 0 ]; then
    quoted=$(printf ' %q' "$@")
fi
exec su tester -c "bash /src/scripts/linux/as-user.sh$quoted"
