#!/usr/bin/env bash
# 43_PLAN_LAYER_01_missing_algorithms.md §6 layer 5 — the parity algorithm
# matrix (live OpenZFS, C side), the opt-in green gate (§9).
#
#   make parity-algs
#
# For every *user-selectable* Layer-1 algorithm: create a live OpenZFS pool
# with that option, assert the option is engaged, write 4 MiB of random data
# through a genuine ZFS mount, read it back (cmp), assert the pool reports
# "No known data errors", and tear down.
#
#   row                              engaged on the C side as
#   ───────────────────────────────  ─────────────────────────────────────────────────────
#   algs-fletcher2                   zfs set checksum=fletcher2
#   algs-fletcher4                   zfs set checksum=fletcher4        (the `on` default)
#   algs-noparity                    zfs set checksum=off              (the NOPARITY option)
#   algs-sha256 / algs-sha512        zfs set checksum=<alg>
#   algs-skein / algs-edonr / algs-blake3
#                                    zfs set checksum=<alg>
#   algs-aes-128-gcm / algs-aes-192-gcm / algs-aes-256-gcm
#                                    zpool create -O encryption=aes-*-gcm  (raw 32-byte key)
#   algs-aes-128-ccm / algs-aes-192-ccm / algs-aes-256-ccm
#                                    zpool create -O encryption=aes-*-ccm
#   algs-zle / algs-lz4 / algs-lzjb / algs-gzip-6 / algs-zstd
#                                    zpool create -O compression=<alg>
#   algs-verify-f4                   checksum=fletcher4; one on-disk bitflip must fail the read
#   algs-dedup-2way                  zpool create -O dedup=on; two identical files stored once
#   algs-combo-zstd-aes192gcm-f4     compression=zstd + encryption=aes-192-gcm + checksum=fletcher4
#   algs-combo-lzjb-ccm256-sha256    compression=lzjb + encryption=aes-256-ccm + checksum=sha256
#
# Recorded SKIP (not exercisable as user options on a live pool):
#   algs-zilog / algs-zilog2 / algs-label / algs-gang_header — internal
#     ZIL / label / gang-header checksums; `zfs set` in this ZFS build
#     rejects them (allowed: on|off|fletcher2|fletcher4|sha256|sha512|
#     skein|edonr|blake3). Their byte parity is pinned by the C-oracle
#     golden vectors (`make golden`) + unit tests, not a live pool (§1).
#   algs-interop-A2B / algs-interop-B2A — block-level Rust↔C exchange:
#     the K8/K9 ZPL binary-compat gate, a separate effort (cf. the I01/I02
#     self-skip in run.sh). The Rust engine's transforms are byte-pinned
#     by the C-oracle golden vectors (layer 2) and the pipeline tests.
#   keyfile mode (encryption keyformat=keyfile) — **not yet supported** in
#     the Rust engine. `derive_data_key` + `wrap_key`/`unwrap_key` are
#     byte-pinned against the C oracle (`keywrap_matches_c_oracle`), but a
#     live `keyformat=keyfile` pool row is intentionally NOT run here
#     (90-register §3.7, "live row only after keyfile support"). Do not add
#     a `algs-keyfile` row until that lands.
#
# zstd (T4b/T4c) is implemented: the live row above proves the C side
# accepts a `compression=zstd` pool + I/O; the Rust-side byte parity is
# pinned by the C-oracle integration test (`zstd_oracle`, both directions)
# and the `no_std` + `zstd` round-trip tests (43-plan §4.3).
#
# Prerequisites (otherwise all rows are recorded SKIP, documented):
#   zpool + zfs, root or sudo, a writable vdev location, and a working
#   ZFS mount (scratch-pool preflight, the k4_matrix pattern — without it
#   the round-trips would land on the *underlying* filesystem and prove
#   nothing).
#
# Results are appended to results/summary.tsv (`zfs <row> <PASS|FAIL|SKIP>`);
# exits non-zero on any FAIL. Only its own `algt_*` pools are created and
# destroyed — the host's other pools are never touched. Teardown on EXIT.
set -u
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../.." && pwd)"
RESULTS="$HERE/results"
WORK="$RESULTS/work/algmatrix"
ALT="$WORK/altroot"
CTIMEOUT=25
VDEV_MB=64

mkdir -p "$WORK" "$ALT"

