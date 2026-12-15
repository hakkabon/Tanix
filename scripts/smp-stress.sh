#!/usr/bin/env bash
# Repeated SMP boots — stress the secondary bring-up and scheduler race
# window.
#
# The SMP boot race fixed in 0d42e4f (a timer tick landing inside a
# secondary's first lock/context-switch window) was intermittent: one clean
# boot proves little.  This job boots the same kernel N times and asserts,
# on every iteration, that each secondary:
#   • got a successful PSCI CPU_ON,
#   • reached EL1 and armed its per-CPU tick,
#   • parked in its own idle slot (scheduler live on that core),
# and that the scheduler-heavy demos (phase 4, CAN IPC round trip, RTOS
# tenant preemption) complete with no panic in the console log.
#
# Usage:
#   scripts/smp-stress.sh [--iterations N] [--smp N] [--timeout SEC]
#       [--kernel PATH] [--qemu-arg ARG]...
#
# Environment defaults: PROFILE=debug, ITERATIONS=10, SMP=4, TIMEOUT=45.
# Requires a kernel with embedded servers, e.g. `just kernel-phase11`.
#
# Logs are kept under $SMP_STRESS_LOG_DIR (default: a fresh mktemp -d) so a
# failed iteration can be inspected without re-running the boot.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROFILE="${PROFILE:-debug}"
ITERATIONS="${ITERATIONS:-10}"
SMP="${SMP:-4}"
TIMEOUT="${TIMEOUT:-45}"
KERNEL="${KERNEL:-${REPO_ROOT}/target/aarch64-unknown-none/${PROFILE}/tanix-kernel}"
declare -a QEMU_EXTRA=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --iterations) ITERATIONS="$2"; shift 2 ;;
        --smp) SMP="$2"; shift 2 ;;
        --timeout) TIMEOUT="$2"; shift 2 ;;
        --kernel) KERNEL="$2"; shift 2 ;;
        --qemu-arg) QEMU_EXTRA+=("$2"); shift 2 ;;
        *) echo "error: unknown argument '$1'" >&2; exit 2 ;;
    esac
done

if ! [[ "${ITERATIONS}" =~ ^[0-9]+$ ]] || (( ITERATIONS < 1 )); then
    echo "error: --iterations must be a positive integer (got '${ITERATIONS}')" >&2
    exit 2
fi
if ! [[ "${SMP}" =~ ^[0-9]+$ ]] || (( SMP < 1 )); then
    echo "error: --smp must be a positive integer (got '${SMP}')" >&2
    exit 2
fi
if (( SMP > 4 )); then
    echo "error: the kernel supports MAX_CPUS=4 (got --smp ${SMP})" >&2
    exit 2
fi
if [[ ! -f "${KERNEL}" ]]; then
    echo "error: kernel not found at ${KERNEL}" >&2
    echo "       run 'just kernel-phase11' first." >&2
    exit 1
fi

LOGDIR="${SMP_STRESS_LOG_DIR:-}"
if [[ -z "${LOGDIR}" ]]; then
    LOGDIR="$(mktemp -d "${TMPDIR:-/tmp}/tanix-smp-stress.XXXXXX")"
fi
mkdir -p "${LOGDIR}"

IDLE_SLOT_BASE=24
# The markers and QEMU args are identical each iteration; build once.
declare -a ARGS=(--machine virt --kernel "${KERNEL}" --smp "${SMP}"
    --timeout "${TIMEOUT}" --settle 1
    --forbid "[PANIC]" --forbid "unhandled sync exception")
for ((cpu = 1; cpu < SMP; cpu++)); do
    ARGS+=(--expect "smp: PSCI CPU_ON(cpu ${cpu})")
    ARGS+=(--expect "smp: CPU ${cpu} up at EL1")
    ARGS+=(--expect "smp: CPU ${cpu} parked in idle slot $((IDLE_SLOT_BASE + cpu - 1))")
done
ARGS+=(--expect "phase 4: Minix-style server demo complete")
ARGS+=(--expect "can-demo: IPC round trip OK")
ARGS+=(--expect "phase 21: co-tenant RTOS demo complete")
if [[ ${#QEMU_EXTRA[@]} -gt 0 ]]; then
    for arg in "${QEMU_EXTRA[@]}"; do
        ARGS+=(--qemu-arg "${arg}")
    done
fi

echo "SMP stress: ${ITERATIONS} boots, -smp ${SMP}, timeout ${TIMEOUT}s"
echo "kernel: ${KERNEL}"
echo "logs:   ${LOGDIR}"

PASSED=0
for ((i = 1; i <= ITERATIONS; i++)); do
    LOG="${LOGDIR}/boot-${i}.log"
    echo "── SMP boot ${i}/${ITERATIONS} ──"
    if ! "${REPO_ROOT}/scripts/boot-test.sh" --log "${LOG}" "${ARGS[@]}"; then
        echo "FAIL: SMP boot ${i}/${ITERATIONS} (console log: ${LOG})"
        exit 1
    fi
    PASSED=$((PASSED + 1))
done

echo "──────────────────────────────────────────────"
echo "PASS ${PASSED}/${ITERATIONS} SMP boots (no panic, all secondaries online)"
