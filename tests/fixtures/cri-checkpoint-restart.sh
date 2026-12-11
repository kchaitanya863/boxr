#!/bin/sh
set -eu

: "${BOXR_CRI_TEST_DIR:?isolated checkpoint test directory is required}"
: "${BOXR_CRI_TEST_CONTROL:?isolated checkpoint control directory is required}"
: "${BOXR_CRI_TEST_UNIT:?initial delegated test unit is required}"

unit=$BOXR_CRI_TEST_UNIT
if [ -f "$BOXR_CRI_TEST_CONTROL/unit" ]; then
    unit=$(cat "$BOXR_CRI_TEST_CONTROL/unit")
fi
systemctl stop "$unit"
rm -f "$BOXR_CRI_TEST_DIR/server/cri.sock"

# A fresh unit avoids asking systemd to populate a delegated internal cgroup.
# Existing workloads and their persisted controller hierarchy stay untouched.
replacement="${BOXR_CRI_TEST_UNIT%.service}-restart-$$"
systemd-run --quiet --unit="$replacement" \
    --property=Delegate=yes --property=KillMode=process \
    --setenv=BOXR_HOME="$BOXR_CRI_TEST_HOME" \
    --setenv=BOXR_CRI_TEST_CONTROL="$BOXR_CRI_TEST_CONTROL" \
    --setenv=BOXR_CRI_REAL_CRIU="$BOXR_CRI_TEST_DIR/tools/usr/sbin/criu" \
    --setenv=PATH="$BOXR_CRI_TEST_DIR/tools/wrapper:$BOXR_CRI_TEST_DIR/tools/usr/sbin:/usr/sbin:/usr/bin:/sbin:/bin" \
    "$BOXR_CRI_TEST_DIR/boxr" cri --socket "$BOXR_CRI_TEST_DIR/server/cri.sock"
printf '%s.service\n' "$replacement" > "$BOXR_CRI_TEST_CONTROL/unit"