if [ "$(id -u)" -eq 0 ]; then
    SUDO=()
else
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required (no sudo or doas on this host)\n' >&2; exit 1; }
    SUDO=("$SUDO_BIN")
fi

# ── recording (run.sh convention: backend \t testid \t status) ──────────
# Prune this harness's previous rows so re-runs do not grow the log forever.
if [ -f "$RESULTS/summary.tsv" ]; then
    TAB="$(printf '\t')"
    TMP="$RESULTS/summary.tsv.tmp"
    grep -v -E "^zfs${TAB}algs-" "$RESULTS/summary.tsv" > "$TMP" 2>/dev/null || true
    mv "$TMP" "$RESULTS/summary.tsv"
    : >> "$RESULTS/summary.tsv"
fi

PASS=0; FAIL=0; SKIPPED=0
record() { # row status
    printf '%s\t%s\t%s\n' zfs "$1" "$2" >> "$RESULTS/summary.tsv"
}
ok()    { printf '  ok    %s\n' "$*"; PASS=$((PASS+1)); }
bad()   { printf '  FAIL  %s\n' "$*"; FAIL=$((FAIL+1)); }
skip()  { printf '  SKIP  %s\n' "$*"; SKIPPED=$((SKIPPED+1)); }
step()  { printf '\n── %s\n' "$*"; }

# c <cmd...> — C-side command, timeout-bounded; prints output on failure.
c() {
    local out rc
    out="$("${SUDO[@]}" timeout "$CTIMEOUT" "$@" 2>&1)"; rc=$?
    if [ "$rc" -ne 0 ]; then
        printf '        (rc=%d)\n' "$rc"
        printf '%s\n' "$out" | sed 's/^/        /'
    fi
    return "$rc"
}

# c_get <cmd...> — C-side command, output into $CGOUT, rc to the caller.
c_get() {
    local rc
    CGOUT="$("${SUDO[@]}" timeout "$CTIMEOUT" "$@" 2>&1)"; rc=$?
    if [ "$rc" -ne 0 ]; then
        printf '%s\n' "$CGOUT" | sed 's/^/        /'
    fi
    return "$rc"
}

# ── teardown state (the EXIT trap covers every path) ────────────────────
CURRENT=""
teardown() {
    if [ -n "$CURRENT" ]; then
        "${SUDO[@]}" timeout 15 zfs unmount "$CURRENT" 2>/dev/null || true
        "${SUDO[@]}" timeout 15 zpool destroy -f "$CURRENT" 2>/dev/null || true
    fi
    # Sweep any leftover algt_* pools from an earlier aborted run — never
    # the host's other pools.
    if command -v zpool >/dev/null 2>&1; then
        local p
        for p in $("${SUDO[@]}" timeout 15 zpool list -H -o name 2>/dev/null); do
            case "$p" in
                algt_*) "${SUDO[@]}" timeout 15 zpool destroy -f "$p" 2>/dev/null || true ;;
            esac
        done
    fi
    rm -f "$WORK"/key-algs-* 2>/dev/null || true
}
trap teardown EXIT

# ══════════════════ prerequisites ══════════════════
PREFLIGHT_OK=1
PREFLIGHT_REASON=""

