#!/usr/bin/env bash
# D10 — per-uid/gid quota + usage reports and per-file projid (K4 D10).
#
# Surface under test (C oracle: OpenZFS `zfs` 2.4.4 + the zfs_project
# patch; oxide: `ofs` engine mode):
#
#   (a) THE QUOTA-PROPERTY FAMILY — the byte-parity surface (P1.7 D10
#       slice 5, both backends must match exactly):
#         set  userquota@1000=1G / groupquota@1000=4M   (silent rc 0)
#         get  -H -o value  userquota@1000  → 1G
#              -H -o value  groupquota@1000 → 4M
#              -H -o value  userobjquota@1000  (100 → none roundtrip)
#              -H -o value  userquota@1000  (=none roundtrip)
#         set  userused@1=1G        → rc 255  '<prop>' is readonly
#              userquota@abc=1G     → rc 255  has an invalid user/group name
#              projectused@0=1G     → rc 255  '<prop>' is readonly
#              projectobjused@0=1G  → rc 255  '<prop>' is readonly
#              userquota@1=abc      → rc 255  bad numeric value 'abc'
#              <missing dataset>    → rc 1    cannot open '…': dataset does not exist
#         get  userquota@abc        → rc 0, value '-' (source '-')
#              bogus                → rc 2, bad property list: invalid property 'bogus'
#
#   (b) THE VERBS — per-branch pinned (the CLI shapes and renderings
#       legitimately diverge; both backends hit the same engine surface):
#         zfs:   `zfs userspace -H` / `groupspace -H` (NAME column resolves
#                uid/gid → name via /etc/passwd; USED = dnode space — this
#                oracle's quota used counter credits znode space, 512B each,
#                not data blocks); `zfs projectspace -H`;
#         oxide: `ofs userspace <ds> <uid>` / `groupspace <ds> <gid>`
#                (per-uid row, bare numeric id, `used` = logical size of the
#                owned znodes, 0 → "0"); no projectspace verb (documented).
#         zfs:   `zfs project -p 42/-C/<list> <file>` (the zfs_project patch);
#         oxide: `ofs project -s/-g <ds>/<file> <id>`.
#
#   (c) THE PROJECT-QUOTA DIVERGENCE (documented, per-branch):
#         zfs:   `set projectquota@0=1G` → rc 0 (this oracle ships the
#                `project` feature; the readonly `projectused@`/
#                `projectobjused@` gates still fire — shared pins above);
#         oxide: `set projectquota@0=1G` → rc 255 "operation not supported
#                on this dataset" (the engine has no project-quota family),
#                `get` renders '-'.
#
#   (d) THE QUOTA-SET GATES (P2.46, shared surface):
#         set  quota=1k  (the 1 MiB file(s) above make used > 1k) → rc 255
#                        "size is less than current used or reserved space"
#              quota=none  → rc 0 (only `none` clears — C refuses a literal
#                            `0` with "use 'none' to disable quota/refquota")
#
# Both backends run the SAME (a)/(d) pins byte-for-byte; (b)/(c) are pinned
# per branch. uid/gid 1000 are the shared identifiers; on the zfs branch
# the files are written as those credentials via `runuser` (the oracle's
# quota used counter follows the writing credentials), and the NAME column
# is resolved from /etc/passwd|/etc/group (falling back to the numeric id,
# mirroring C's own lookup).
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

case "$BACKEND" in
    zfs)   printf 'D10 [zfs]\n' ;;
    oxide) printf 'D10 [oxide]\n' ;;
    *) fail "D10: unknown BACKEND $BACKEND" ;;
esac

# The 1 MiB payload (identical for both backends; content is irrelevant —
# the size drives the oxide logical-size used column).
PAYLOAD="$WORK/d10-1m.bin"
head -c 1048576 /dev/zero > "$PAYLOAD"

