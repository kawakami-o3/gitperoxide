#!/usr/bin/env python3
"""Run one shard of the workspace tests: windows-tests.py <shard> [cargo test options].

CI runs the shards at the same time, as the tests start git many thousands of times, which is
slow on Windows. Each shard but `rest` names its test binaries; `rest` runs every other one, so a
new test file runs without being listed here. Move files between shards when one takes much
longer than the others.
"""

import json
import os
import subprocess
import sys

SHARDS = {
    "checkout": ["checkout"],
    "fetch": ["local_changes", "fetch", "fetch_own"],
    "push": ["push", "switch", "clone_own", "index"],
}


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in [*SHARDS, "rest"]:
        sys.exit(f"usage: windows-tests.py {'|'.join([*SHARDS, 'rest'])} [cargo test options]")
    # A shard that is missing in ci.yml would leave its tests out without a word.
    count = os.environ.get("SHARD_COUNT", "")
    if "GITHUB_ACTIONS" in os.environ and count != str(len(SHARDS) + 1):
        sys.exit(f"CI runs {count or 'unknown'} shards, but there are {len(SHARDS) + 1}")
    shard, options = sys.argv[1], sys.argv[2:]
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
        )
    )
    existing = {
        target["name"]
        for package in metadata["packages"]
        for target in package["targets"]
        if "test" in target["kind"]
    }
    listed = [name for names in SHARDS.values() for name in names]
    if len(set(listed)) != len(listed) or not set(listed) <= existing:
        sys.exit(f"a test file is listed twice or does not exist: {listed}")

    # `--workspace` rather than `-p`, for the dependency features of an unsharded run.
    cargo = ["cargo", "test", "--workspace", "--locked", "--no-fail-fast", *options]
    if shard == "rest":
        names = sorted(existing - set(listed))
        commands = [cargo + ["--lib", "--bins"], cargo + ["--doc"]]
    else:
        names = SHARDS[shard]
        commands = [cargo]
    commands[0] += [arg for name in names for arg in ("--test", name)]

    failed = False
    for command in commands:
        print("+", *command, flush=True)
        failed |= subprocess.run(command).returncode != 0
    sys.exit(failed)


main()