# A scratch pool proves a genuine ZFS mount exists (k4_matrix pattern):
# `zfs mount` can return rc=0 while the dataset never mounts and the I/O
# lands on the underlying filesystem (the ext4 stub) — a false PASS.
zfs_mount_capability() {
    local img="$WORK/algt_zcap.img" alt="$WORK/algt_zcap-alt" ds
    local rc=0
    # Defensive: a crashed preflight may have left our own scratch pool.
    "${SUDO[@]}" timeout 15 zpool destroy -f algt_zcap 2>/dev/null || true
    mkdir -p "$alt"
    [ -d /proc/fs/zfs ] || [ -d /proc/spl/kstat/zfs ] || rc=1
    if [ "$rc" -eq 0 ]; then
        # 64M: this ZFS build enforces a 64M minimum vdev size
        # ("one or more devices is less than the minimum size (64M)").
        dd if=/dev/zero of="$img" bs=1M count=64 status=none || rc=1
        "${SUDO[@]}" timeout "$CTIMEOUT" zpool create -o "altroot=$alt" algt_zcap "$img" >/dev/null 2>&1 || rc=1
    fi
    if [ "$rc" -eq 0 ]; then
        "${SUDO[@]}" timeout "$CTIMEOUT" zfs create algt_zcap/ds >/dev/null 2>&1 || rc=1
        # The dataset is auto-mounted at create time: unmount (best-effort)
        # so the mount below is deterministic (the k4 A→B pattern).
        "${SUDO[@]}" timeout "$CTIMEOUT" zfs unmount algt_zcap/ds >/dev/null 2>&1 || true
        "${SUDO[@]}" timeout "$CTIMEOUT" zfs mount algt_zcap/ds >/dev/null 2>&1 || rc=1
        ds="$alt/algt_zcap/ds"
        # A genuine ZFS mount, not the underlying filesystem's stub dir.
        if [ "$rc" -eq 0 ] && [ "$(stat -f -c %T "$ds" 2>/dev/null)" != "zfs" ]; then
            rc=1
        fi
        # A clean unmount proves the dataset was really mounted.
        if [ "$rc" -eq 0 ]; then
            "${SUDO[@]}" timeout "$CTIMEOUT" zfs unmount algt_zcap/ds >/dev/null 2>&1 || rc=1
        fi
        "${SUDO[@]}" timeout "$CTIMEOUT" zpool destroy -f algt_zcap >/dev/null 2>&1 || true
    fi
    rm -f "$img"
    rm -rf "$alt"
    [ "$rc" -eq 0 ]
}

check_prereqs() {
    if ! command -v zpool >/dev/null 2>&1; then
        PREFLIGHT_OK=0; PREFLIGHT_REASON="zpool not found (no OpenZFS)"; return 1
    fi
    if ! command -v zfs >/dev/null 2>&1; then
        PREFLIGHT_OK=0; PREFLIGHT_REASON="zfs not found (no OpenZFS)"; return 1
    fi
    if [ "$(id -u)" -ne 0 ] && ! command -v sudo >/dev/null 2>&1 && ! command -v doas >/dev/null 2>&1; then
        PREFLIGHT_OK=0; PREFLIGHT_REASON="root or sudo/doas required"; return 1
    fi
    if ! dd if=/dev/zero of="$WORK/pf.img" bs=1M count=1 status=none 2>/dev/null; then
        PREFLIGHT_OK=0; PREFLIGHT_REASON="vdev location not writable"; return 1
    fi
    rm -f "$WORK/pf.img"
    if ! zfs_mount_capability; then
        PREFLIGHT_OK=0; PREFLIGHT_REASON="ZFS mount unavailable (no zfs kstat or scratch mount failed)"
        return 1
    fi
    return 0
}

# ══════════════════ shared row steps ══════════════════
# roundtrip <pool> <row> — 4 MiB urandom write → read → cmp.
roundtrip() {
    local pool="$1" row="$2"
    local mp="$ALT/$pool" ref="$WORK/$row.ref" readback="$WORK/$row.read"
    dd if=/dev/urandom of="$ref" bs=1M count=4 status=none || return 1
    c sh -c "dd if=$ref of=$mp/io.bin bs=1M count=4 status=none" || return 1
    c sh -c "dd if=$mp/io.bin of=$readback bs=1M count=4 status=none" || return 1
    if c cmp -s "$ref" "$readback"; then
        ok "$row: 4 MiB roundtrip (write/read/cmp)"
    else
        return 1
    fi
}

# pool_status_ok <pool> <row> — assert "No known data errors".
pool_status_ok() {
    local pool="$1" row="$2"
    local out rc
    out="$("${SUDO[@]}" timeout "$CTIMEOUT" zpool status "$pool" 2>&1)"; rc=$?
    if [ "$rc" -ne 0 ]; then
        printf '%s\n' "$out" | sed 's/^/        /'
        return 1
    fi
    case "$out" in
        *"No known data errors"*) ok "$row: no known data errors" ;;
        *) printf '%s\n' "$out" | sed 's/^/        /'; return 1 ;;
    esac
}

# to_bytes <size> — this build reports sizes human ("8.20M") even with
# `zfs get -H` (upstream returns raw bytes) — normalize both shapes to bytes.
to_bytes() {
    local v="$1" mult=1
    case "$v" in
        *K) mult=1024;         v="${v%K}" ;;
        *M) mult=1048576;      v="${v%M}" ;;
        *G) mult=1073741824;   v="${v%G}" ;;
        *T) mult=1099511627776; v="${v%T}" ;;
    esac
    awk -v n="$v" -v m="$mult" 'BEGIN { printf "%d", n * m }'
}

