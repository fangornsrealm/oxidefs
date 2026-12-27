#!/usr/bin/env bash
# lifecycle_features.sh — single-vdev FEATURE-MATRIX parity (the drop-in bar).
#
# The lifecycle tests (lifecycle_run.sh / lifecycle_stepwise.sh) are the
# ultimate decider that OxideFS is a drop-in replacement for OpenZFS. They
# run the FULL operation registry with the DEFAULT feature set. This file is
# the complementary matrix: for a SINGLE vdev (single disk) it cycles over
# every non-default checksum, compression, and encryption value and checks
# that OxideFS reads a pool built by OpenZFS with that ONE feature
# difference exactly the way OpenZFS does.
#
#   For each feature F (single feature != the C default):
#     z2ox  C builds a pool + a dataset carrying F, then exercises F under
#           churn before the cross-import: files at 3 directory depths, a
#           child dataset (inherits F) created and then destroyed, junk files
#           written and removed, bracketed by 2 explicit zpool sync rounds — and reads the surviving set back (proves C uses the
#           feature); OxideFS imports the pool and reads the SAME SURVIVING
#           SET back, the SAME BYTES (the drop-in bar — the on-disk data is
#           binary-identical to what C stored). checksum, compression, and
#           encryption are dataset-level properties in C (not pool props), so
#           the pool is created at defaults and F lands on $POOL/data — which
#           is exactly what OX's import gate inspects. REFUSAL — OX must refuse (a clear error),
#           NEVER return a wrong byte and NEVER crash (meta-rule 3: refuse,
#           never corrupt).
#
#   Binary comparability: the bar is content parity — OxideFS reads the
#   EXACT BYTES OpenZFS wrote (fixture md5 match). The leg-vs-leg byte mask
#   classification of two *independently-created* pools is the §1.16 row-5
#   structural-diff class (object IDs / SM count are C per-run
#   non-deterministic) and is covered by lifecycle_run.sh state-parity +
#   lifecycle_stepwise.sh, not re-run here.
#
#   ox2z (C imports an OX-built pool with F) is N/A for non-default F: OX's
#   engine create path models only the default feature (`opool create
#   --prop` is accepted by the CLI but ignored by the engine), so an OX
#   pool is always at the default — its absence of F IS the documented
#   support boundary. The default-feature ox2z interop is covered by
#   lifecycle_run.sh (interop-ox2z — on by default, bounded + dmesg-guarded).
#
# Feature verdicts (recorded per row in results/feature_summary.tsv):
#   PASS            OX imported + read the exact C bytes (drop-in green).
#   EXPECTED-REFUSAL  OX refused cleanly (import or read, a clear error) —
#                     the documented support boundary for an unmodeled F.
#   PARITY-SURPRISE   OX imported + read the exact C bytes even though we
#                     expected REFUSAL — OX models more than the map; green.
#   C-REJECT          C itself could not build the pool with F (e.g. an
#                     algorithm this fork does not ship) — a C-side limit,
#                     N/A for OX.
#   FAIL            OX returned a wrong byte (corruption), crashed / wedged,
#                   or failed on a feature the map says it must support.
#
# Usage:
#   lifecycle_features.sh [--feature=KIND=VALUE] [--list] [--keep]
#
# Exit: 0 all PASS/EXPECTED-REFUSAL/C-REJECT; 1 on any FAIL.
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/../../.." && pwd)"
RESULTS="$HERE/results"
mkdir -p "$RESULTS"
: > "$RESULTS/FAILURES"
: > "$RESULTS/feature_summary.tsv"

. "$HERE/lifecycle_lib.sh"

# ── arguments ────────────────────────────────────────────────────────────
FEATURE_FILTER=""
KEEP=0
LIST=0
while [ $# -gt 0 ]; do
    case "$1" in
        --feature=*) FEATURE_FILTER="${1#--feature=}" ;;
        --keep)      KEEP=1 ;;
        --list)      LIST=1 ;;
        *) printf 'unknown argument: %s\n' "$1" >&2; exit 2 ;;
    esac
    shift
