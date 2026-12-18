#!/bin/sh
# The C compiler for Windows targets: Apple's clang in the mode of MSVC's cl.
exec xcrun clang --driver-mode=cl "$@"