# ── the shared byte-parity pins (P1.7 D10 slice 5) ──────────────────────
# Identical commands, exit codes, and wording on both backends. `ds` is
# $POOL/data on both branches.
# The set + value pins and the objquota roundtrip. The byte-quota "none"
# roundtrip is a separate helper (shared_none_roundtrip) so the branches can
# pin the userspace/groupspace rows — which need userquota@1000 still set —
# before clearing it.
shared_quota_pins() {
    run_cmd "$@" set userquota@1000=1G "$POOL/data"
    assert_rc 0 "$RC" "set userquota@1000=1G"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" set groupquota@1000=4M "$POOL/data"
    assert_rc 0 "$RC" "set groupquota@1000=4M"
    assert_eq "set is silent" "" "$OUT"

    run_cmd "$@" get -H -o value userquota@1000 "$POOL/data"
    assert_rc 0 "$RC" "get userquota@1000"
    assert_eq "userquota value (parity)" "1G" "$OUT"
    run_cmd "$@" get -H -o value groupquota@1000 "$POOL/data"
    assert_rc 0 "$RC" "get groupquota@1000"
    assert_eq "groupquota value (parity)" "4M" "$OUT"

    # objquota roundtrip (C `zfs set userobjquota@<uid>=<count>`); ends on
    # "none" so the verb rows below pin objquota 'none'.
    run_cmd "$@" set userobjquota@1000=100 "$POOL/data"
    assert_rc 0 "$RC" "set userobjquota@1000=100"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value userobjquota@1000 "$POOL/data"
    assert_rc 0 "$RC" "get userobjquota@1000"
    assert_eq "userobjquota value (parity)" "100" "$OUT"
    run_cmd "$@" set userobjquota@1000=none "$POOL/data"
    assert_rc 0 "$RC" "set userobjquota@1000=none"
    run_cmd "$@" get -H -o value userobjquota@1000 "$POOL/data"
    assert_eq "userobjquota value (parity, none)" "none" "$OUT"
}

# The byte-quota "none" roundtrip (run after the verb-row pins).
shared_none_roundtrip() {
    run_cmd "$@" set userquota@1000=none "$POOL/data"
    assert_rc 0 "$RC" "set userquota@1000=none"
    run_cmd "$@" get -H -o value userquota@1000 "$POOL/data"
    assert_eq "userquota value (parity, none)" "none" "$OUT"
}