done

# ── root (the zfs backend) ──────────────────────────────────────────────
if [ "$(id -u)" -eq 0 ]; then
    SUDO_CMD=""
else
    # sudo or doas, whichever is on this host (FreeBSD base ships doas).
    SUDO_BIN="$(command -v sudo 2>/dev/null || command -v doas 2>/dev/null || true)"
    [ -n "$SUDO_BIN" ] || { printf 'root required for the zfs backend (no sudo/doas)\n' >&2; exit 1; }
    SUDO_CMD="$SUDO_BIN"
fi
SUDO=( ${SUDO_CMD:-} )

# ── binaries ─────────────────────────────────────────────────────────────
if [ ! -x "$BIN/ofs" ] || [ ! -x "$BIN/opool" ]; then
    printf 'building ofs + opool ...\n'
    (cd "$ROOT" && /home/alexander/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/cargo build -p ofs -p opool) || exit 1
fi

# ── the feature matrix ──────────────────────────────────────────────────
# kind=value ; kind in {checksum, compression, encryption}. The value is the
# SINGLE non-default feature, set on the $POOL/data DATASET (C treats these
# as dataset properties, inherited from the pool default at create). The
# C defaults are checksum=fletcher4, compression=off, encryption=off.
FEATURES=(
    "checksum=fletcher2"
    "checksum=sha256"
    "checksum=sha512"
    "checksum=skein"
    "checksum=edonr"
    "checksum=blake3"
    "checksum=noparity"
    "compression=lz4"
    "compression=zle"
    "compression=lzjb"
    "compression=gzip-1"
    "compression=gzip-7"
    "compression=gzip-8"
    "compression=gzip-9"
    "encryption=aes-128-ccm"
    "encryption=aes-192-ccm"
    "encryption=aes-256-ccm"
    "encryption=aes-128-gcm"
    "encryption=aes-192-gcm"
    "encryption=aes-256-gcm"
)

# The OX support map (the expected bar per feature). PARITY = OX must import
# + read the exact C bytes (a supported feature — OX implements the checksum
# table, the off/lz4/zle/lzjb/gzip-N compression decoders, and the C CKO
# dataset-encryption read path); REFUSAL = OX must refuse cleanly (an
# unmodeled feature — the zstd decoder behind the opt-in `zstd` feature,
# off by default).
ox_expect() { # <kind> <value> → PARITY | REFUSAL
    case "$1=$2" in
        checksum=fletcher2|checksum=sha256|checksum=sha512|checksum=skein|\
        checksum=edonr|checksum=blake3|checksum=noparity) printf 'PARITY' ;;
        compression=lz4|compression=zle|compression=lzjb|\
        compression=gzip-1|compression=gzip-2|compression=gzip-3|\
        compression=gzip-4|compression=gzip-5|compression=gzip-6|\
        compression=gzip-7|compression=gzip-8|compression=gzip-9)
                                                          printf 'PARITY' ;;
        # The parity ciphers — all six: OX reads a C-built CKO (MOS ZAP) and
        # unwraps the master key under the raw root key (C `dsl_crypt.c` /
        # `zio_crypt.c`), cipher-generic via `key_len()`.
        encryption=aes-128-ccm|encryption=aes-192-ccm|encryption=aes-256-ccm|\
        encryption=aes-128-gcm|encryption=aes-192-gcm|encryption=aes-256-gcm)
                                                          printf 'PARITY' ;;
        *)                                                 printf 'REFUSAL' ;;
    esac
}

if [ "$LIST" = 1 ]; then
    for f in "${FEATURES[@]}"; do
        k="${f%%=*}"; v="${f#*=}"
        printf '%-28s expected=%s\n' "$f" "$(ox_expect "$k" "$v")"
    done
    exit 0
fi

# ── recording ────────────────────────────────────────────────────────────
lc_frecord() { # cell kind=value verdict detail
    printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$RESULTS/feature_summary.tsv"
    printf '== %s | %s → %s ==%s\n' "$1" "$2" "$3" "${4:+ — $4}"
}