# ══════════════════ one matrix row ══════════════════
# run_checksum_row <row> <propval> <pool>
run_checksum_row() {
    local row="$1" propval="$2" pool="$3"
    local vdev="$WORK/$pool.img"
    step "row: checksum $row"

    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    if ! c zpool create -o "altroot=$ALT" "$pool" "$vdev"; then
        bad "$row: zpool create"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    if ! c zfs set checksum="$propval" "$pool"; then
        bad "$row: zfs set checksum=$propval (not selectable in this build)"; record "$row" FAIL; return 1
    fi
    if ! c_get zfs get -H -o value checksum "$pool"; then
        bad "$row: zfs get checksum"; record "$row" FAIL; return 1
    fi
    if [ "$CGOUT" != "$propval" ]; then
        bad "$row: expected checksum=$propval, got $CGOUT"; record "$row" FAIL; return 1
    fi
    ok "$row: engaged (checksum=$CGOUT)"
    # Auto-mounted at create time: unmount (best-effort) so the mount below is deterministic.
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    if ! c zfs mount "$pool"; then
        bad "$row: zfs mount"; record "$row" FAIL; return 1
    fi
    if ! roundtrip "$pool" "$row"; then
        bad "$row: 4 MiB write/read/cmp"; record "$row" FAIL; return 1
    fi
    if ! pool_status_ok "$pool" "$row"; then
        bad "$row: zpool status (data errors)"; record "$row" FAIL; return 1
    fi
    c zfs unmount "$pool" 2>/dev/null || true
    if ! c zpool destroy "$pool"; then
        bad "$row: zpool destroy (teardown)"; record "$row" FAIL; return 1
    fi
    CURRENT=""
    record "$row" PASS
    ok "$row: PASS"
}

# run_cipher_row <row> <alg> <pool>
run_cipher_row() {
    local row="$1" alg="$2" pool="$3"
    local vdev="$WORK/$pool.img" key="$WORK/key-$row"
    step "row: cipher $row"

    # This ZFS build requires a 32-byte raw key even for the 192-bit ciphers
    # ("Raw key too short (expected 32)") — one key size fits every row.
    head -c 32 /dev/urandom > "$key"
    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    if ! c zpool create -O "encryption=$alg" -O keyformat=raw -O "keylocation=file://$key" \
        -o "altroot=$ALT" "$pool" "$vdev"; then
        bad "$row: zpool create (encryption=$alg)"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    # `encryption` is a dataset (not pool) property in this ZFS build —
    # `zpool get` rejects it; the pool-root dataset carries it.
    if ! c_get zfs get -H -o value encryption "$pool"; then
        bad "$row: zfs get encryption"; record "$row" FAIL; return 1
    fi
    if [ "$CGOUT" != "$alg" ]; then
        bad "$row: expected encryption=$alg, got $CGOUT"; record "$row" FAIL; return 1
    fi
    ok "$row: engaged (encryption=$CGOUT)"
    # Auto-mounted at create time: unmount (best-effort) so the mount below is deterministic.
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    if ! c zfs mount "$pool"; then
        bad "$row: zfs mount"; record "$row" FAIL; return 1
    fi
    if ! roundtrip "$pool" "$row"; then
        bad "$row: 4 MiB write/read/cmp"; record "$row" FAIL; return 1
    fi
    if ! pool_status_ok "$pool" "$row"; then
        bad "$row: zpool status (data errors)"; record "$row" FAIL; return 1
    fi
    c zfs unmount "$pool" 2>/dev/null || true
    if ! c zpool destroy "$pool"; then
        bad "$row: zpool destroy (teardown)"; record "$row" FAIL; return 1
    fi
    CURRENT=""
    record "$row" PASS
    ok "$row: PASS"
}