shared_error_surface() {
    # The C `zfs_valid_proplist` gate order (slice 5): readonly family,
    # invalid owner, project family, value parse — all rc 255, stdout empty.
    run_cmd "$@" set userused@1=1G "$POOL/data"
    assert_rc 255 "$RC" "set userused@1 (readonly) refused"
    assert_eq "readonly error text (parity)" \
        "cannot set property for '$POOL/data': 'userused@1' is readonly" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set userquota@abc=1G "$POOL/data"
    assert_rc 255 "$RC" "set userquota@abc (bad owner) refused"
    assert_eq "invalid-owner error text (parity)" \
        "cannot set property for '$POOL/data': 'userquota@abc' has an invalid user/group name" "$ERR"

    run_cmd "$@" set projectused@0=1G "$POOL/data"
    assert_rc 255 "$RC" "set projectused@0 (readonly) refused"
    assert_eq "project-readonly error text (parity)" \
        "cannot set property for '$POOL/data': 'projectused@0' is readonly" "$ERR"

    run_cmd "$@" set projectobjused@0=1G "$POOL/data"
    assert_rc 255 "$RC" "set projectobjused@0 (readonly) refused"
    assert_eq "project-obj readonly error text (parity)" \
        "cannot set property for '$POOL/data': 'projectobjused@0' is readonly" "$ERR"

    run_cmd "$@" set userquota@1=abc "$POOL/data"
    assert_rc 255 "$RC" "set userquota@1=abc (bad value) refused"
    assert_eq "bad-value error text (parity)" \
        "cannot set property for '$POOL/data': bad numeric value 'abc'" "$ERR"

    # Missing dataset: `zfs set` opens the dataset first (C `zfs_for_each`)
    # → rc 1, the C open failure wording.
    run_cmd "$@" set userquota@1000=1G "$POOL/d10nodst"
    assert_rc 1 "$RC" "set on missing dataset"
    assert_eq "cannot-open error text (parity)" \
        "cannot open '$POOL/d10nodst': dataset does not exist" "$ERR"

    # A bad owner does NOT fail the property-list stage (C `zprop_get_list`
    # accepts quota prefixes) — the fetch fails → value '-', source '-'.
    run_cmd "$@" get -H -o value userquota@abc "$POOL/data"
    assert_rc 0 "$RC" "get userquota@abc (fetch fails, not the list)"
    assert_eq "bad-owner value (parity)" "-" "$OUT"
    run_cmd "$@" get -H -o source userquota@abc "$POOL/data"
    assert_eq "bad-owner source (parity)" "-" "$OUT"

    # A non-quota unknown name is the C bad-property-list error (rc 2);
    # only the first line is shared — C appends the full usage table.
    run_cmd "$@" get bogus "$POOL/data"
    assert_rc 2 "$RC" "get bogus (bad property list)"
    assert_contains "bad property list (parity)" \
        "bad property list: invalid property 'bogus'" "$ERR"
}

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    Z=("${SUDO[@]}" zfs)

    # The harness dataset (D06 leaves it in place in sequence; standalone
    # runs create it — both paths must hold).
    run_cmd "${Z[@]}" create "$POOL/data"
    if [ "$RC" -ne 0 ]; then
        assert_contains "create refused (D06 leaves the dataset)" \
            "dataset already exists" "$ERR"
    else
        ok "create $POOL/data (rc=0)"
    fi

    # A world-writable staging dir so `runuser` (non-root) can create the
    # test files as the target credentials.
    run_cmd "${SUDO[@]}" mkdir -p "$ALTROOT/$POOL/data/up"
    assert_rc 0 "$RC" "mkdir up"
    run_cmd "${SUDO[@]}" chmod 777 "$ALTROOT/$POOL/data/up"
    assert_rc 0 "$RC" "chmod 777 up"

    shared_quota_pins "${Z[@]}"

    # Files written AS the credentials that own them (the oracle's quota
    # used counter follows the writing credentials; its used column credits
    # dnode space — 512B per znode — not the data blocks).
    run_cmd "${SUDO[@]}" runuser -u 1000 -g 0 -- sh -c "cp $PAYLOAD $ALTROOT/$POOL/data/up/f1k"
    assert_rc 0 "$RC" "write f1k as uid 1000"
    run_cmd "${SUDO[@]}" runuser -u 0 -g 1000 -- sh -c "cp $PAYLOAD $ALTROOT/$POOL/data/up/g1k"
    assert_rc 0 "$RC" "write g1k as gid 1000"
    sync

    # The used/objused columns (the oracle counts dnode space + znodes).
    run_cmd "${Z[@]}" get -H -o value userused@1000 "$POOL/data"
    assert_rc 0 "$RC" "get userused@1000"
    assert_eq "userused value (oracle: dnode space)" "512B" "$OUT"
    run_cmd "${Z[@]}" get -H -o value userobjused@1000 "$POOL/data"
    assert_eq "userobjused value (oracle: znode count)" "1" "$OUT"
    run_cmd "${Z[@]}" get -H -o value groupused@1000 "$POOL/data"
    assert_eq "groupused value (oracle: dnode space)" "512B" "$OUT"
    run_cmd "${Z[@]}" get -H -o value groupobjused@1000 "$POOL/data"
    assert_eq "groupobjused value (oracle: znode count)" "1" "$OUT"

    # The userspace/groupspace verbs (scripted form: tab-separated, no
    # header — the only stable form to pin). C resolves the NAME column
    # from /etc/passwd|/etc/group (falling back to the numeric id).
    U1000="$(getent passwd 1000 | cut -d: -f1)"; [ -n "$U1000" ] || U1000=1000
    G1000="$(getent group 1000 | cut -d: -f1)"; [ -n "$G1000" ] || G1000=1000
    run_cmd "${Z[@]}" userspace -H "$POOL/data"
    assert_rc 0 "$RC" "userspace -H"
    assert_contains "userspace row for uid 1000" \
        "$(printf 'POSIX User\t%s\t512B\t1G\t1\tnone' "$U1000")" "$OUT"
    run_cmd "${Z[@]}" groupspace -H "$POOL/data"
    assert_rc 0 "$RC" "groupspace -H"
    assert_contains "groupspace row for gid 1000" \
        "$(printf 'POSIX Group\t%s\t512B\t4M\t1\tnone' "$G1000")" "$OUT"

    shared_none_roundtrip "${Z[@]}"

    # The project family (this oracle ships the `project` feature): the set
    # is ACCEPTED (the oxide branch refuses it — see its pin below). A fresh
    # dataset pins the projectspace row (root znode only: 512B / 1).
    run_cmd "${Z[@]}" create "$POOL/d10pr"
    assert_rc 0 "$RC" "create $POOL/d10pr"
    run_cmd "${Z[@]}" set projectquota@0=1G "$POOL/d10pr"
    assert_rc 0 "$RC" "set projectquota@0=1G (project feature enabled)"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "${Z[@]}" get -H -o value projectquota@0 "$POOL/d10pr"
    assert_rc 0 "$RC" "get projectquota@0"
    assert_eq "projectquota value" "1G" "$OUT"
    run_cmd "${Z[@]}" projectspace -H "$POOL/d10pr"
    assert_rc 0 "$RC" "projectspace -H"
    assert_eq "projectspace row (fresh dataset)" \
        "$(printf 'Project\t0\t512B\t1G\t1\tnone')" "$OUT"
    run_cmd "${Z[@]}" destroy "$POOL/d10pr"
    assert_rc 0 "$RC" "destroy $POOL/d10pr"

    # Per-file projid (the zfs_project patch): set, list, clear, list.
    P="$ALTROOT/$POOL/data/up/f1k"
    run_cmd "${Z[@]}" project -p 42 "$P"
    assert_rc 0 "$RC" "zfs project -p 42"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "${Z[@]}" project "$P"
    assert_rc 0 "$RC" "zfs project <file> (list)"
    assert_eq "project id listed" "$(printf '   42 - %s' "$P")" "$OUT"
    run_cmd "${Z[@]}" project -C "$P"
    assert_rc 0 "$RC" "zfs project -C (clear)"
    run_cmd "${Z[@]}" project "$P"
    assert_eq "project id cleared to 0" "$(printf '    0 - %s' "$P")" "$OUT"

    shared_error_surface "${Z[@]}"

    # P2.46 quota-set gate (shared surface): the two 1 MiB files above make
    # the dataset's used space > 1k, so the budget is refused (C
    # `dsl_dataset_set_refquota_check`'s ENOSPC). Only `none` clears it
    # (C refuses a literal `0`) — released for the later space-sensitive
    # sections.
    run_cmd "${Z[@]}" set quota=1k "$POOL/data"
    assert_rc 255 "$RC" "set quota below used refused"
    assert_eq "below-used error text (parity)" \
        "cannot set property for '$POOL/data': size is less than current used or reserved space" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"
    run_cmd "${Z[@]}" set quota=none "$POOL/data"
    assert_rc 0 "$RC" "set quota=none (clear)"
    assert_eq "set is silent" "" "$OUT"

elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"

    # The harness dataset (same defensive pattern as the zfs branch).
    run_cmd "$OFS" create "$POOL/data"
    if [ "$RC" -ne 0 ]; then
        assert_contains "create refused (D06 leaves the dataset)" \
            "dataset already exists" "$ERR"
    else
        ok "create $POOL/data (rc=0)"
    fi

    # The ZPL vdev (userspace/groupspace/project route through it).
    run_cmd "$OFS" fs format "$POOL/data" --size 8M
    assert_rc 0 "$RC" "fs format (ZPL vdev)"
    run_cmd "$OFS" fs create "$POOL/data" f1k
    assert_rc 0 "$RC" "fs create f1k"
    run_cmd "$OFS" fs write "$POOL/data" f1k --file "$PAYLOAD"
    assert_rc 0 "$RC" "fs write f1k (1M)"

    shared_quota_pins "$OFS"

    # The oxide used/objused columns: the logical size of the owned znodes
    # (no chown surface in the engine — f1k is owned by uid/gid 0, so uid
    # 1000 has zero usage).
    run_cmd "$OFS" get -H -o value userused@1000 "$POOL/data"
    assert_rc 0 "$RC" "get userused@1000"
    assert_eq "userused value (oxide: no uid-1000 files)" "0B" "$OUT"
    run_cmd "$OFS" get -H -o value userobjused@1000 "$POOL/data"
    assert_eq "userobjused value" "0" "$OUT"
    run_cmd "$OFS" get -H -o value groupused@1000 "$POOL/data"
    assert_eq "groupused value" "0B" "$OUT"
    run_cmd "$OFS" get -H -o value groupobjused@1000 "$POOL/data"
    assert_eq "groupobjused value" "0" "$OUT"
    run_cmd "$OFS" get -H -o value userused@0 "$POOL/data"
    assert_eq "userused@0 (logical size of f1k)" "1M" "$OUT"
    run_cmd "$OFS" get -H -o value userobjused@0 "$POOL/data"
    assert_eq "userobjused@0 (one file)" "1" "$OUT"

    # The oxide userspace/groupspace verbs (per-uid row; C's `zfs userspace`
    # lists every uid with a header — the shapes diverge by design).
    run_cmd "$OFS" userspace "$POOL/data" 1000
    assert_rc 0 "$RC" "userspace <ds> 1000"
    assert_eq "userspace row (uid 1000)" "user  1000  0  1G  0  none" "$OUT"
    run_cmd "$OFS" userspace "$POOL/data" 0
    assert_eq "userspace row (uid 0)" "user  0  1M  none  1  none" "$OUT"
    run_cmd "$OFS" groupspace "$POOL/data" 1000
    assert_rc 0 "$RC" "groupspace <ds> 1000"
    assert_eq "groupspace row (gid 1000)" "group  1000  0  4M  0  none" "$OUT"
    run_cmd "$OFS" groupspace "$POOL/data" 0
    assert_eq "groupspace row (gid 0)" "group  0  1M  none  1  none" "$OUT"

    shared_none_roundtrip "$OFS"

    # The project-quota divergence: the engine has no project family → the
    # C-faithful NOTSUP wording (the C oracle's `project` feature accepts
    # the set — see the zfs branch above).
    run_cmd "$OFS" set projectquota@0=1G "$POOL/data"
    assert_rc 255 "$RC" "set projectquota@0 (no project family)"
    assert_eq "NOTSUP error text" \
        "cannot set property for '$POOL/data': operation not supported on this dataset" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"
    run_cmd "$OFS" get -H -o value projectquota@0 "$POOL/data"
    assert_rc 0 "$RC" "get projectquota@0"
    assert_eq "projectquota value (oxide: '-' )" "-" "$OUT"

    # Per-file projid (`ofs project -s/-g`).
    run_cmd "$OFS" project -s "$POOL/data/f1k" 42
    assert_rc 0 "$RC" "ofs project -s 42"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$OFS" project -g "$POOL/data/f1k"
    assert_rc 0 "$RC" "ofs project -g"
    assert_eq "projid value" "42" "$OUT"

    shared_error_surface "$OFS"

    # P2.46 quota-set gate (shared surface): f1k's 1 MiB makes the used
    # space > 1k (the oxide used counter is the znodes' logical size), so
    # the budget is refused — the same C wording as the zfs branch. Only
    # `none` clears it (C refuses a literal `0`).
    run_cmd "$OFS" set quota=1k "$POOL/data"
    assert_rc 255 "$RC" "set quota below used refused"
    assert_eq "below-used error text (parity)" \
        "cannot set property for '$POOL/data': size is less than current used or reserved space" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"
    run_cmd "$OFS" set quota=none "$POOL/data"
    assert_rc 0 "$RC" "set quota=none (clear)"
    assert_eq "set is silent" "" "$OUT"
else
    fail "D10: unknown BACKEND $BACKEND"
fi

printf 'D10 [complete]\n'