lc_ffail() { # desc
    printf '  FAIL  %s\n' "$*"
    printf '%s\n' "$*" >> "$RESULTS/FAILURES"
}

# ── the C side (always): build the pool with F, prove C uses it ─────────
# Sets: C_FIXTURE_MD5 (the reference content hash), C_KEYFILE (encryption),
# C_OK (1 on a usable C pool, 0 otherwise).
c_feature_setup() {
    local kind="$1" value="$2"
    local cell="feat_${kind}_${value}"
    CELL="$cell"; POOL="$cell"; CELL_DIR="$RESULTS/work/$cell"
    export CELL POOL CELL_DIR
    rm -rf "$CELL_DIR"; mkdir -p "$CELL_DIR"
    local leg="$CELL_DIR/leg_0.img"
    dd if=/dev/zero of="$leg" bs=1M count=128 status=none
    ALTROOT="$CELL_DIR/altroot"; mkdir -p "$ALTROOT"
    OFS_ROOT_DIR=""; C_KEYFILE=""; C_OK=0
    export ALTROOT OFS_ROOT_DIR

    local props=()   # dataset-level properties (NOT pool props in C)
    case "$kind" in
        checksum)    props=(-o checksum="$value") ;;
        compression) props=(-o compression="$value") ;;
        encryption)
            # This C build has NO keylength/keypath props — only keyformat
            # (raw/hex/passphrase) + keylocation (a file:// URI). The raw key
            # is always 32 bytes regardless of the dataset cipher (the
            # cipher selects only CCM-vs-GCM + the master-key length); the
            # wrapping op is always AES-256.
            C_KEYFILE="$CELL_DIR/enc.key"
            head -c 32 /dev/urandom > "$C_KEYFILE"
            props=(-o encryption="$value" -o keyformat=raw -o keylocation="file://$C_KEYFILE")
            ;;
    esac
    export C_KEYFILE

    # C build: default pool, then a dataset carrying F + fixture, then read it
    # back. If C cannot build the dataset with F, that is a C-side limit
    # (C-REJECT), not an OX finding.
    lc_run_c 90 "zpool create (defaults)" zpool create -o altroot="$ALTROOT" "$POOL" "$leg"
    if [ "$RC" -ne 0 ]; then
        C_OK=0
        printf '  C-REJECT C could not create a pool: %s\n' "$(printf '%s' "${ERR:-}${OUT:-}" | head -1 | tr -d '\n')"
        return 0
    fi
    lc_run_c 20 "zfs create $kind=$value" zfs create "${props[@]}" "$POOL/data"
    if [ "$RC" -ne 0 ]; then
        C_OK=0
        printf '  C-REJECT C could not create the dataset on %s=%s: %s\n' "$kind" "$value" "$(printf '%s' "${ERR:-}${OUT:-}" | head -1 | tr -d '\n')"
        return 0
    fi

    # Safe mountpoint lookup: lc_zfs_mp calls fail() → exit 1 and would kill
    # the whole matrix, so look it up here and degrade to C-REJECT instead.
    local mp
    mp="$(${SUDO[@]} timeout "$CZ_TIMEOUT" zfs list -H -o mountpoint "$POOL/data" 2>/dev/null | tr -d '[:space:]')"
    if [ -z "$mp" ]; then
        C_OK=0
        printf '  C-REJECT C could not find a mountpoint for %s/data\n' "$POOL"
        return 0
    fi
    # The directory tree the survivors live in (3 depths).
    lc_run sudo mkdir -p "$mp/d1/d2/d3"
    if [ "$RC" -ne 0 ]; then
        C_OK=0
        printf '  C-REJECT C could not create the directory tree: %s\n' "${ERR:-}"
        return 0
    fi

    # The surviving set (the drop-in bar): lc_pattern payloads at THREE
    # directory depths (deterministic per seed; compressible, so the
    # compression feature genuinely engages; checksum/encryption apply to
    # every written block). The survivors.tsv manifest (relpath → md5) is
    # what ox_feature_probe reads back through OX.
    local seed="feat-$kind-$value"
    local rel size want got p
    : > "$CELL_DIR/survivors.tsv"
    while IFS='|' read -r rel size; do
        p="$CELL_DIR/payload_$(printf '%s' "$rel" | tr '/' '_')"
        lc_pattern "$seed-$rel" "$size" > "$p"
        want="$(md5sum "$p" | cut -d' ' -f1)"
        lc_run sudo cp "$p" "$mp/$rel"
        if [ "$RC" -ne 0 ]; then
            C_OK=0
            printf '  C-REJECT C could not write %s: %s\n' "$rel" "${ERR:-}"
            return 0
        fi
        got="$(${SUDO[@]} md5sum "$mp/$rel" | cut -d' ' -f1)"
        if [ "$want" != "$got" ]; then
            C_OK=0
            printf '  C-REJECT C read-back mismatched its own write of %s (want %s got %s)\n' "$rel" "$want" "$got"
            return 0
        fi
        printf '%s\t%s\n' "$rel" "$want" >> "$CELL_DIR/survivors.tsv"
    done <<'EOF'
