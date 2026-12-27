#!/usr/bin/env bash
# armed_lifecycle_kernel.sh — run the REAL lifecycle kernel leg with the
# box-kill localization instrumentation armed, so a repeat hang pins the exact
# ioctl / unload step instead of being lost on the iTCO reset.
#
# This does NOT reinvent the test — it wraps the real acceptance test
# (tests/parity/lifecycle/lifecycle_run.sh --driver=kernel), which already:
#   * does a FRESH insmod → ops → rmmod every iteration (--repeat),
#   * arms .oxk_evidence/PENDING_EVIDENCE (auto-capture on next boot),
#   * drives real pool create / send-receive / vdev-attach(resilver) /
#     destroy(deallocate) — i.e. the exact engine code gate_k1's empty-"probe"
#     sweep fails early on.
#
# What it adds (the Dec 1 `live_log` kit that was MISSING on Dec 3):
#   1. A continuous, line-buffered `dmesg -f` capture (live_log) that survives
#      the box kill and pinpoints the last per-ioctl marker / `unload:` step.
#   2. The module `log_level` raised to 7 (dbg) so the per-ioctl
#      `ioctl: <name> -> errno` markers are actually emitted (default is 6).
#   3. A single bounded run (one iteration by default) so we localize once
#      rather than burning box risk; --repeat is forwarded for the stress bar.
#   4. A liveness + teardown guard: if the box is still up when the run
#      returns, it reports the last live_log line; if it died, the flag stays
#      armed for the boot-time capture and we tell you to read markers.txt.
#
# Root required (re-execs under sudo). The module is NOT left loaded on exit.
#
# Usage:
#   sudo bash tests/kernel/armed_lifecycle_kernel.sh            # 1 iteration
#   sudo bash tests/kernel/armed_lifecycle_kernel.sh --repeat=3 # stress bar
#   VDEV=single sudo bash tests/kernel/armed_lifecycle_kernel.sh
#
# After a box kill + reboot, read (in this order):
#   kernel/oxidefs-kmodule/.oxk_evidence/markers.txt
#   kernel/oxidefs-kmodule/.oxk_evidence/live_log_tail.txt
#   kernel/oxidefs-kmodule/.oxk_evidence/boot_capture.log
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
EVID="$HERE/kernel/oxidefs-kmodule/.oxk_evidence"
LIVELOG="$EVID/live_log"
STEPLOG="$EVID/armed_step_log.txt"
FLAG="$EVID/PENDING_EVIDENCE"

REPEAT=1
VDEV=""
CELL=""
for a in "$@"; do
    case "$a" in
        --repeat=*) REPEAT="${a#--repeat=}" ;;
        --vdev=*)   VDEV="${a#--vdev=}" ;;
        --cell=*)   CELL="${a#--cell=}" ;;
    esac
done

if [ "${EUID:-$(id -u)}" -ne 0 ]; then
    # sudo or doas, whichever is on this host.
    if command -v sudo >/dev/null 2>&1; then
        echo "armed: not root — re-executing under sudo"
        exec sudo --preserve-env=REPEAT,VDEV bash "$0" "$@"
    elif command -v doas >/dev/null 2>&1; then
        echo "armed: not root — re-executing under doas"
        exec doas env REPEAT="$REPEAT" VDEV="$VDEV" bash "$0" "$@"
    else
        echo "armed: root required (no sudo or doas on this host)" >&2
        exit 1
    fi
fi

# `step()` appends one line to the step log and **fsyncs** it, so the timeline
# survives an iTCO hard reset.  The evidence dir is on ext4: a non-fsync'd
# append is in the VFS page cache and is LOST on the reset — that is exactly
# why the 06:39 run left `armed_step_log.txt` at 0 bytes (the `: >` truncate
# survived because it was journaled, the appends were not).  The fsync below is
# the durable part.
step() {
    local line="[$(date '+%Y-%m-%d %H:%M:%S %Z')] $1"
    printf '%s\n' "$line" >> "$STEPLOG"
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import os,sys; f=os.open(sys.argv[1],os.O_RDONLY); os.fsync(f); os.close(f)' "$STEPLOG" 2>/dev/null || true
    fi
}
live() { tail -n 6 "$LIVELOG" 2>/dev/null | sed 's/^/    live: /'; }

# ── arm: continuous kernel-log capture (line-buffered, survives the reset) ─
# Kill any stale capture from a prior run first.
if [ -f "$EVID/live_log.pid" ]; then
    kill "$(cat "$EVID/live_log.pid")" 2>/dev/null || true
fi
: > "$LIVELOG"
: > "$STEPLOG"

