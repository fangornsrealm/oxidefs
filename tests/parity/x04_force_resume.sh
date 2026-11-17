#!/usr/bin/env bash
# X04 — receive -F / resume (harness §2 / K6-12).
#
# zfs branch, resume subpath (the live-verified C protocol):
#   send > full stream → truncate half → `receive -s` is refused (rc 1) but
#   saves the partial state + the resume token (the pinned stderr lines, and
#   the `receive_resume_token` property) → `send -t TOKEN` resumes → plain
#   `receive` (no -F) completes → md5 parity → the token property clears.
# zfs branch, -F subpath: a full stream onto a diverged target is refused
# with the pinned two-line text; `-F` succeeds silently and leaves the
# target unmounted (mount before reading).
#
# oxide branch: the resume subpath is real (the truncated `-s` receive keeps
# the partial + yields the token; `ofs send -t <token>` resumes the source
# (no dataset arg); a plain `receive` completes the target; md5 parity; the
# token clears). The `-f` subpath is real (the refusal is the two-line
# C-parity text `destination … exists` / `must specify -F to overwrite it`,
# corrected to C's text in `f8ffe9d8`; `-f` force-receives; md5 parity).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

DS="$POOL/fdata"
CP="$POOL/fcopy"
FORCE="$POOL/fforce"
FULL="$WORK/x4-full.stream"
PART="$WORK/x4-partial.stream"
RESUME="$WORK/x4-resume.stream"