fixture.bin|524288
d1/f_1.bin|262144
d1/d2/f_2.bin|131072
d1/d2/d3/f_3.bin|65536
EOF

    # ── churn: junk files + a child dataset (which inherits F) ──────────
    local jp="$CELL_DIR/payload_junk"
    lc_pattern "$seed-junk_a" 65536 > "$jp"
    lc_run sudo cp "$jp" "$mp/junk_a.bin"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT C could not write junk_a.bin: %s\n' "${ERR:-}"; return 0; }
    lc_pattern "$seed-junk_b" 65536 > "$jp"
    lc_run sudo cp "$jp" "$mp/d1/junk_b.bin"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT C could not write d1/junk_b.bin: %s\n' "${ERR:-}"; return 0; }
    lc_run_c 20 "zfs create data/nested (inherits $kind=$value)" zfs create "$POOL/data/nested"
    if [ "$RC" -ne 0 ]; then
        C_OK=0
        printf '  C-REJECT C could not create the child dataset: %s\n' "$(printf '%s' "${ERR:-}${OUT:-}" | head -1 | tr -d '\n')"
        return 0
    fi
    local nmp="$ALTROOT/$POOL/data/nested"
    lc_pattern "$seed-nested" 131072 > "$jp"
    lc_run sudo cp "$jp" "$nmp/nf.bin"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT C could not write nested/nf.bin: %s\n' "${ERR:-}"; return 0; }

    # ── sync round 1: commit the writes + the child dataset ──────────────
    # (this C build has no `zfs sync` — `zpool sync` is the sync verb; it
    # covers the whole pool, a superset of the dataset sync)
    lc_run_c 30 "zpool sync (round 1)" zpool sync "$POOL"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT zpool sync (round 1) failed: %s\n' "${ERR:-}"; return 0; }

    # ── the delete churn: junk files + the child dataset (frees F blocks) ─
    lc_run sudo rm -f "$mp/junk_a.bin" "$mp/d1/junk_b.bin"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT rm of the junk files failed: %s\n' "${ERR:-}"; return 0; }
    lc_run_c 30 "zfs destroy data/nested" zfs destroy "$POOL/data/nested"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT zfs destroy data/nested failed: %s\n' "${ERR:-}"; return 0; }

    # ── sync round 2: commit the frees (dnode + space-map churn) ─────────
    lc_run_c 30 "zpool sync (round 2)" zpool sync "$POOL"
    [ "$RC" -eq 0 ] || { C_OK=0; printf '  C-REJECT zpool sync (round 2) failed: %s\n' "${ERR:-}"; return 0; }

    # ── C self-verification after the churn: every survivor still exact ──
    local relpath csum
    while IFS=$'\t' read -r relpath csum; do
        got="$(${SUDO[@]} md5sum "$mp/$relpath" | cut -d' ' -f1)"
        if [ "$got" != "$csum" ]; then
            C_OK=0
            printf '  C-REJECT C survivor diverged after churn (%s want %s got %s)\n' "$relpath" "$csum" "$got"
            return 0
        fi
    done < "$CELL_DIR/survivors.tsv"

    C_OK=1
    C_FIXTURE_MD5="$(awk -F'\t' '$1 == "fixture.bin" {print $2}' "$CELL_DIR/survivors.tsv")"
    export C_FIXTURE_MD5
    printf '  ok    C pool %s=%s built with churn (4 survivors at 3 depths; junk + child dataset written, destroyed, 2 sync rounds); C reads back all survivors\n' "$kind" "$value"

    # Export (the pool is C-exported on the images for the OX import).
    lc_run_c 30 "zpool export" zpool export "$POOL"
    if [ "$RC" -ne 0 ]; then
        printf '  (export failed — the OX import probe will still run best-effort)\n'
    fi
}

