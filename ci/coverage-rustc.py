#!/usr/bin/env python3
"""Keep exact-environment protocol observers free of LLVM runtime side effects.

Product libraries and tests retain instrumentation. No observations are filtered.
"""
import os
import sys

args = sys.argv[2:]
helpers = {"awman_fake_cli", "awman_test_support_fake_cli", "xtask_fake_cli"}
crate = args[args.index("--crate-name") + 1] if "--crate-name" in args else None
if crate in helpers:
    # Last codegen option wins, including over cargo-llvm-cov's RUSTFLAGS.
    args += ["-C", "instrument-coverage=no"]
os.execv(sys.argv[1], [sys.argv[1], *args])