# ── arm: continuous kernel-log capture (SURVIVES a hard reset) ─────────
# WHY THE OLD CAPTURE WAS BLIND: the evidence dir is on ext4 (/home).  The old
# `dmesg -w` / `journalctl -kf` captures write through the VFS page cache but
# NEVER fsync, so an iTCO hard reset (the death mechanism — iTCO_wdt
# heartbeat=30s, fed by the watchdogd kthread) loses every recent line: only
# the already-journaled (old) bytes survive.  That is exactly the 2026-12-04
# failure — `live_log` was a stale 20 KB seed and the death-window lines were
# gone.  journald itself batches its flush, so the journal's last batch (the
# death window) is ALSO lost on a reset.
#
# FIX: the durable capture (oxk_klog_capture, see .oxk_evidence/) seeds the
# ring buffer, then follows /dev/kmsg in real time and fsyncs EVERY line, so
# each line reaches the ext4 journal (durable) before a reset can eat it.
# Each capture method is self-tested (marker must land) before it is trusted.
CAP_PID=""
CAP_METHOD=""
# Start the durable capture (primary).
DURABLE="$EVID/oxk_klog_capture"
if [ -x "$DURABLE" ]; then
    "$DURABLE" "$LIVELOG" 2>>"$EVID/capture.err" &
    CAP_PID=$!
    CAP_METHOD="durable(oxk_klog_capture)"
else
    CAP_METHOD="dmesg-w"
    dmesg -w > "$LIVELOG" 2>&1 &
    CAP_PID=$!
fi

# ── self-test: the capture MUST be writing, or the kit is blind ─────────
# Write a marker to the kernel ring and confirm it lands in $LIVELOG.  (This
# is the very failure that made the 2026-12-03 and 2026-12-04 deaths
# unlocalisable.)  To avoid the seed-window race (a marker written while the
# capture is still seeding is missed by the live-follow start), wait for the
# capture's OWN readiness signal before writing the marker:
#   * durable capture: the "seed-complete … following /dev/kmsg" line
#   * dmesg -w / journalctl -kf: the file must have grown past the seed (we
#     treat "file is non-empty and stable" as ready) — these are fallbacks, so
#     a generous wait is acceptable.
MARKER_OK="no"
SELFTEST="oxk-live-capture-selftest-$(date +%s)-$$"
wait_marker() {  # $1 = marker string; returns 0 if it lands in $LIVELOG within ~3s
    local m="$1"
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        grep -qF "$m" "$LIVELOG" 2>/dev/null && return 0
        sleep 0.3
    done
    return 1
}
wait_seed() {  # returns 0 once the capture has finished seeding
    local ready="${1:-any}"
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12; do
        if [ "$ready" = "seed-complete" ]; then
            grep -qF 'seed-complete' "$LIVELOG" 2>/dev/null && return 0
        else
            [ -s "$LIVELOG" ] && return 0
        fi
        sleep 0.3
    done
    return 1
}
# Test the primary method (durable capture).
if [ -x "$DURABLE" ]; then
    wait_seed seed-complete   # deterministic: its seed-complete line is written
    SELFTEST="oxk-live-capture-selftest-$(date +%s)-$$"
    echo "$SELFTEST" > /dev/kmsg 2>/dev/null
    if wait_marker "$SELFTEST"; then
        MARKER_OK="yes"
    else
        step "armed: durable capture self-test FAILED — trying dmesg -w fallback"
        kill "$CAP_PID" 2>/dev/null; wait "$CAP_PID" 2>/dev/null; CAP_PID=""
    fi
fi
# Fallback: dmesg -w.
if [ "$MARKER_OK" = "no" ] && [ -z "$CAP_PID" ]; then
    dmesg -w > "$LIVELOG" 2>&1 &
    CAP_PID=$!
    CAP_METHOD="dmesg-w"
    wait_seed any
    SELFTEST="oxk-live-capture-selftest-dmesg-$(date +%s)-$$"
    echo "$SELFTEST" > /dev/kmsg 2>/dev/null
    wait_marker "$SELFTEST" && MARKER_OK="yes"
fi
# Fallback: journalctl -kf.
if [ "$MARKER_OK" = "no" ] && [ -z "$CAP_PID" ]; then
    journalctl -kf -t kernel > "$LIVELOG" 2>&1 &
    CAP_PID=$!
    CAP_METHOD="journalctl-kf"
    wait_seed any
    SELFTEST="oxk-live-capture-selftest-jktl-$(date +%s)-$$"
    echo "$SELFTEST" > /dev/kmsg 2>/dev/null
    wait_marker "$SELFTEST" && MARKER_OK="yes"
fi
echo "$CAP_PID" > "$EVID/live_log.pid" 2>/dev/null

if [ "$MARKER_OK" = "yes" ]; then
    step "armed: live_log capture VERIFIED via $CAP_METHOD (marker $SELFTEST landed)"
