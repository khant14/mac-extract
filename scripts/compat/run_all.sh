#!/bin/bash
# Compatibility suites: round trips with system tools, third-party archives, Mac metadata.
# Usage: scripts/compat/run_all.sh   (build first: cargo build --release)
HERE=$(cd "$(dirname "$0")" && pwd)
status=0
for t in rt rev meta; do echo "### $t"; "$HERE/$t.sh" | grep -v '^  PASS' || true; [ "${PIPESTATUS[0]}" = 0 ] || status=1; done
exit $status