# run_compress_row <row> <propval> <pool>
run_compress_row() {
    local row="$1" propval="$2" pool="$3"
    local vdev="$WORK/$pool.img"
    step "row: compression $row"

    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    if ! c zpool create -O "compression=$propval" -o "altroot=$ALT" "$pool" "$vdev"; then
        bad "$row: zpool create (compression=$propval)"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    # `compression` is a dataset property (pool-root dataset carries it).
    if ! c_get zfs get -H -o value compression "$pool"; then
        bad "$row: zfs get compression"; record "$row" FAIL; return 1
    fi
    # This build stores gzip at its *default* level as plain `gzip`
    # (gzip-1/gzip-9 keep their level suffix) — gzip ≡ gzip-6 for engagement.
    local want="$propval" got="$CGOUT"
    case "$want" in gzip-6) want=gzip ;; esac
    case "$got"  in gzip-6) got=gzip  ;; esac
    if [ "$got" != "$want" ]; then
        bad "$row: expected compression=$propval, got $CGOUT"; record "$row" FAIL; return 1
    fi
    ok "$row: engaged (compression=$CGOUT)"
    # Auto-mounted at create time: unmount (best-effort) so the mount below is deterministic.
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    if ! c zfs mount "$pool"; then
        bad "$row: zfs mount"; record "$row" FAIL; return 1
    fi
    if ! roundtrip "$pool" "$row"; then
        bad "$row: 4 MiB write/read/cmp"; record "$row" FAIL; return 1
    fi
    if ! pool_status_ok "$pool" "$row"; then
        bad "$row: zpool status (data errors)"; record "$row" FAIL; return 1
    fi
    c zfs unmount "$pool" 2>/dev/null || true
    if ! c zpool destroy "$pool"; then
        bad "$row: zpool destroy (teardown)"; record "$row" FAIL; return 1
    fi
    CURRENT=""
    record "$row" PASS
    ok "$row: PASS"
}

# run_verify_row <row> <pool> — the checksum actually *verifies*: one byte of
# a real data block is corrupted on disk (the vdev image) and the read-back
# must fail (EIO) — silent data is the worst outcome (a corruption the
# checksum missed). Export before the bitflip frees the pool's ARC entries
# so the read cannot be served from a stale cache.
#
# Locating the block without zdb (this build's zpool cache is empty, so zdb
# cannot open the pool): the file is written from /dev/urandom — a
# /dev/zero file would be a ZFS *hole* (no on-disk block to corrupt) — and
# random data is ZLE-incompressible, so its payload is stored raw and a
# unique 32-byte window of it can be located in the image by pattern match.
# After the export, the image's on-disk state is the only truth. File vdevs
# import with `zpool import -d <dir>`, and the post-import mount point comes
# from the `mountpoint` property (altroot is not retained across import).
run_verify_row() {
    local row="$1" pool="$2"
    local vdev="$WORK/$pool.img" ref="$WORK/$row.ref" pat="$WORK/$row.pat"
    step "row: verify $row (on-disk bitflip detection, checksum=fletcher4)"

    dd if=/dev/urandom of="$ref" bs=1M count=1 status=none || return 1
    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    if ! c zpool create -o "altroot=$ALT" "$pool" "$vdev"; then
        bad "$row: zpool create"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    # fletcher4 is the `on` default — pin it explicitly (the most-used
    # checksum; 90-register §3.1).
    c zfs set checksum=fletcher4 "$pool" >/dev/null 2>&1 || true
    # Auto-mounted at create time: unmount (best-effort) so the mount below is deterministic.
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    if ! c zfs mount "$pool"; then
        bad "$row: zfs mount"; record "$row" FAIL; return 1
    fi
    if ! c sh -c "dd if=$ref of=$ALT/$pool/v.bin bs=1M count=1 status=none"; then
        bad "$row: write"; record "$row" FAIL; return 1
    fi
    "${SUDO[@]}" timeout 15 sync >/dev/null 2>&1 || true

    # A unique 32-byte window of the (random) payload — metadata holds
    # checksums, not content, so its only on-disk occurrence is the file's
    # own data block.
    dd if="$ref" bs=1 skip=1000 count=32 of="$pat" status=none || return 1
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    "${SUDO[@]}" timeout "$CTIMEOUT" zpool export "$pool" >/dev/null 2>&1 || true
    local off
    off="$(grep -aobF -f "$pat" "$vdev" 2>/dev/null | head -1 | cut -d: -f1)"
    if [ -z "$off" ]; then
        c zpool import -d "$WORK" "$pool" >/dev/null 2>&1 || true
        c zfs unmount "$pool" >/dev/null 2>&1 || true
        c zpool destroy "$pool" >/dev/null 2>&1 || true
        CURRENT=""
        skip "$row: data block not locatable in the vdev image in this build — the C-side verify path stays pinned by the golden vectors"
        record "$row" SKIP
        return 0
    fi

    # Corrupt one byte inside that data block of the image.
    "${SUDO[@]}" timeout 15 dd if=/dev/zero of="$vdev" bs=1 seek=$((off + 16)) count=1 conv=notrunc status=none >/dev/null 2>&1 || true
    if ! "${SUDO[@]}" timeout "$CTIMEOUT" zpool import -d "$WORK" "$pool" >/dev/null 2>&1; then
        bad "$row: zpool import"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    local mp
    mp="$("${SUDO[@]}" timeout 15 zfs get -H -o value mountpoint "$pool" 2>/dev/null)"
    [ -n "$mp" ] || mp="/$pool"

    # The checksum-verified read must FAIL — the bitflip must be detected.
    local rc=0
    "${SUDO[@]}" timeout "$CTIMEOUT" dd if="$mp/v.bin" of="$WORK/$row.read" bs=1M count=1 status=none >/dev/null 2>&1 || rc=$?
    if [ "$rc" -ne 0 ]; then
        ok "$row: bitflip @ $((off + 16)) detected (read failed, no silent data)"
    else
        c zfs unmount "$pool" >/dev/null 2>&1 || true
        c zpool destroy "$pool" >/dev/null 2>&1 || true
        CURRENT=""
        bad "$row: bitflip @ $((off + 16)) NOT detected (read succeeded — stale cache or checksum bypass)"
        record "$row" FAIL
        return 1
    fi
    c zfs unmount "$pool" 2>/dev/null || true
    if ! c zpool destroy "$pool"; then
        bad "$row: zpool destroy (teardown)"; record "$row" FAIL; return 1
    fi
    CURRENT=""
    record "$row" PASS
    ok "$row: PASS"
}

