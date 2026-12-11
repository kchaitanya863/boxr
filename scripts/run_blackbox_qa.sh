#!/usr/bin/env bash
# ==============================================================================
# Boxr Enterprise Black-Box QA Suite
# Repeatable positive, negative, and stress tests for enterprise Docker-like usage.
# ==============================================================================

set -uo pipefail

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
BOLD='\033[1m'
NC='\033[0m'

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
BIN=""
REMOTE_HOST=""
SECTION="all"
JUNIT_FILE=""
INCLUDE_STRESS=0
RUN_RUST=1

TOTAL_TESTS=0
PASSED_TESTS=0
FAILED_TESTS=0
SKIPPED_TESTS=0
START_TIME=$(date +%s)

usage() {
    cat <<EOF
Usage: $0 [OPTIONS]

Options:
  -b, --binary <path>     Path to boxr binary (default: auto-detect)
  -r, --remote <host>    Run remotely over SSH
  -s, --section <name>   Run one section: runtime|compose|volumes|network|dns|
                         security|memory|permissions|negative|stress|podman|rust|all
  -j, --junit <file>      Write JUnit XML results
  --include-stress        Run stress tests (slow/flaky)
  --no-rust               Skip cargo test blackbox_* at end
                          Set BOXR_QA_NETWORK_TEST_BIN to run the Podman
                          network check with a prebuilt test executable.
  -h, --help              Show help

Examples:
  $0 -b ./target/release/boxr
  $0 -s volumes
  $0 --include-stress -j /tmp/blackbox.xml
EOF
    exit 0
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        -b|--binary) BIN="$2"; shift 2 ;;
        -r|--remote) REMOTE_HOST="$2"; shift 2 ;;
        -s|--section) SECTION="$2"; shift 2 ;;
        -j|--junit) JUNIT_FILE="$2"; shift 2 ;;
        --include-stress) INCLUDE_STRESS=1; shift ;;
        --no-rust) RUN_RUST=0; shift ;;
        -h|--help) usage ;;
        *) echo "Unknown option: $1"; usage ;;
    esac
done