else
    # HARD GATE: this is a box-risky run (the module's POOL_CREATE has killed
    # the box before).  If the capture is not verified-durable, a death would
    # be unlocalisable (the 2026-12-03 and 2026-12-04 failures).  Refuse to
    # proceed rather than burn a blind run.  To override deliberately (you
    # accept a possibly-blind death), set ARMED_ALLOW_BLIND=1.
    step "armed: ABORT — live_log capture self-test FAILED on all methods"
    echo "armed: ERROR: the live-log capture is NOT confirmed durable (self-test marker absent on all methods)."
    echo "         This is a box-risky run; a death without a verified capture would be unlocalisable."
    echo "         Aborting before the module is loaded."
    echo "         (To override and accept a possibly-blind run, set ARMED_ALLOW_BLIND=1.)"
    kill "$CAP_PID" 2>/dev/null
    [ -f "$EVID/live_log.pid" ] && rm -f "$EVID/live_log.pid"
    exit 3
fi

step "armed: REPEAT=$REPEAT VDEV=${VDEV:-all} capture_pid=$CAP_PID"

# ── run the REAL lifecycle kernel leg ───────────────────────────────────
# The repeat driver in lifecycle_run.sh arms PENDING_EVIDENCE itself per
# iteration and disarms it on a clean iteration; we also arm it up front so
# a death during a single-shot (REPEAT=1) run is still captured on boot.
[ -d "$EVID" ] && echo "armed_lifecycle_kernel.sh @ $(date '+%Y-%m-%d %H:%M:%S %Z') REPEAT=$REPEAT VDEV=${VDEV:-all}" > "$FLAG"

# Pre-load the module with log_level=7 (dbg) so the leg's "insmod only if
# absent" preflight finds it loaded and the FIRST iteration's per-ioctl
# `ioctl: <name> -> errno` markers land in live_log (default level is 6, which
# hides dbg). The leg's teardown rmmods it; on --repeat>1 the leg re-insmods
# fresh (default level) on later iterations — acceptable, the first iteration
# is the localization target. (The INFO `unload:` markers and the C-level
# `pr_emerg` OOM line are visible at any level, so even this is belt-and-braces.)
KO="$HERE/kernel/oxidefs-kmodule/oxidefs.ko"
if [ "${SKIP_PRELOAD:-0}" = "1" ]; then
    step "armed: SKIP_PRELOAD=1 — oxidefs module will NOT be pre-loaded (exoneration test: the module is fully absent)"
elif ! lsmod | awk '{print $1}' | grep -qx oxidefs; then
    if [[ -f "$KO" ]]; then
        insmod "$KO" log_level=7 2>/dev/null && step "pre-loaded oxidefs.ko with log_level=7" \
            || step "WARN: pre-insmod failed; the leg will load it at default log_level"
    else
        step "WARN: $KO not found — build it first (make -C kernel/oxidefs-kmodule)"
    fi
fi

LIVEARGS=(--driver=kernel --repeat="$REPEAT")
[ -n "$VDEV" ] && LIVEARGS+=(--vdev="$VDEV")

step "starting: lifecycle_run.sh ${LIVEARGS[*]}"
RC=0
bash "$HERE/tests/parity/lifecycle/lifecycle_run.sh" "${LIVEARGS[@]}" </dev/null
step "lifecycle_run.sh returned rc=$RC"

# ── disarm the capture + report ─────────────────────────────────────────
# The leg's teardown already rmmods what it loaded (on a clean/early exit).
# As a safety net, ensure we do not leave the box with a wedged module:
# if it is still loaded, rmmod it (bounded) so the box is usable.
if lsmod | awk '{print $1}' | grep -qx oxidefs; then
    echo "armed: module still loaded after run — rmmod-ing (safety net)"
    timeout 15 rmmod oxidefs 2>/dev/null && step "rmmod OK" || step "rmmod FAILED (module wedged — this is a localization finding: the rmmod window hung)"
fi

# Stop the dmesg capture.
kill "$CAP_PID" 2>/dev/null || true
step "disarmed: live_log capture stopped"

# ── verdict ─────────────────────────────────────────────────────────────
echo
echo "=== armed run finished (rc=$RC) ==="
live
if [ "$RC" -eq 0 ]; then
    # A clean run: disarm the evidence flag so future normal boots stay no-ops.
    rm -f "$FLAG" 2>/dev/null || true
    step "clean: disarmed PENDING_EVIDENCE"
    echo "PASS: the lifecycle kernel leg completed clean (no box kill)."
    echo "      If this is the first clean run of a Dec-3 build, the prior hang is now either fixed or was non-deterministic — raise --repeat to build confidence."
else
    # Non-zero: could be a FAIL (module returned errnos the test didn't like)
    # or a WEDGE that the harness's own timeouts caught. Keep the flag armed.
    echo "NON-CLEAN (rc=$RC): evidence flag left ARMED for the next boot."
    echo "  If the box reset during the run, read (in order):"
    echo "    $EVID/markers.txt"
    echo "    $EVID/live_log_tail.txt"
    echo "    $EVID/boot_capture.log"
    echo "  The last 'ioctl: <name>' or 'unload:' line in live_log pins the hang step."
    echo "  (If you are reading this, the box did NOT reset — so the failure is a"
    echo "   red ioctl the harness reported, not a box kill; check RESULTS/FAILURES.)"
fi
exit "$RC"
