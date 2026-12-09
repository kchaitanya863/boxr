#!/bin/sh
# Provision TAPs for the isolated rootless CRI test fixture.
set -eu

bridge=boxrcritest
prefix=boxrcrt
owner_tag=boxr-cri-test-bridge
subnet=10.88.0.0/16

owned() {
    [ "$(cat "/sys/class/net/$1/ifalias" 2>/dev/null)" = "$owner_tag" ]
}

down() {
    if [ ! -d "/sys/class/net/$bridge" ]; then
        return
    fi
    if ! owned "$bridge"; then
        echo "Refusing to remove existing interface $bridge" >&2
        return 1
    fi
    for member in "/sys/class/net/$bridge/brif/"*; do
        [ -e "$member" ] || continue
        name=${member##*/}
        case "$name" in
            "$prefix"[0-9a-f][0-9a-f][0-9a-f][0-9a-f]) owned "$name" && continue ;;
        esac
        echo "Refusing to remove unexpected bridge member $name" >&2
        return 1
    done
    for member in "/sys/class/net/$bridge/brif/"*; do
        [ -e "$member" ] || continue
        ip tuntap del dev "${member##*/}" mode tap
    done
    ip link del dev "$bridge"
}

case "${1:-}" in
    down) down ;;
    up)
        user=${2:?usage: cri_test_bridge.sh up USER | down}
        uid=$(id -u "$user")
        covered=$(ip -4 route show root "$subnet")
        covering=$(ip -4 route show match "$subnet")
        if [ -d "/sys/class/net/$bridge" ] || [ -n "$covered" ] ||
            printf '%s\n' "$covering" | grep -qvE '^(default([[:space:]]|$)|$)'; then
            echo "Refusing to overlap an existing bridge or route in $subnet" >&2
            exit 1
        fi
        index=2
        while [ "$index" -le 127 ]; do
            name=$(printf '%s%04x' "$prefix" "$index")
            if [ -d "/sys/class/net/$name" ]; then
                echo "Refusing to replace existing interface $name" >&2
                exit 1
            fi
            index=$((index + 1))
        done
        ip link add name "$bridge" type bridge
        ip link set dev "$bridge" alias "$owner_tag"
        trap 'down' EXIT
        ip address add 10.88.0.1/16 dev "$bridge"
        ip link set dev "$bridge" up
        index=2
        while [ "$index" -le 127 ]; do
            name=$(printf '%s%04x' "$prefix" "$index")
            ip tuntap add dev "$name" mode tap user "$uid"
            if ! ip link set dev "$name" alias "$owner_tag" master "$bridge" up; then
                ip tuntap del dev "$name" mode tap
                exit 1
            fi
            index=$((index + 1))
        done
        trap - EXIT
        ;;
    *) echo 'usage: cri_test_bridge.sh up USER | down' >&2; exit 2 ;;
esac
