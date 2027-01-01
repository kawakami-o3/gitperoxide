#!/usr/bin/env bash
# Run the checks and the whole test suite on this machine. See CONTRIBUTING.md.
#
# Usage: scripts/check.sh [--quick] [--strict] [stage...]
#
# Stages: fmt clippy doc features msrv windows test linux (all by default).
#   --quick   leave out the two test stages
#   --strict  count skipped stages, and uncommitted or untracked files, as failures
#
# Each stage writes target/check/<stage>.log. A summary at the end tells which tree was checked
# and how each stage went; paste it into the pull request.
#
# Written for bash 3.2, the bash of macOS.
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root" || exit 2
logs=target/check
all_stages="fmt clippy doc features msrv windows test linux"

usage() {
    sed -n '2,13s/^# \{0,1\}//p' "$0"
    exit "$1"
}

stages=()
strict=0
quick=0
for arg in "$@"; do
    case $arg in
    --quick) quick=1 ;;
    --strict) strict=1 ;;
    -h | --help) usage 0 ;;
    fmt | clippy | doc | features | msrv | windows | test | linux) stages+=("$arg") ;;
    *)
        echo "unknown argument: $arg" >&2
        usage 2 >&2
        ;;
    esac
done
if [ ${#stages[@]} -eq 0 ]; then
    for stage in $all_stages; do
        if [ $quick -eq 1 ] && { [ "$stage" = test ] || [ "$stage" = linux ]; }; then
            continue
        fi
        stages+=("$stage")
    done
fi

# The git release that the test suite compares against, kept in one place for CI and here.
action=.github/actions/install-git/action.yml
git_version=$(sed -n "s/.*'GIT_VERSION=\([^']*\)'.*/\1/p" "$action")
git_sha256=$(sed -n "s/.*'GIT_SOURCE_SHA256=\([^']*\)'.*/\1/p" "$action")
msrv=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
if [ -z "$git_version" ] || [ -z "$git_sha256" ] || [ -z "$msrv" ]; then
    echo "cannot read the git version from $action or rust-version from Cargo.toml" >&2
    exit 2
fi
if [ -n "${CHECK_GIT_DIR:-}" ]; then
    PATH="$CHECK_GIT_DIR:$PATH"
fi

# A stage returns 0 when it passed, 1 when it failed, and calls `skip` when it could not run.
# `note` adds a remark to the summary.
reason=""
remark=""
skip() {
    reason=$1
    return 3
}
note() {
    remark=$1
}

stage_fmt() {
    cargo fmt --all --check
}

stage_clippy() {
    cargo clippy --workspace --all-targets --locked -- -D warnings
}

stage_doc() {
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
}

# The tests use TLS with rustls-no-provider. Code for the other features, and for none, is compiled
# here only.
stage_features() {
    local features
    for features in "" rustls rustls-no-provider native-tls rustls,native-tls; do
        cargo clippy -p gitperoxide --all-targets --locked --features "$features" -- \
            -D warnings || return 1
    done
}

stage_msrv() {
    if ! rustup toolchain list 2>/dev/null | grep -q "^$msrv[-.]"; then
        skip "no rustup toolchain $msrv (rustup toolchain install $msrv)"
        return
    fi
    CARGO_TARGET_DIR=target/msrv cargo "+$msrv" check --workspace --all-targets --locked
}

stage_windows() {
    if [ "$(uname -s)" != Darwin ]; then
        skip "the Windows build is set up for macOS only"
        return
    fi
    if ! command -v rustup >/dev/null; then
        skip "no rustup"
        return
    fi
    if ! rustup target list --installed 2>/dev/null | grep -q '^x86_64-pc-windows-msvc$'; then
        skip "no target x86_64-pc-windows-msvc (rustup target add x86_64-pc-windows-msvc)"
        return
    fi
    if [ ! -d "${XWIN_DIR:-$HOME/Library/Caches/cargo-xwin/xwin}/sdk" ]; then
        # The library needs no C compiler for Windows, the test suite does.
        note "library only: no Windows SDK in ${XWIN_DIR:-~/Library/Caches/cargo-xwin/xwin}"
        cargo clippy -p gitperoxide --all-targets --locked --target x86_64-pc-windows-msvc \
            -- -D warnings
        return
    fi
    scripts/windows/clippy.sh
}

stage_test() {
    local version
    version=$(git --version)
    echo "$(command -v git): $version"
    if [ "$version" != "git version $git_version" ]; then
        echo "the tests compare with git $git_version; set CHECK_GIT_DIR to its directory"
        return 1
    fi
    cargo test --workspace --locked --no-fail-fast
}

stage_linux() {
    if ! command -v docker >/dev/null; then
        skip "no docker"
        return
    fi
    if ! docker info >/dev/null 2>&1; then
        skip "the Docker daemon does not answer"
        return
    fi
    GIT_VERSION=$git_version GIT_SOURCE_SHA256=$git_sha256 scripts/linux/test.sh
}

# One line per stage for the summary: name, status, seconds, tests passed and failed, remark.
results=()
failed=0
mkdir -p "$logs"
for stage in "${stages[@]}"; do
    log=$logs/$stage.log
    printf '%-9s ' "$stage"
    reason=""
    remark=""
    start=$(date +%s)
    "stage_$stage" >"$log" 2>&1
    code=$?
    seconds=$(($(date +%s) - start))
    case $code in
    0) status=ok ;;
    # Only a stage that said why is skipped; a command that ends with 3 has failed.
    3) if [ -n "$reason" ]; then status=skipped remark=$reason; else status=FAILED; fi ;;
    *) status=FAILED ;;
    esac
    if [ $code -eq 0 ] && [ -n "$remark" ]; then
        status=partial
    fi
    if [ "$status" = FAILED ] || { [ $strict -eq 1 ] && [ "$status" != ok ]; }; then
        failed=1
    fi
    tests=$(awk '/^test result:/ { n++; p += $4; f += $6 }
        END { if (n) print p " passed, " f " failed" }' "$log")
    echo "$status (${seconds}s)"
    line=$(printf '%-12s %-8s %5ss  %-24s %s' "$stage" "$status" "$seconds" "$tests" "$remark")
    results+=("${line%"${line##*[! ]}"}")
done

dirty=$(git status --porcelain --untracked-files=normal | wc -l | tr -d ' ')
if [ $strict -eq 1 ] && [ "$dirty" -ne 0 ]; then
    failed=1
fi
echo
echo '```text'
echo "scripts/check.sh$(printf ' %s' "$@")"
echo "HEAD         $(git log -1 --format='%h %s')"
echo "uncommitted  changed or untracked files: $dirty"
if git rev-parse --verify -q origin/main >/dev/null; then
    echo "origin/main  $(git log -1 --format='%h %cs' origin/main)," \
        "merge-base $(git merge-base HEAD origin/main | cut -c1-7)," \
        "$(git rev-list --count HEAD..origin/main) commits not merged"
fi
echo "host         $(uname -sm), $(git --version), $(rustc --version 2>/dev/null || echo no rustc)"
for line in "${results[@]}"; do
    echo "$line"
done
if [ $failed -eq 0 ]; then
    echo "result       passed"
else
    echo "result       FAILED (logs in $logs/)"
fi
echo '```'
exit $failed