# run_dedup_row <row> <pool> — dedup=on: two identical 4 MiB files are
# stored once (used < logical, i.e. dedup_ratio = logical/used > 1.0) and
# both consumers read back byte-exact data (the 2-way read path over one
# shared block set).
run_dedup_row() {
    local row="$1" pool="$2"
    local vdev="$WORK/$pool.img" ref="$WORK/$row.ref"
    step "row: dedup $row (two identical files, one copy on disk)"

    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    if ! c zpool create -O dedup=on -o "altroot=$ALT" "$pool" "$vdev"; then
        bad "$row: zpool create (dedup=on)"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    if ! c_get zfs get -H -o value dedup "$pool"; then
        bad "$row: zfs get dedup"; record "$row" FAIL; return 1
    fi
    if [ "$CGOUT" != "on" ]; then
        bad "$row: expected dedup=on, got $CGOUT"; record "$row" FAIL; return 1
    fi
    ok "$row: engaged (dedup=$CGOUT)"
    # Auto-mounted at create time: unmount (best-effort) so the mount below is deterministic.
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    if ! c zfs mount "$pool"; then
        bad "$row: zfs mount"; record "$row" FAIL; return 1
    fi
    dd if=/dev/urandom of="$ref" bs=1M count=4 status=none || return 1
    if ! c sh -c "dd if=$ref of=$ALT/$pool/a.bin bs=1M count=4 status=none"; then
        bad "$row: write A"; record "$row" FAIL; return 1
    fi
    # ZFS dedup registers blocks in its table at txg commit — two identical
    # files written in one burst (one txg) are both stored. `sync` forces
    # the commit between the two writes so B's blocks can dedup against A's.
    "${SUDO[@]}" timeout 15 sync >/dev/null 2>&1 || true
    sleep 1
    if ! c cp "$ALT/$pool/a.bin" "$ALT/$pool/b.bin"; then
        bad "$row: write B (identical copy)"; record "$row" FAIL; return 1
    fi
    "${SUDO[@]}" timeout 15 sync >/dev/null 2>&1 || true

    # Both consumers read back exactly what they wrote (2-way read).
    if ! c cmp -s "$ref" "$ALT/$pool/a.bin"; then
        bad "$row: A read-back mismatch"; record "$row" FAIL; return 1
    fi
    if ! c cmp -s "$ref" "$ALT/$pool/b.bin"; then
        bad "$row: B read-back mismatch"; record "$row" FAIL; return 1
    fi
    ok "$row: A + B both byte-exact (2-way read over shared blocks)"

    # 8 MiB logical must occupy strictly less than 8 MiB on disk.
    if ! c_get zfs get -H -o value used "$pool"; then
        bad "$row: zfs get used"; record "$row" FAIL; return 1
    fi
    local usedb
    usedb="$(to_bytes "$CGOUT")"
    if [ "$usedb" -lt 8388608 ] 2>/dev/null; then
        ok "$row: dedup_ratio > 1.0 (used $CGOUT [$usedb B] < 8388608 for 8 MiB logical)"
    else
        bad "$row: used $CGOUT [$usedb B] >= 8388608 — dedup not engaged"; record "$row" FAIL; return 1
    fi
    c zfs unmount "$pool" 2>/dev/null || true
    if ! c zpool destroy "$pool"; then
        bad "$row: zpool destroy (teardown)"; record "$row" FAIL; return 1
    fi
    CURRENT=""
    record "$row" PASS
    ok "$row: PASS"
}