# ── the OX side (always, z2ox): import the C pool, read the same bytes ──
# Sets: OX_VERDICT ∈ {PARITY-OK, REFUSED-IMPORT, REFUSED-READ, CORRUPTION, CRASH}
#        OX_MSG (the first line of the decisive error, for evidence).
ox_feature_probe() {
    local cell="$1"
    CELL="$cell"; POOL="$cell"; CELL_DIR="$RESULTS/work/$cell"
    export CELL POOL CELL_DIR
    OFS_ROOT_DIR="$CELL_DIR/oxroot"; mkdir -p "$OFS_ROOT_DIR"
    export OFS_ROOT_DIR

    # Encrypted dataset (C CKO read path): the OX `ofs` CLI unwraps the CKO's
    # wrapped master key under the **raw** root key, delivered hex-encoded as
    # `OFS_DATASET_KEY` (the CLI's keyfile delivery, C `zfs create -o
    # keyformat=raw`'s keylocation file — the same 32-byte key C used). Only
    # set for the encryption cells; unencrypted datasets ignore it.
    if [ -n "${C_KEYFILE:-}" ] && [ -f "${C_KEYFILE}" ]; then
        OFS_DATASET_KEY="$(od -An -v -tx1 "$C_KEYFILE" | tr -d ' \n')"
        export OFS_DATASET_KEY
    else
        unset OFS_DATASET_KEY
    fi

    lc_opool import "$POOL" -d "$CELL_DIR"
    local rc=$RC
    local e="$(printf '%s\n' "${ERR:-}${OUT:-}")"
    if [ "$rc" -ge 128 ]; then
        OX_VERDICT="CRASH"; OX_MSG="import rc=$rc (signal) ${e:-}"
        return 0
    fi
    if [ "$rc" -ne 0 ]; then
        OX_VERDICT="REFUSED-IMPORT"
        OX_MSG="$(printf '%s' "$e" | grep -m1 -iE 'cannot model|only off/lz4 is modeled|outside OX.s modeled set|NotSupported|data corrupt|checksum|cannot import|unsupported|cannot be imported' | head -c 200)"
        [ -n "$OX_MSG" ] || OX_MSG="$(printf '%s' "$e" | head -1 | head -c 200)"
        return 0
    fi

    # Imported — read the FULL surviving set back through OX (the drop-in
    # bar): every file C left behind after the churn, at each directory
    # depth, byte-exact (driven by the survivors.tsv manifest).
    local manifest="$CELL_DIR/survivors.tsv"
    if [ ! -s "$manifest" ]; then
        OX_VERDICT="NO-SURVIVORS"
        OX_MSG="the survivors manifest is missing/empty (the C side never recorded it)"
        return 0
    fi
    local relpath want n=0
    while IFS=$'\t' read -r relpath want; do
        lc_ofs_read_md5 "$POOL/data" "$relpath" < /dev/null
        local rrc=$RC
        if [ "$rrc" -ge 128 ]; then
            OX_VERDICT="CRASH"; OX_MSG="read rc=$rrc (signal) on $relpath"
            return 0
        fi
        if [ "$rrc" -ne 0 ]; then
            OX_VERDICT="REFUSED-READ"
            OX_MSG="$(printf '%s' "${ERR:-}${OUT:-}" | head -1 | head -c 200) [reading $relpath]"
            return 0
        fi
        # Read OK — the bytes must match C's exact content (the drop-in bar).
        if [ "${MD5:-}" != "$want" ]; then
            OX_VERDICT="CORRUPTION"
            OX_MSG="$relpath: md5 ${MD5:-<none>} != C ${want} (OX returned different bytes)"
            return 0
        fi
        n=$((n + 1))
    done < "$manifest"
    OX_VERDICT="PARITY-OK"
    OX_MSG="$n survivors (3 depths) byte-exact; fixture md5 ${C_FIXTURE_MD5:-<none>} matches C"
    return 0
}

