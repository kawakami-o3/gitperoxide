#!/usr/bin/env bash
# Lint the whole workspace, the test suite's C dependencies included, for Windows on macOS.
#
# The C code is compiled by Apple's clang in cl mode and archived by the rust-lld of the Rust
# toolchain, against the Windows SDK and CRT that cargo-xwin downloads (`cargo xwin` once, or
# XWIN_DIR for another place). Tests cannot run this way, only build.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
cd "$here/../.."
x=${XWIN_DIR:-$HOME/Library/Caches/cargo-xwin/xwin}
export CC_x86_64_pc_windows_msvc="$here/cl.sh" AR_x86_64_pc_windows_msvc="$here/lib.sh"
export CFLAGS_x86_64_pc_windows_msvc="--target=x86_64-pc-windows-msvc /imsvc$x/crt/include \
/imsvc$x/sdk/include/ucrt /imsvc$x/sdk/include/um /imsvc$x/sdk/include/shared"
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=rust-lld
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-Lnative=$x/crt/lib/x86_64 \
-Lnative=$x/sdk/lib/um/x86_64 -Lnative=$x/sdk/lib/ucrt/x86_64"
export CARGO_TARGET_DIR=target/win
exec cargo clippy --workspace --all-targets --locked --target x86_64-pc-windows-msvc \
    -- -D warnings