# run_combo_row <row> <pool> <checksum> [-O key=value ...] — the whole
# pipeline engaged at once (compression + encryption + checksum); the
# strongest live evidence that the C-side transforms compose. Every -O
# option is asserted engaged before the round-trip.
run_combo_row() {
    local row="$1" pool="$2" cksum="$3"
    shift 3
    local vdev="$WORK/$pool.img" key="$WORK/key-$row"
    step "row: combo $row ($* + checksum=$cksum)"

    # Same 32-byte raw-key contract as the cipher rows (one key size fits
    # every cipher in this ZFS build).
    head -c 32 /dev/urandom > "$key"
    dd if=/dev/zero of="$vdev" bs=1M count="$VDEV_MB" status=none
    if ! c zpool create "$@" -O keyformat=raw -O "keylocation=file://$key" \
        -o "altroot=$ALT" "$pool" "$vdev"; then
        bad "$row: zpool create (combo)"; record "$row" FAIL; return 1
    fi
    CURRENT="$pool"
    if ! c zfs set checksum="$cksum" "$pool"; then
        bad "$row: zfs set checksum=$cksum"; record "$row" FAIL; return 1
    fi
    # Every -O k=v must be engaged, plus the checksum.
    local kv prop want
    for kv in "$@"; do
        case "$kv" in
            -O) continue ;;
            *=*)
                prop="${kv%%=*}"; want="${kv#*=}"
                if ! c_get zfs get -H -o value "$prop" "$pool"; then
                    bad "$row: zfs get $prop"; record "$row" FAIL; return 1
                fi
                if [ "$CGOUT" != "$want" ]; then
                    bad "$row: expected $prop=$want, got $CGOUT"; record "$row" FAIL; return 1
                fi
                ok "$row: engaged ($prop=$CGOUT)"
                ;;
        esac
    done
    if ! c_get zfs get -H -o value checksum "$pool"; then
        bad "$row: zfs get checksum"; record "$row" FAIL; return 1
    fi
    if [ "$CGOUT" != "$cksum" ]; then
        bad "$row: expected checksum=$cksum, got $CGOUT"; record "$row" FAIL; return 1
    fi
    ok "$row: engaged (checksum=$CGOUT)"
    # Auto-mounted at create time: unmount (best-effort) so the mount below is deterministic.
    "${SUDO[@]}" timeout 15 zfs unmount "$pool" >/dev/null 2>&1 || true
    if ! c zfs mount "$pool"; then
        bad "$row: zfs mount"; record "$row" FAIL; return 1
    fi
    if ! roundtrip "$pool" "$row"; then
        bad "$row: 4 MiB write/read/cmp"; record "$row" FAIL; return 1
    fi
    if ! pool_status_ok "$pool" "$row"; then
        bad "$row: zpool status (data errors)"; record "$row" FAIL; return 1
    fi
    c zfs unmount "$pool" 2>/dev/null || true
    if ! c zpool destroy "$pool"; then
        bad "$row: zpool destroy (teardown)"; record "$row" FAIL; return 1
    fi
    CURRENT=""
    record "$row" PASS
    ok "$row: PASS"
}

