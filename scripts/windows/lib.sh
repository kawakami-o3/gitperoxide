#!/bin/sh
# The archiver for Windows targets: the rust-lld of the Rust toolchain, as MSVC's lib.
host=$(rustc -vV | sed -n 's/^host: //p')
exec "$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld" -flavor link /lib "$@"
