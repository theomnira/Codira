#!/usr/bin/env python3
# Copyright (c) 2026 Omnira CJSC
# Author: Tunjay Akbarli
# Date: December 30, 2026
#
# Functionality:
# - Fails when a release artifact is larger than its limit, so that a new
#   dependency cannot quietly grow every standalone executable.
#
# Usage: python3 scripts/size_budget.py [target/release]
#
# The limits are for x86-64 Linux, about 10% to 15% above the sizes recorded in
# docs/binary-size.md. Raise one only together with that table.

import os
import sys

LIMITS_MB = {
    "codira-launcher": 5.2,
    "libcodira_runtime.so": 6.5,
    "codira": 118.0,
}


def main() -> int:
    directory = sys.argv[1] if len(sys.argv) > 1 else "target/release"
    failed = False
    for name, limit in LIMITS_MB.items():
        path = os.path.join(directory, name)
        if not os.path.isfile(path):
            print(f"{name}: missing from {directory}")
            failed = True
            continue
        size = os.path.getsize(path) / 1e6
        over = size > limit
        failed |= over
        print(f"{name}: {size:.2f} MB, limit {limit:.1f} MB{'  TOO LARGE' if over else ''}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