# ── documented SKIP rows (recorded on every run) ───────────────────────
record_documented_skips() {
    skip "algs-zilog: internal ZIL checksum — not user-selectable (zfs set rejects it); parity pinned by C-oracle golden vectors + unit tests (43-plan §1)"
    record "algs-zilog" SKIP
    skip "algs-zilog2: internal ZIL checksum (fletcher-4 + embedded) — not user-selectable; parity pinned by C-oracle golden vectors + unit tests (43-plan §1)"
    record "algs-zilog2" SKIP
    skip "algs-label: internal label checksum (sha256 + embedded) — not user-selectable; parity pinned by C-oracle golden vectors + unit tests (43-plan §1)"
    record "algs-label" SKIP
    skip "algs-gang_header: internal gang-header checksum (sha256 + embedded) — not user-selectable; parity pinned by C-oracle golden vectors + unit tests (43-plan §1)"
    record "algs-gang_header" SKIP
    skip "algs-interop-A2B: block-level Rust↔C exchange (C writes, Rust reads) = the K8/K9 ZPL binary-compat gate, a separate effort (cf. I01 in run.sh)"
    record "algs-interop-A2B" SKIP
    skip "algs-interop-B2A: block-level Rust↔C exchange (Rust writes, C reads) = the K8/K9 ZPL binary-compat gate, a separate effort (cf. I02 in run.sh)"
    record "algs-interop-B2A" SKIP
}

# ── go ─────────────────────────────────────────────────────────────────
if ! check_prereqs; then
    printf '\n(prereqs) %s — recording all rows SKIP (documented)\n' "$PREFLIGHT_REASON"
    record_documented_skips
    for row in algs-fletcher2 algs-fletcher4 algs-noparity algs-sha256 algs-sha512 algs-skein algs-edonr algs-blake3 algs-aes-128-gcm algs-aes-192-gcm algs-aes-256-gcm algs-aes-128-ccm algs-aes-192-ccm algs-aes-256-ccm algs-zle algs-lz4 algs-lzjb algs-gzip-6 algs-zstd algs-verify-f4 algs-dedup-2way algs-combo-zstd-aes192gcm-f4 algs-combo-lzjb-ccm256-sha256; do
        skip "$row: prereqs: $PREFLIGHT_REASON"
        record "$row" SKIP
    done
    printf '\n════════════ ALG MATRIX: %d passed, %d failed, %d skipped ════════════\n' "$PASS" "$FAIL" "$SKIPPED"
    printf 'results: %s\n' "$RESULTS/summary.tsv"
    exit 0
fi

printf '\n(preflight) ZFS mount capability: OK — the round-trips below are valid\n'

run_checksum_row algs-fletcher2  fletcher2 algt_f2
run_checksum_row algs-fletcher4  fletcher4 algt_f4
run_checksum_row algs-noparity   off       algt_nop
run_checksum_row algs-sha256     sha256    algt_s256
run_checksum_row algs-sha512     sha512    algt_s512
run_checksum_row algs-skein      skein     algt_sk
run_checksum_row algs-edonr      edonr     algt_edn
run_checksum_row algs-blake3     blake3    algt_b3
run_cipher_row   algs-aes-128-gcm aes-128-gcm algt_g128
run_cipher_row   algs-aes-192-gcm aes-192-gcm algt_g192
run_cipher_row   algs-aes-256-gcm aes-256-gcm algt_g256
run_cipher_row   algs-aes-128-ccm aes-128-ccm algt_c128
run_cipher_row   algs-aes-192-ccm aes-192-ccm algt_c192
run_cipher_row   algs-aes-256-ccm aes-256-ccm algt_c256
run_compress_row algs-zle        zle       algt_zle
run_compress_row algs-lz4        lz4       algt_lz4
run_compress_row algs-lzjb       lzjb      algt_lzjb
run_compress_row algs-gzip-6     gzip-6    algt_gz6
run_compress_row algs-zstd       zstd      algt_zstd
run_verify_row   algs-verify-f4  algt_vf4
run_dedup_row    algs-dedup-2way algt_dd
run_combo_row    algs-combo-zstd-aes192gcm-f4  algt_cb1 fletcher4 -O compression=zstd -O encryption=aes-192-gcm
run_combo_row    algs-combo-lzjb-ccm256-sha256 algt_cb2 sha256    -O compression=lzjb -O encryption=aes-256-ccm

record_documented_skips

printf '\n════════════ ALG MATRIX: %d passed, %d failed, %d skipped ════════════\n' "$PASS" "$FAIL" "$SKIPPED"
printf 'results: %s\n' "$RESULTS/summary.tsv"
[ "$FAIL" -eq 0 ]