# The 8 MiB payload (shared; generated once in the workdir).
[ -f "$WORK/x4-8m.bin" ] || head -c 8M /dev/urandom > "$WORK/x4-8m.bin"

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    MP="$ALTROOT/$DS"
    printf 'X04 [zfs]\n'

    run_cmd "${SUDO[@]}" zfs create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "${SUDO[@]}" cp "$WORK/x4-8m.bin" "$MP/f.bin"
    assert_rc 0 "$RC" "write f.bin (8 MiB)"
    run_cmd "${SUDO[@]}" zfs unmount "$DS"
    assert_rc 0 "$RC" "unmount before send"

    # ── resume subpath ──────────────────────────────────────────────────
    "${SUDO[@]}" zfs send "$DS" > "$FULL" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "send $DS > full stream"
    [ -s "$FULL" ] || fail "send produced an empty stream"

    N=$(( $(wc -c < "$FULL") / 2 ))
    head -c "$N" "$FULL" > "$PART"

    OUT=$("${SUDO[@]}" zfs receive -s "$CP" < "$PART" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 1 "$RC" "partial receive (-s) refused (rc 1)"
    assert_contains "partial: the incomplete-stream text" \
        "cannot receive new filesystem stream: checksum mismatch or incomplete stream" "$ERR"
    assert_contains "partial: the saved-snapshot text" \
        "Partially received snapshot is saved" "$ERR"
    assert_contains "partial: the resume-hint text" \
        "A resuming stream can be generated on the sending system by running" "$ERR"
    assert_contains "partial: the resume-command text" \
        "zfs send -t 1-" "$ERR"

    # -H: no `VALUE` header line (this build prints one with -o value;
    # the token must be a bare `1-<hex>` string for `zfs send -t`).
    run_cmd "${SUDO[@]}" zfs get -H -o value receive_resume_token "$CP"
    assert_rc 0 "$RC" "read the receive_resume_token property"
    TOKEN="$OUT"
    [ -n "$TOKEN" ] && [ "$TOKEN" != "-" ] || fail "no resume token saved (got: '$TOKEN')"

    # Resume-send form (ZFS 2.4.4): `zfs send -t <token>` — no dataset
    # argument; the token itself identifies the source.
    "${SUDO[@]}" zfs send -t "$TOKEN" > "$RESUME" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "resume send -t <token> > resume stream"
    [ -s "$RESUME" ] || fail "resume send produced an empty stream"

    OUT=$("${SUDO[@]}" zfs receive "$CP" < "$RESUME" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive the resume stream (plain, no -F)"

    MP_COPY="$ALTROOT/$CP"
    assert_eq "f.bin content parity after resume" "$(md5of "$WORK/x4-8m.bin")" "$(md5of "$MP_COPY/f.bin")"

    run_cmd "${SUDO[@]}" zfs get -H -o value receive_resume_token "$CP"
    assert_rc 0 "$RC" "re-read the receive_resume_token property"
    assert_eq "the token clears after a successful resume" "-" "$OUT"

    run_cmd "${SUDO[@]}" zfs destroy -r "$CP"
    assert_rc 0 "$RC" "destroy -r $CP (the @--head-- snapshots)"

    # ── -F subpath ───────────────────────────────────────────────────────
    run_cmd "${SUDO[@]}" zfs create "$FORCE"
    assert_rc 0 "$RC" "create $FORCE (the diverged target)"
    run_cmd "${SUDO[@]}" cp "$WORK/ref2k.bin" "$ALTROOT/$FORCE/g.bin"
    assert_rc 0 "$RC" "write g.bin (diverged content)"
    run_cmd "${SUDO[@]}" zfs unmount "$FORCE"
    assert_rc 0 "$RC" "unmount $FORCE"

    OUT=$("${SUDO[@]}" zfs receive "$FORCE" < "$FULL" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 1 "$RC" "full receive onto the existing target refused"
    assert_eq "the no--F refusal text (C parity, two lines)" \
"cannot receive new filesystem stream: destination '$FORCE' exists
must specify -F to overwrite it" "$ERR"

    OUT=$("${SUDO[@]}" zfs receive -F "$FORCE" < "$FULL" 2> "$WORK/err.txt")
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "receive -F onto the diverged target"
    assert_eq "-F receive is silent (stdout)" "" "$OUT"
    assert_eq "-F receive is silent (stderr)" "" "$ERR"

    # -F leaves the target unmounted — mount before reading.
    run_cmd "${SUDO[@]}" zfs mount "$FORCE"
    assert_rc 0 "$RC" "mount $FORCE (-F leaves it unmounted)"
    assert_eq "f.bin content parity after -F" "$(md5of "$WORK/x4-8m.bin")" "$(md5of "$ALTROOT/$FORCE/f.bin")"

    run_cmd "${SUDO[@]}" zfs destroy -r "$FORCE"
    assert_rc 0 "$RC" "destroy -r $FORCE"
    run_cmd "${SUDO[@]}" zfs destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'X04 [oxide]\n'

    # The source dataset (shared by both subpaths): formatted, 8 MiB payload.
    run_cmd "$OFS" create "$DS"
    assert_rc 0 "$RC" "create $DS"
    run_cmd "$OFS" fs format "$DS" --size 64M
    assert_rc 0 "$RC" "format $DS"
    run_cmd "$OFS" fs create "$DS" f.bin
    assert_rc 0 "$RC" "create f.bin"
    run_cmd "$OFS" fs write "$DS" f.bin --file "$WORK/x4-8m.bin"
    assert_rc 0 "$RC" "write f.bin (8 MiB)"

    # A full stream of the source (shared by both subpaths).
    run_cmd "$OFS" send "$DS" -o "$FULL"
    assert_rc 0 "$RC" "send $DS -o stream"
    [ -s "$FULL" ] || fail "send produced an empty stream"

    # ── resume subpath ─────────────────────────────────────────────
    N=$(( $(wc -c < "$FULL") / 2 ))
    head -c "$N" "$FULL" > "$PART"

    # A truncated `-s` receive is refused (rc 1) but keeps the partial target
    # and yields the resume token (the 4-line C-parity hint on stderr).
    run_cmd "$OFS" receive --target "$CP" -s -i "$PART"
    assert_rc 1 "$RC" "partial receive (-s) refused (rc 1)"
    assert_contains "partial: the incomplete-stream text" \
        "cannot receive new filesystem stream: checksum mismatch or incomplete stream" "$ERR"
    assert_contains "partial: the saved-snapshot text" \
        "Partially received snapshot is saved" "$ERR"
    assert_contains "partial: the resume-hint text" \
        "A resuming stream can be generated on the sending system by running" "$ERR"
    assert_contains "partial: the resume-command text" \
        "zfs send -t 1-" "$ERR"

    # The token: read the `receive_resume_token` property (a bare `1-<hex>`
    # string, not the `-` cleared marker).
    run_cmd "$OFS" get -H -o value receive_resume_token "$CP"
    assert_rc 0 "$RC" "read the receive_resume_token property"
    TOKEN="$OUT"
    [ -n "$TOKEN" ] && [ "$TOKEN" != "-" ] || fail "no resume token saved (got: '$TOKEN')"

    # Resume-send form (C parity): `ofs send -t <token>` — no dataset
    # argument; the token identifies the source.
    run_cmd "$OFS" send -t "$TOKEN" -o "$RESUME"
    assert_rc 0 "$RC" "resume send -t <token> > resume stream"
    [ -s "$RESUME" ] || fail "resume send produced an empty stream"

    # The resume receive (plain, no -f) completes the partial target.
    run_cmd "$OFS" receive --target "$CP" -i "$RESUME"
    assert_rc 0 "$RC" "receive the resume stream (plain, no -f)"
    assert_eq "resume receive is silent (stdout)" "" "$OUT"
    assert_eq "resume receive is silent (stderr)" "" "$ERR"

    "$OFS" fs read "$CP" f.bin > "$WORK/x4-oxide-resume.bin" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "fs read $CP/f.bin"
    assert_eq "f.bin content parity after resume" "$(md5of "$WORK/x4-8m.bin")" "$(md5of "$WORK/x4-oxide-resume.bin")"

    run_cmd "$OFS" get -H -o value receive_resume_token "$CP"
    assert_rc 0 "$RC" "re-read the receive_resume_token property"
    assert_eq "the token clears after a successful resume" "-" "$OUT"

    run_cmd "$OFS" destroy "$CP"
    assert_rc 0 "$RC" "destroy $CP"

    # ── -f subpath (the C -F surface) ────────────────────────────────
    # The diverged target (different content) — the refusal surface.
    run_cmd "$OFS" create "$FORCE"
    assert_rc 0 "$RC" "create $FORCE (the diverged target)"
    run_cmd "$OFS" fs format "$FORCE" --size 64M
    assert_rc 0 "$RC" "format $FORCE"
    run_cmd "$OFS" fs create "$FORCE" g.bin
    assert_rc 0 "$RC" "create g.bin"
    run_cmd "$OFS" fs write "$FORCE" g.bin --file "$WORK/ref2k.bin"
    assert_rc 0 "$RC" "write g.bin (diverged content)"

    run_cmd "$OFS" receive --target "$FORCE" -i "$FULL"
    assert_rc 1 "$RC" "receive onto the existing target refused"
    assert_eq "the refusal text (C parity, two lines)" \
"cannot receive: destination '$FORCE' exists
must specify -F to overwrite it" "$ERR"

    run_cmd "$OFS" receive -f --target "$FORCE" -i "$FULL"
    assert_rc 0 "$RC" "receive -f onto the diverged target"
    assert_eq "-f receive is silent (stdout)" "" "$OUT"
    assert_eq "-f receive is silent (stderr)" "" "$ERR"

    "$OFS" fs read "$FORCE" f.bin > "$WORK/x4-oxide-f.bin" 2> "$WORK/err.txt"
    RC=$?; ERR="$(cat "$WORK/err.txt")"
    assert_rc 0 "$RC" "fs read $FORCE/f.bin"
    assert_eq "f.bin content parity after -f" "$(md5of "$WORK/x4-8m.bin")" "$(md5of "$WORK/x4-oxide-f.bin")"

    run_cmd "$OFS" destroy "$FORCE"
    assert_rc 0 "$RC" "destroy $FORCE"
    run_cmd "$OFS" destroy "$DS"
    assert_rc 0 "$RC" "destroy $DS"

else
    fail "X04: unknown BACKEND $BACKEND"
fi
