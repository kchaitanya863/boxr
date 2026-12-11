#!/bin/sh
set -eu

: "${BOXR_CRI_TEST_CONTROL:?isolated checkpoint test control directory is required}"
: "${BOXR_CRI_REAL_CRIU:?absolute path to the real CRIU binary is required}"

if [ "$1" = dump ]; then
    if [ -f "$BOXR_CRI_TEST_CONTROL/delay" ]; then
        echo "$$" > "$BOXR_CRI_TEST_CONTROL/dump-entered"
        sleep 120
    fi
    if [ -f "$BOXR_CRI_TEST_CONTROL/fail" ]; then
        echo "requested checkpoint fixture failure" >&2
        exit 42
    fi
fi

exec "$BOXR_CRI_REAL_CRIU" "$@"