# ── teardown: remove the C pool (best-effort; a hiccup never masks the
#    recorded verdict) ────────────────────────────────────────────────────
feature_teardown() {
    local cell="$1"
    # If OX imported the pool, release it first.
    [ -n "${OFS_ROOT_DIR:-}" ] && ( cd "$ROOT" && env OFS_ROOT="$OFS_ROOT_DIR" "$BIN/opool" export "$cell" >/dev/null 2>&1 ) || true
    # C teardown: import (encrypted pools may need the key loaded) + destroy.
    local extra=""
    [ -n "${C_KEYFILE:-}" ] && extra="-l"
    "${SUDO[@]}" timeout 60 zpool import -d "$RESULTS/work/$cell" $extra "$cell" >/dev/null 2>&1 || true
    "${SUDO[@]}" timeout 60 zpool destroy -f "$cell" >/dev/null 2>&1 || true
    # A pool that could not be destroyed (encrypted import key) is left on
    # the images for manual cleanup — recorded, never a hard FAIL.
    if "${SUDO[@]}" zpool list "$cell" >/dev/null 2>&1; then
        # The pool is still online on its cell images: leave the cell in place
        # (never rm a cell while C may hold the pool open) for manual cleanup.
        printf '  note  pool %s still online after teardown (manual: zpool destroy -f %s)\n' "$cell" "$cell"
        return 0
    fi
    [ "$KEEP" = 1 ] || rm -rf "$RESULTS/work/$cell" 2>/dev/null || true
}