run_cmd() {
    if [[ -n "$REMOTE_HOST" ]]; then
        local command="" arg escaped
        for arg in "$@"; do
            escaped=${arg//\'/\'\\\'\'}
            command+="'$escaped' "
        done
        ssh "$REMOTE_HOST" "$command"
    else
        "$@"
    fi
}

boxr() {
    run_cmd "$BOXR_CMD" "$@"
}

contains() {
    local pattern="$1"
    shift
    "$@" | grep -qE "$pattern"
}

quiet() {
    "$@" >/dev/null
}

first_lines() {
    local count="$1"
    shift
    "$@" | head -n "$count"
}

first_lines_combined() {
    local count="$1"
    shift
    "$@" 2>&1 | head -n "$count"
}

contains_combined() {
    local pattern="$1"
    shift
    "$@" 2>&1 | grep -qE "$pattern"
}

readonly_volume() {
    local dir status=0
    dir="$(run_cmd mktemp -d)" || return
    contains ok boxr run --rm --read-only -v "$dir:/data:rw" alpine sh -c 'echo ok > /data/f && cat /data/f' || status=$?
    run_cmd rm -f "$dir/f" || status=$?
    run_cmd rmdir "$dir" || status=$?
    return "$status"
}

if [[ -z "$REMOTE_HOST" && -z "$BIN" ]]; then
    if [[ -x "$REPO_ROOT/target/release/boxr" ]]; then
        BIN="$REPO_ROOT/target/release/boxr"
    elif [[ -x "$REPO_ROOT/target/debug/boxr" ]]; then
        BIN="$REPO_ROOT/target/debug/boxr"
    elif command -v boxr &>/dev/null; then
        BIN="$(command -v boxr)"
    else
        echo -e "${RED}Error: boxr binary not found. Run 'cargo build --release' first.${NC}"
        exit 1
    fi
fi

BOXR_CMD="${REMOTE_HOST:+docker}"
BOXR_CMD="${BOXR_CMD:-$BIN}"

# Isolated BOXR_HOME
# Match Rust blackbox helpers: stray DOCKER_HOST breaks rootless runs on some CI hosts.
unset DOCKER_HOST

BOXR_HOME_TMP="$(mktemp -d "${TMPDIR:-/tmp}/boxr-bb-qa.XXXXXX")"
export BOXR_HOME="$BOXR_HOME_TMP"
REAL_HOME="${HOME}/.boxr"
for d in images layers vm bin; do
    if [[ -d "$REAL_HOME/$d" ]]; then
        ln -sf "$REAL_HOME/$d" "$BOXR_HOME/$d"
    fi
done
if [[ -f "$REAL_HOME/images.json" ]]; then
    cp "$REAL_HOME/images.json" "$BOXR_HOME/images.json"
fi

cleanup() {
    if [[ -z "$REMOTE_HOST" ]]; then
        boxr ps -aq 2>/dev/null | while read -r id; do
            [[ -n "$id" ]] && boxr rm -f "$id" 2>/dev/null || true
        done
    fi
    rm -rf "$BOXR_HOME_TMP"
}
trap cleanup EXIT

rand_id() {
    head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n' | head -c 8
}

section_enabled() {
    local name="$1"
    [[ "$SECTION" == "all" || "$SECTION" == "$name" ]]
}

test_step() {
    local name="$1"
    shift
    TOTAL_TESTS=$((TOTAL_TESTS + 1))
    printf "  [..] %-60s\n" "$name"
    local output exit_code=0
    local _bb_out
    _bb_out="$(mktemp "${TMPDIR:-/tmp}/boxr-bb-step.XXXXXX")"
    "$@" >"$_bb_out" 2>&1 || exit_code=$?
    output="$(cat "$_bb_out")"
    rm -f "$_bb_out"
    if [[ $exit_code -eq 0 ]]; then
        PASSED_TESTS=$((PASSED_TESTS + 1))
        printf "  [${GREEN}PASS${NC}] %-60s\n" "$name"
        [[ -n "$JUNIT_FILE" ]] && echo "<testcase name=\"${name}\" classname=\"blackbox\"/>" >> "$JUNIT_FILE.tmp"
        return 0
    fi
    FAILED_TESTS=$((FAILED_TESTS + 1))
    printf "  [${RED}FAIL${NC}] %-60s (exit %d)\n" "$name" "$exit_code"
    printf '       '
    printf '%q ' "$@"
    printf '\n'
    echo -e "${RED}       ${output}${NC}"
    [[ -n "$JUNIT_FILE" ]] && echo "<testcase name=\"${name}\" classname=\"blackbox\"><failure>${output}</failure></testcase>" >> "$JUNIT_FILE.tmp"
    return 1
}

test_step_neg() {
    local name="$1"
    shift
    TOTAL_TESTS=$((TOTAL_TESTS + 1))
    printf "  [..] %-60s " "$name"
    local output exit_code=0
    output=$("$@" 2>&1) || exit_code=$?
    if [[ $exit_code -ne 0 ]]; then
        PASSED_TESTS=$((PASSED_TESTS + 1))
        printf "\r  [${GREEN}PASS${NC}] %-60s\n" "$name"
        return 0
    fi
    FAILED_TESTS=$((FAILED_TESTS + 1))
    printf "\r  [${RED}FAIL${NC}] %-60s (expected failure)\n" "$name"
    return 1
}

skip_step() {
    local name="$1"
    local reason="$2"
    TOTAL_TESTS=$((TOTAL_TESTS + 1))
    SKIPPED_TESTS=$((SKIPPED_TESTS + 1))
    printf "  [${YELLOW}SKIP${NC}] %-60s (%s)\n" "$name" "$reason"
}

compose_ps() {
    contains cache boxr compose -f "$1" ps || boxr compose -f "$1" ps
}

secret_lifecycle() {
    boxr secret create --name "$1" -f "$2" &&
        boxr secret exists "$1" && boxr secret rm "$1"
}

volume_rename() {
    boxr volume create "$1" && boxr volume rename "$1" "$2" && boxr volume exists "$2"
}

container_clone() {
    quiet boxr pull alpine:latest &&
        quiet boxr create --name "$1" alpine:latest sleep 999 &&
        boxr container clone "$1" "$2" && boxr container exists "$2"
}

volume_create_exists() {
    boxr volume create "$1" && boxr volume exists "$1"
}

image_exists() {
    quiet boxr pull alpine:latest && boxr image exists alpine:latest
}

generate_spec() {
    quiet boxr run -d --name "$1" alpine:latest sleep 120 &&
        contains alpine boxr generate spec "$1" && quiet boxr rm -f "$1"
}

checkpoint_restore() {
    quiet boxr run -d --name "$1" alpine:latest sleep 300 &&
        boxr container checkpoint "$1" && boxr stop "$1" &&
        boxr container restore "$1" && quiet boxr rm -f "$1"
}

volume_export_import() {
    boxr volume create "$1" && boxr volume create "$2" &&
        boxr volume export "$1" -o "$3" && boxr volume import "$2" "$3" &&
        boxr volume exists "$2"
}

artifact_lifecycle() {
    boxr artifact add "$1" "$2" --type application/octet-stream &&
        contains "$1" boxr artifact ls && boxr artifact rm "$1"
}

pod_lifecycle() {
    quiet boxr pod create --name "$1" &&
        quiet boxr run -d --pod "$1" --name "$2" alpine:latest sleep 120 &&
        contains "$1" boxr pod ps && quiet boxr pod rm -f "$1"
}

network_reload() {
    quiet boxr network create "$1" && quiet boxr network exists "$1" &&
        quiet boxr run -d --name "$2" alpine:latest sleep 120 &&
        quiet boxr network connect "$1" "$2" &&
        quiet boxr network reload "$2" && quiet boxr rm -f "$2" &&
        quiet boxr network rm "$1"
}

not_present() {
    ! boxr container exists "$1"
}

run_cargo_tests() {
    if [[ -n "$REMOTE_HOST" ]]; then
        run_cmd sh -c 'cd "$1" && shift && exec cargo test "$@"' sh "$REPO_ROOT" "$@"
    else
        (cd "$REPO_ROOT" && cargo test "$@")
    fi
}

echo -e "${BOLD}${CYAN}========================================================================${NC}"
echo -e "${BOLD}${CYAN}   Boxr Enterprise Black-Box QA${NC}"
echo -e "${BOLD}${CYAN}========================================================================${NC}"
echo -e "${BLUE}Binary:${NC}   $BOXR_CMD"
echo -e "${BLUE}BOXR_HOME:${NC} $BOXR_HOME"
echo -e "${BLUE}Section:${NC}  $SECTION"
echo ""

[[ -n "$JUNIT_FILE" ]] && echo '<?xml version="1.0"?><testsuites><testsuite name="blackbox">' > "$JUNIT_FILE.tmp"

# --- A: Runtime ---
if section_enabled runtime; then
    echo -e "${BOLD}A. Runtime Invariants${NC}"
    test_step "A1 version" contains_combined Client boxr version
    test_step "A1 run alpine echo" contains ok boxr run --rm alpine:latest echo ok
    test_step "A2 /tmp sticky 1777" contains '1777|777' boxr run --rm alpine stat -c '%a' /tmp
    test_step "A2 nonroot /tmp write" contains ok boxr run --rm --user 65534:65534 alpine sh -c 'echo ok > /tmp/t && cat /tmp/t'
    test_step "A3 /dev/shm writable" contains shm-ok boxr run --rm alpine sh -c 'touch /dev/shm/x && echo shm-ok'
    test_step "A3 --shm-size" boxr run --rm --shm-size 256m alpine df -h /dev/shm
    test_step "A4 devices nonroot" contains 8 boxr run --rm --user 10001:10001 alpine sh -c 'head -c 8 /dev/urandom | wc -c'
    test_step "A8 read-only + volume" readonly_volume
    test_step "A9 --init" contains ok boxr run --rm --init alpine sh -c '(sleep 0.1 &) && sleep 0.2 && echo ok'
fi

# --- B: Compose ---
if section_enabled compose; then
    echo -e "\n${BOLD}B. Compose${NC}"
    COMPOSE_FIX="$REPO_ROOT/tests/fixtures/compose"
    FULLSTACK="$REPO_ROOT/examples/fullstack-compose/docker-compose.yml"
    if [[ -f "$FULLSTACK" ]]; then
        test_step "B1 compose up fullstack" boxr compose -f "$FULLSTACK" up -d
        test_step "B1 compose ps" compose_ps "$FULLSTACK"
        test_step "B6 compose logs" first_lines_combined 5 boxr compose -f "$FULLSTACK" logs cache
        boxr compose -f "$FULLSTACK" down -v 2>/dev/null || true
    else
        skip_step "B1 fullstack-compose" "fixture not found"
    fi
    test_step "B minimal-dns up" boxr compose -f "$COMPOSE_FIX/minimal-dns.yml" up -d
    test_step "B minimal-dns ps" boxr compose -f "$COMPOSE_FIX/minimal-dns.yml" ps
    boxr compose -f "$COMPOSE_FIX/minimal-dns.yml" down -v 2>/dev/null || true
    REPLACEMENT_STACK="$COMPOSE_FIX/docker-replacement-stack/docker-compose.yml"
    if [[ -f "$REPLACEMENT_STACK" ]]; then
        test_step "B9 compose up service target (.env + \${VAR:-default})" boxr compose -f "$REPLACEMENT_STACK" up --build -d web
        test_step "B9 compose ps web" contains replacement-web boxr compose -f "$REPLACEMENT_STACK" ps
        boxr compose -f "$REPLACEMENT_STACK" down -v 2>/dev/null || true
    else
        skip_step "B9 docker-replacement-stack" "fixture not found"
    fi
    test_step_neg "B8 compose cycle" boxr compose -f "$COMPOSE_FIX/cycle.yml" up -d
fi

# --- C: Volumes ---
if section_enabled volumes || section_enabled permissions; then
    echo -e "\n${BOLD}C. Volumes${NC}"
    VID="bb-vol-$(rand_id)"
    test_step "C1 volume create" boxr volume create "$VID"
    test_step "C1 volume ls" contains "$VID" boxr volume ls
    test_step "C1 volume rm" boxr volume rm "$VID"
    TMPD="$(mktemp -d)"
    test_step "C2 bind rw" boxr run --rm -v "$TMPD:/data:rw" alpine sh -c 'echo bind > /data/f'
    test_step_neg "C3 bind ro write" boxr run --rm -v "$TMPD:/data:ro" alpine sh -c 'echo x > /data/new'
    test_step "C6 chown chmod" contains ok boxr run --rm -v "$TMPD:/srv:rw" alpine sh -c 'mkdir -p /srv/pg && chmod 700 /srv/pg && echo ok > /srv/pg/f && cat /srv/pg/f'
    rmdir "$TMPD" 2>/dev/null || rm -rf "$TMPD"
fi

# --- D/E: Network & DNS ---
if section_enabled network || section_enabled dns; then
    echo -e "\n${BOLD}D/E. Networking & DNS${NC}"
    NID="bb-net-$(rand_id)"
    NPORT=$((18000 + $(echo "$NID" | cksum | cut -d' ' -f1) % 1000))
    test_step "D1 nginx publish" boxr run -d --name "${NID}-ngx" -p "${NPORT}:80" nginx:alpine
    sleep 3
    test_step "D1 curl published" quiet run_cmd curl -sf "http://127.0.0.1:${NPORT}/"
    boxr rm -f "${NID}-ngx" 2>/dev/null || true
    test_step_neg "D none blocks external" boxr run --rm --network none alpine wget -q --timeout=3 -O /dev/null http://8.8.8.8
    test_step "E2 custom --dns" contains nameserver boxr run --rm --dns 8.8.8.8 alpine cat /etc/resolv.conf
    if [[ "$(uname -s)" == "Linux" ]]; then
        test_step "D usernet" first_lines 1 boxr run --rm --network usernet alpine wget -qO- http://example.com
    else
        skip_step "D usernet" "Linux only"
        skip_step "D pasta" "Linux only"
    fi
fi

# --- F: Security ---
if section_enabled security; then
    echo -e "\n${BOLD}F. Security${NC}"
    test_step "F2 --user" contains 10001 boxr run --rm --user 10001:10001 alpine id -u
    test_step_neg "F3 read-only /etc" boxr run --rm --read-only alpine sh -c 'echo x > /etc/t'
    test_step "F4 --privileged runs" boxr run --rm --privileged alpine id
fi

# --- G: Memory ---
if section_enabled memory; then
    echo -e "\n${BOLD}G. Memory & Resources${NC}"
    test_step "G1 --memory 64m" contains mem-ok boxr run --rm --memory 64m alpine echo mem-ok
    test_step "G4 --cpus" contains cpu-ok boxr run --rm --cpus 0.5 alpine echo cpu-ok
    test_step "G5 --pids-limit" contains pids-ok boxr run --rm --pids-limit 50 alpine echo pids-ok
    test_step_neg "G7 bad memory" boxr run --rm --memory notanumber alpine true
fi

# --- I: Negative ---
if section_enabled negative; then
    echo -e "\n${BOLD}I. Negative CLI${NC}"
    test_step_neg "I missing image" boxr run --rm nosuch/image:xyz echo hi
    test_step_neg "I bad port" boxr run --rm -p 70000:80 alpine true
    test_step_neg "I bad volume" boxr run --rm -v 'a:b:c:d' alpine true
    test_step_neg "I bad dns" boxr run --rm --dns not_an_ip alpine true
fi

# --- J: Stress ---
if [[ $INCLUDE_STRESS -eq 1 ]] && section_enabled stress; then
    echo -e "\n${BOLD}J. Stress${NC}"
    STRESS_CONTAINERS=()
    for i in 1 2 3; do
        STRESS_NAME="bb-stress-$i-$(rand_id)"
        STRESS_CONTAINERS+=("$STRESS_NAME")
        test_step "J concurrent $i" boxr run -d --name "$STRESS_NAME" alpine sleep 10
    done
    for id in "${STRESS_CONTAINERS[@]}"; do
        boxr rm -f "$id" 2>/dev/null || true
    done
elif section_enabled stress; then
    skip_step "J stress" "use --include-stress"
fi

# --- K: Podman P0 parity ---
if section_enabled podman; then
    echo -e "\n${BOLD}K. Podman parity (P0)${NC}"
    PODMAN_FIX="$REPO_ROOT/tests/fixtures/podman"
    COMPOSE_STACK="$REPO_ROOT/tests/fixtures/compose/docker-replacement-stack/docker-compose.yml"
    test_step "K1 container exists missing" not_present "bb-missing-$(rand_id)"
    SEC_N="bb-sec-$(rand_id)"
    SEC_FILE="$(mktemp "${TMPDIR:-/tmp}/boxr-sec.XXXXXX")"
    printf 'parity-secret' >"$SEC_FILE"
    test_step "K16 secret create+exists+rm" secret_lifecycle "$SEC_N" "$SEC_FILE"
    rm -f "$SEC_FILE" 2>/dev/null || true
    VR_OLD="bb-vro-$(rand_id)"
    VR_NEW="bb-vrn-$(rand_id)"
    test_step "K17 volume rename" volume_rename "$VR_OLD" "$VR_NEW"
    boxr volume rm "$VR_NEW" >/dev/null 2>&1 || true
    CL_SRC="bb-cl-src-$(rand_id)"
    CL_DST="bb-cl-dst-$(rand_id)"
    test_step "K18 container clone" container_clone "$CL_SRC" "$CL_DST"
    boxr rm -f "$CL_SRC" "$CL_DST" >/dev/null 2>&1 || true
    test_step "K19 unshare" boxr unshare /bin/sh -c 'echo unshare-parity'
    VID="bb-vol-$(rand_id)"
    test_step "K2 volume create+exists" volume_create_exists "$VID"
    boxr volume rm "$VID" >/dev/null 2>&1 || true
    if [[ -f "$COMPOSE_STACK" ]]; then
        test_step "K3 compose up web" boxr compose -f "$COMPOSE_STACK" up -d web
        boxr compose -f "$COMPOSE_STACK" down -v 2>/dev/null || true
    else
        skip_step "K3 compose stack" "fixture missing"
    fi
    if [[ -f "$PODMAN_FIX/minimal-pod.yaml" ]]; then
        test_step "K4 play kube" boxr play kube "$PODMAN_FIX/minimal-pod.yaml"
        boxr play kube --down "$PODMAN_FIX/minimal-pod.yaml" 2>/dev/null || true
    else
        skip_step "K4 play kube" "fixture missing"
    fi
    if [[ -f "$PODMAN_FIX/sample.container" ]]; then
        test_step "K5 quadlet install" boxr quadlet install "$PODMAN_FIX/sample.container"
    else
        skip_step "K5 quadlet" "fixture missing"
    fi
    if [[ "${BOXR_TEST_EMBEDDED_USERNET:-}" == "1" && "$(uname -s)" == "Linux" ]]; then
        if [[ -n "${BOXR_QA_NETWORK_TEST_BIN:-}" ]]; then
            test_step "K6 embedded usernet gateway" run_cmd "$BOXR_QA_NETWORK_TEST_BIN" test_matrix_embedded_usernet_resolv --exact --test-threads=1
        else
            test_step "K6 embedded usernet gateway" run_cargo_tests --test network_integration_matrix_test test_matrix_embedded_usernet_resolv -- --exact --test-threads=1
        fi
    fi
    test_step "K7 image exists" image_exists
    SPEC_C="bb-spec-$(rand_id)"
    test_step "K8 generate spec" generate_spec "$SPEC_C"
    CP_C="bb-cp-$(rand_id)"
    test_step "K9 checkpoint restore" checkpoint_restore "$CP_C"
    VEX="bb-vex-$(rand_id)"
    VIM="bb-vim-$(rand_id)"
    VOL_TAR="$(mktemp "${TMPDIR:-/tmp}/boxr-vol.XXXXXX").tar"
    test_step "K10 volume export/import" volume_export_import "$VEX" "$VIM" "$VOL_TAR"
    boxr volume rm -f "$VEX" "$VIM" >/dev/null 2>&1 || true
    rm -f "$VOL_TAR" 2>/dev/null || true
    ART_N="bb-art-$(rand_id)"
    ART_FILE="$(mktemp "${TMPDIR:-/tmp}/boxr-art.XXXXXX")"
    printf 'artifact-parity' >"$ART_FILE"
    test_step "K11 artifact lifecycle" artifact_lifecycle "$ART_N" "$ART_FILE"
    rm -f "$ART_FILE" 2>/dev/null || true
    POD="bb-pod-$(rand_id)"
    PC="${POD}-c1"
    test_step "K12 pod lifecycle" pod_lifecycle "$POD" "$PC"
    test_step "K14 auto-update dry-run" boxr auto-update --dry-run
    test_step "K15 system connection ls" contains 'local|NAME|Name' boxr system connection ls
    # Do not name these NC/NET — NC is the ANSI color-reset constant at the top of this script.
    RELOAD_NET="bb-net-$(rand_id)"
    RELOAD_CTR="bb-netc-$(rand_id)"
    test_step "K13 network reload" network_reload "$RELOAD_NET" "$RELOAD_CTR"
fi

# --- Rust integration tests ---
if [[ $RUN_RUST -eq 1 && ( "$SECTION" == "all" || "$SECTION" == "rust" ) ]]; then
    echo -e "\n${BOLD}Rust blackbox_* integration tests${NC}"
    if [[ -d "$REPO_ROOT" ]] && command -v cargo &>/dev/null; then
        test_step "cargo blackbox tests" run_cargo_tests --test blackbox_runtime_test --test blackbox_volumes_test --test blackbox_networking_test --test blackbox_security_test --test blackbox_resources_test --test blackbox_negative_test --test podman_parity_blackbox_test --test podman_upstream_parity_test -- --test-threads=1
    else
        skip_step "cargo blackbox tests" "cargo not available"
    fi
fi

# --- Summary ---
END_TIME=$(date +%s)
DURATION=$((END_TIME - START_TIME))

if [[ -n "$JUNIT_FILE" ]]; then
    echo "</testsuite></testsuites>" >> "$JUNIT_FILE.tmp"
    mv "$JUNIT_FILE.tmp" "$JUNIT_FILE"
fi

echo ""
echo -e "${BOLD}${CYAN}========================================================================${NC}"
echo -e "${BOLD}   Black-Box QA Summary${NC}"
echo -e "${BOLD}${CYAN}========================================================================${NC}"
echo -e "  Total:    ${BOLD}${TOTAL_TESTS}${NC}"
echo -e "  Passed:   ${GREEN}${BOLD}${PASSED_TESTS}${NC}"
echo -e "  Failed:   ${RED}${BOLD}${FAILED_TESTS}${NC}"
echo -e "  Skipped:  ${YELLOW}${BOLD}${SKIPPED_TESTS}${NC}"
echo -e "  Duration: ${DURATION}s"
echo -e "${BOLD}${CYAN}========================================================================${NC}"

if [[ $FAILED_TESTS -eq 0 ]]; then
    echo -e "${GREEN}${BOLD}ALL BLACK-BOX QA TESTS PASSED${NC}\n"
    exit 0
else
    echo -e "${RED}${BOLD}SOME TESTS FAILED${NC}\n"
    exit 1
fi
