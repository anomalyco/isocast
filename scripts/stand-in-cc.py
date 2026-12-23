#!/usr/bin/env python3
"""A C compiler and archiver that writes empty objects, for the type-checks of
other systems' code (scripts/windows/typecheck.sh, scripts/linux/typecheck.sh)."""
import os, sys
args = sys.argv[1:]
if "-E" in args or "/E" in args:  # cc-rs asks which compiler this is
    # openssl-sys asks for OpenSSL's version the same way.
    print("RUST_VERSION_NEW_OPENSSL_3_0_0" if any(a.endswith("expando.c") for a in args) else "clang")
    sys.exit(0)
for i, arg in enumerate(args):
    path = next((arg[len(p):] for p in ("-Fo", "/Fo", "-out:", "/out:", "-OUT:", "/OUT:") if arg.startswith(p)), None)
    if arg == "-o":
        path = args[i + 1]
    if path:
        os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
        open(path, "wb").close()