# ── one feature row ──────────────────────────────────────────────────────
run_feature() {
    local f="$1"
    local kind="${f%%=*}"; local value="${f#*=}"
    local cell="feat_${kind}_${value}"
    local expect; expect="$(ox_expect "$kind" "$value")"
    printf '\n== feature %s (cell %s; OX expected=%s) ==\n' "$f" "$cell" "$expect"

    c_feature_setup "$kind" "$value"
    if [ "${C_OK:-0}" -eq 0 ]; then
        feature_teardown "$cell"
        lc_frecord "$cell" "$f" "C-REJECT" "C could not build the pool with this feature"
        return 0
    fi

    ox_feature_probe "$cell"
    local verdict="${OX_VERDICT:-UNKNOWN}" msg="${OX_MSG:-}"
    feature_teardown "$cell"

    case "$expect:$verdict" in
        PARITY:PARITY-OK)
            lc_frecord "$cell" "$f" "PASS" "OX imported + read the exact C bytes ($msg)" ;;
        REFUSAL:REFUSED-IMPORT|REFUSAL:REFUSED-READ|REFUSAL:CRASH*)
            # A clean refusal (or a crash) on an unmodeled feature. A crash is
            # still a defect, so split it out.
            if [ "$verdict" = CRASH ]; then
                lc_frecord "$cell" "$f" "FAIL" "OX crashed on unmodeled $f: $msg"
                lc_ffail "$cell $f: OX crashed on an unmodeled feature (refuse, never corrupt)"
            else
                lc_frecord "$cell" "$f" "EXPECTED-REFUSAL" "OX refused cleanly ($verdict): $msg"
            fi ;;
        REFUSAL:PARITY-OK)
            lc_frecord "$cell" "$f" "PARITY-SURPRISE" "OX supported an expected-refusal $f ($msg)" ;;
        REFUSAL:CORRUPTION)
            lc_frecord "$cell" "$f" "FAIL" "OX returned wrong bytes on unmodeled $f (CORRUPTION): $msg"
            lc_ffail "$cell $f: OX CORRUPTION on unmodeled feature (meta-rule 3 violated)" ;;
        REFUSAL:*)
            lc_frecord "$cell" "$f" "FAIL" "OX $verdict on unmodeled $f (unexpected): $msg"
            lc_ffail "$cell $f: OX $verdict on unmodeled feature" ;;
        PARITY:REFUSED-IMPORT|PARITY:REFUSED-READ)
            lc_frecord "$cell" "$f" "FAIL" "OX refused a SUPPORTED $f ($verdict): $msg"
            lc_ffail "$cell $f: OX refused a feature it is expected to support" ;;
        PARITY:CORRUPTION)
            lc_frecord "$cell" "$f" "FAIL" "OX returned wrong bytes on supported $f: $msg"
            lc_ffail "$cell $f: OX CORRUPTION on a supported feature" ;;
        PARITY:CRASH)
            lc_frecord "$cell" "$f" "FAIL" "OX crashed on supported $f: $msg"
            lc_ffail "$cell $f: OX crashed on a supported feature" ;;
        *)
            lc_frecord "$cell" "$f" "FAIL" "OX $verdict (unclassified): $msg"
            lc_ffail "$cell $f: OX $verdict" ;;
    esac
}

# ── the matrix ───────────────────────────────────────────────────────────
FAILS=0
for f in "${FEATURES[@]}"; do
    [ -n "$FEATURE_FILTER" ] && [ "$f" != "$FEATURE_FILTER" ] && continue
    # Re-seed the failure file per run is global; run_feature records + fails.
    run_feature "$f"
    # run_feature uses `exit`-free design (records to FAILURES); count them.
done

# Count the FAIL rows (a clean-refusal / C-REJECT row is not a FAIL).
NF=$(awk -F'\t' '$3 == "FAIL"' "$RESULTS/feature_summary.tsv" | wc -l | tr -d ' ')
NS=$(awk -F'\t' '$3 == "PASS"' "$RESULTS/feature_summary.tsv" | wc -l | tr -d ' ')
NR=$(awk -F'\t' '$3 == "EXPECTED-REFUSAL"' "$RESULTS/feature_summary.tsv" | wc -l | tr -d ' ')
NP=$(awk -F'\t' '$3 == "PARITY-SURPRISE"' "$RESULTS/feature_summary.tsv" | wc -l | tr -d ' ')
NC=$(awk -F'\t' '$3 == "C-REJECT"' "$RESULTS/feature_summary.tsv" | wc -l | tr -d ' ')

printf '\n== feature-matrix results (%s) ==\n' "$RESULTS/feature_summary.tsv"
printf '%-28s %-16s %s\n' "feature" "verdict" "detail"
while IFS=$'\t' read -r cell feat verdict detail; do
    printf '%-28s %-16s %s\n' "$feat" "$verdict" "$detail"
done < "$RESULTS/feature_summary.tsv"
printf '\nsummary: PASS=%s EXPECTED-REFUSAL=%s PARITY-SURPRISE=%s C-REJECT=%s FAIL=%s\n' "$NS" "$NR" "$NP" "$NC" "$NF"
if [ "$NF" -gt 0 ] || [ -s "$RESULTS/FAILURES" ]; then
    printf 'FAILURES:\n'
    sed 's/^/  /' "$RESULTS/FAILURES"
    exit 1
fi
printf 'feature-matrix complete: every supported feature is drop-in green; every unmodeled feature is a clean refusal (no corruption, no crash).\n'
