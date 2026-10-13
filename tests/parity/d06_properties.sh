#!/usr/bin/env bash
# D06 — dataset properties (K4 D06): `set` / `get` a stored property (one of
# each kind), read a derived one, and the `zfs set` read-only gate. The
# value-only output (`get -H -o value`) and the C `zfs set` readonly wording
# are the byte-parity surface; the engine renders integers literally, which is
# C `zfs get` with `-p` (so the zfs branch pins `-p`, the oxide branch is
# always-literal and needs no flag).
#
# P2.46: the `reservation=` pool-space hold is pinned on the shared surface
# too — it renders C-style nicenum (`none`/`1M`) on BOTH backends (unlike
# `recordsize`), so no `-p` flag is needed anywhere in that block.
#
# P2.47: the `refquota` / `refreservation` siblings (C
# `dsl_dataset_set_refquota` / `dsl_dataset_set_refreservation`) join the
# shared surface — the same nicenum render and C set-gate wordings, pinned
# byte-identically on both backends.
#
# P2.48: the `available=` reporting surface (C `dsl_get_available` /
# `dsl_dir_space_available`) — the pool geometry differs across backends
# (C's 48M loop vs the oxide 64M file), so absolute AVAIL byte pins are
# impossible: these are RELATIONAL raw-value pins (`-p` on the zfs branch
# for C's literal render; the oxide engine always renders literals).
#
# P1.50: the user-property surface (C `ZPROP_USERPROP` — `zfs_prop_user`:
# every char is `zprop_valid_char` = `a-z0-9-_.:` **and** at least one `:`)
# joins the shared surface — the set/get round-trip (source `local`), the
# unset `-`/`-` row, the pool-root inheritance (`inherited from <pool>`,
# C walks the `spa` level), the per-dataset `inherit` clear (not
# type-gated), the per-command invalid-name wordings, the `ZAP_MAXNAMELEN`
# (256) too-long gate, and the `get all` inclusion — all byte-identical on
# both backends.
. "$(dirname "${BASH_SOURCE[0]}")/lib.sh"

# The `reservation` pins (P2.46, both backends byte-identical): the set is
# silent, the value renders nicenum (`1M`) with source `local`, a hold past
# the pool's available space is the C ENOSPC wording (rc 255), and `none`
# releases it back to `none` (source stays `local` — C-probed). The hold is
# released before the section ends (the pool is shared across D01–D11/S/X).
shared_reservation_pins() {
    run_cmd "$@" set reservation=1m "$POOL/data"
    assert_rc 0 "$RC" "set reservation=1m"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value reservation "$POOL/data"
    assert_rc 0 "$RC" "get reservation"
    assert_eq "reservation value (parity)" "1M" "$OUT"
    run_cmd "$@" get -H -o source reservation "$POOL/data"
    assert_eq "reservation source (parity)" "local" "$OUT"

    run_cmd "$@" set reservation=999999m "$POOL/data"
    assert_rc 255 "$RC" "set reservation over-available refused"
    assert_eq "ENOSPC error text (parity)" \
        "cannot set property for '$POOL/data': size is greater than available space" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set reservation=none "$POOL/data"
    assert_rc 0 "$RC" "set reservation=none (release)"
    run_cmd "$@" get -H -o value reservation "$POOL/data"
    assert_eq "reservation value (none roundtrip)" "none" "$OUT"
    run_cmd "$@" get -H -o source reservation "$POOL/data"
    assert_eq "reservation source (none roundtrip)" "local" "$OUT"
}

# The `refreservation` pins (P2.47, both backends byte-identical): the
# sibling of `reservation` (C `dsl_dataset_set_refreservation`) — the same
# nicenum render, the same space-available ENOSPC set-gate, and `none`
# releases the hold (C-probed on both the zfs oracle and the oxide engine).
shared_refreservation_pins() {
    run_cmd "$@" set refreservation=1m "$POOL/data"
    assert_rc 0 "$RC" "set refreservation=1m"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value refreservation "$POOL/data"
    assert_rc 0 "$RC" "get refreservation"
    assert_eq "refreservation value (parity)" "1M" "$OUT"
    run_cmd "$@" get -H -o source refreservation "$POOL/data"
    assert_eq "refreservation source (parity)" "local" "$OUT"

    run_cmd "$@" set refreservation=999999m "$POOL/data"
    assert_rc 255 "$RC" "set refreservation over-available refused"
    assert_eq "ENOSPC error text (parity)" \
        "cannot set property for '$POOL/data': size is greater than available space" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set refreservation=none "$POOL/data"
    assert_rc 0 "$RC" "set refreservation=none (release)"
    run_cmd "$@" get -H -o value refreservation "$POOL/data"
    assert_eq "refreservation value (none roundtrip)" "none" "$OUT"
    run_cmd "$@" get -H -o source refreservation "$POOL/data"
    assert_eq "refreservation source (none roundtrip)" "local" "$OUT"
}

# The `refquota` pins (P2.47, both backends byte-identical): the sibling of
# `quota` (C `dsl_dataset_set_refquota`) — nicenum render, the `none`-only
# value gate (`refquota=0` refused), and `none` clears it (C-probed). The
# below-used ENOSPC wording shares C's `quota` set-gate and is byte-pinned by
# the Rust unit test `set_refquota_below_used_gate` + the D10 `quota` pin
# (writing used space here would pollute the shared $POOL/data across D01–D11).
shared_refquota_pins() {
    run_cmd "$@" set refquota=1G "$POOL/data"
    assert_rc 0 "$RC" "set refquota=1G"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value refquota "$POOL/data"
    assert_rc 0 "$RC" "get refquota"
    assert_eq "refquota value (parity)" "1G" "$OUT"
    run_cmd "$@" get -H -o source refquota "$POOL/data"
    assert_eq "refquota source (parity)" "local" "$OUT"

    run_cmd "$@" set refquota=0 "$POOL/data"
    assert_rc 255 "$RC" "set refquota=0 (none-only gate) refused"
    assert_eq "use-none error text (parity)" \
        "cannot set property for '$POOL/data': use 'none' to disable quota/refquota" "$ERR"
    assert_eq "error has empty stdout" "" "$OUT"

    run_cmd "$@" set refquota=none "$POOL/data"
    assert_rc 0 "$RC" "set refquota=none (clear)"
    run_cmd "$@" get -H -o value refquota "$POOL/data"
    assert_eq "refquota value (none roundtrip)" "none" "$OUT"
    run_cmd "$@" get -H -o source refquota "$POOL/data"
    assert_eq "refquota source (none roundtrip)" "local" "$OUT"
}

# The `inherit` pins (P1.3, both backends byte-identical): the C `zfs inherit`
# global gates (readonly / non-inheritable + the quota hint / the `-S` revert
# gate / the `invalid property` usage) fire before any dataset open, and the
# per-dataset revert clears a local value. The multi-line error surfaces (the
# quota hint; the rc-2 usage lead) are pinned by first line (`assert_first_line`)
# — the C `inherit` usage text is 6.8 KB. The D06 surface value is restored
# before the section ends (the pool is shared across D01–D11/S/X).
shared_inherit_pins() {
    # readonly (C `type` PROP_READONLY): a single line, rc 1 (before any open).
    run_cmd "$@" inherit type "$POOL/data"
    assert_rc 1 "$RC" "inherit type (readonly) refused"
    assert_eq "readonly error text (parity)" "type property is read-only" "$ERR"
    assert_eq "readonly has empty stdout" "" "$OUT"

    # non-inheritable, quota family (C adds the two-line hint): pin the first
    # line (the full 3-line hint is byte-pinned by the Rust integration test).
    run_cmd "$@" inherit quota "$POOL/data"
    assert_rc 1 "$RC" "inherit quota (non-inheritable) refused"
    assert_first_line "quota hint first line (parity)" "'quota' property cannot be inherited" "$ERR"
    assert_eq "non-inheritable has empty stdout" "" "$OUT"

    # the `-S` revert gate (C `volsize`): a single line, rc 1.
    run_cmd "$@" inherit -S volsize "$POOL/data"
    assert_rc 1 "$RC" "inherit -S volsize (revert) refused"
    assert_eq "revert error text (parity)" \
        "'volsize' property cannot be reverted to a received value" "$ERR"

    # C `invalid property` (rc 2): the MVP-only `reserved` and an unknown name
    # both print the lead + the C usage — pin the first line.
    run_cmd "$@" inherit reserved "$POOL/data"
    assert_rc 2 "$RC" "inherit reserved (invalid) refused"
    assert_first_line "invalid property lead (parity)" "invalid property 'reserved'" "$ERR"
    assert_eq "invalid has empty stdout" "" "$OUT"

    run_cmd "$@" inherit notaprop "$POOL/data"
    assert_rc 2 "$RC" "inherit notaprop (invalid) refused"
    assert_first_line "invalid property lead (parity)" "invalid property 'notaprop'" "$ERR"

    # the per-dataset revert: a local value is cleared → the default
    # resolves. Pin the fall-through against the POOL's default (read
    # dynamically — the C oracle build may carry non-upstream defaults,
    # e.g. this sandbox's compression=on vs. upstream off) + the `default`
    # source; the D06 surface value is restored before the section ends.
    run_cmd "$@" set compression=lz4 "$POOL/data"
    assert_rc 0 "$RC" "set compression=lz4 (inherit fixture)"
    run_cmd "$@" inherit compression "$POOL/data"
    assert_rc 0 "$RC" "inherit compression (revert local)"
    assert_eq "inherit is silent" "" "$OUT"
    assert_eq "inherit has empty stderr" "" "$ERR"
    run_cmd "$@" get -H -o value compression "$POOL"
    local pool_default="$OUT"
    run_cmd "$@" get -H -o value compression "$POOL/data"
    assert_eq "inherit cleared the local value (falls to the pool default)" \
        "$pool_default" "$OUT"
    run_cmd "$@" get -H -o source compression "$POOL/data"
    assert_eq "compression source is default" "default" "$OUT"
    run_cmd "$@" set compression=lz4 "$POOL/data"
    assert_rc 0 "$RC" "set compression=lz4 (restore)"

    # a missing dataset → C `cannot open` (rc 1).
    run_cmd "$@" inherit compression "$POOL/nosuch"
    assert_rc 1 "$RC" "inherit on a missing dataset refused"
    assert_eq "cannot open error text (parity)" \
        "cannot open '$POOL/nosuch': dataset does not exist" "$ERR"
    assert_eq "missing has empty stdout" "" "$OUT"
}

# The user-property pins (P1.50, both backends byte-identical): a valid user
# property (C `zfs_prop_user`: every char is `zprop_valid_char` = `a-z0-9-_.:`
# **and** at least one `:`) round-trips with source `local`, an unset one
# renders the `-`/`-` row, one set on the pool root reads `inherited from
# <pool>` for a child (C walks the `spa` level), `inherit` clears it per
# dataset (not type-gated), `get all` **includes** the chain-visible user
# props after the registry rows (C-probed), a no-colon name is refused per
# command (`set` rc 255 / `get` rc 2 / `inherit` rc 2 first line), and a name
# at `ZAP_MAXNAMELEN` (256) that is otherwise valid is `too long` (rc 255).
# The user properties left on $POOL and $POOL/data are cleared before the
# section ends (the pool is shared across D01–D11/S/X).
shared_userprop_pins() {
    # A valid user property — silent set, value + source `local`.
    run_cmd "$@" set com.sun:test=hello "$POOL/data"
    assert_rc 0 "$RC" "set com.sun:test"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$@" get -H -o value com.sun:test "$POOL/data"
    assert_rc 0 "$RC" "get com.sun:test"
    assert_eq "user property value (parity)" "hello" "$OUT"
    run_cmd "$@" get -H -o source com.sun:test "$POOL/data"
    assert_rc 0 "$RC" "get com.sun:test source"
    assert_eq "user property source (parity)" "local" "$OUT"

    # An unset user property renders C's `-`/`-` row.
    run_cmd "$@" get -H -o value com.sun:unset "$POOL/data"
    assert_rc 0 "$RC" "get com.sun:unset"
    assert_eq "unset user property value (parity)" "-" "$OUT"
    run_cmd "$@" get -H -o source com.sun:unset "$POOL/data"
    assert_rc 0 "$RC" "get com.sun:unset source"
    assert_eq "unset user property source (parity)" "-" "$OUT"

    # `inherit` on a user property: a per-dataset clear (rc 0, silent), not
    # type-gated (the volume leg is pinned by the Rust e2e `inherit_user_prop`).
    run_cmd "$@" inherit com.sun:test "$POOL/data"
    assert_rc 0 "$RC" "inherit com.sun:test (user prop)"
    assert_eq "inherit is silent" "" "$OUT"
    assert_eq "inherit has empty stderr" "" "$ERR"
    run_cmd "$@" get -H -o value com.sun:test "$POOL/data"
    assert_eq "inherit cleared the user property" "-" "$OUT"

    # A user property set on the pool root reads `inherited from <pool>` for
    # a child (C walks the `spa` level — C-probed); `inherit` on the root
    # clears it and the child reverts to the `-`/`-` row.
    run_cmd "$@" set com.sun:chain=42 "$POOL"
    assert_rc 0 "$RC" "set com.sun:chain on the pool root"
    run_cmd "$@" get -H -o value com.sun:chain "$POOL/data"
    assert_rc 0 "$RC" "get com.sun:chain (inherited)"
    assert_eq "inherited user property value (parity)" "42" "$OUT"
    run_cmd "$@" get -H -o source com.sun:chain "$POOL/data"
    assert_rc 0 "$RC" "get com.sun:chain source (inherited)"
    assert_eq "inherited user property source (parity)" "inherited from $POOL" "$OUT"
    run_cmd "$@" inherit com.sun:chain "$POOL"
    assert_rc 0 "$RC" "inherit com.sun:chain on the pool root"
    run_cmd "$@" get -H -o value com.sun:chain "$POOL/data"
    assert_eq "pool-root inherit cleared the user property" "-" "$OUT"

    # `get all` **includes** the chain-visible user properties (C-probed),
    # appended after the registry rows.
    run_cmd "$@" set com.sun:test=hello "$POOL/data"
    assert_rc 0 "$RC" "set com.sun:test (get all fixture)"
    run_cmd "$@" get all "$POOL/data"
    assert_rc 0 "$RC" "get all"
    assert_eq "get all lists the user property (parity)" \
        "$POOL/data com.sun:test hello local" \
        "$(printf '%s\n' "$OUT" | grep -F 'com.sun:test' | tr -s ' ' || true)"
    run_cmd "$@" inherit com.sun:test "$POOL/data"
    assert_rc 0 "$RC" "inherit com.sun:test (release fixture)"

    # A no-colon name (the D06 prose `com.sun.test`) — the per-command C
    # wordings: `set` is a single line; `get` / `inherit` carry the usage
    # dump (pin the first line).
    run_cmd "$@" set com.sun.test=x "$POOL/data"
    assert_rc 255 "$RC" "set com.sun.test (no colon) refused"
    assert_eq "invalid set error text (parity)" \
        "cannot set property for '$POOL/data': invalid property 'com.sun.test'" "$ERR"
    assert_eq "invalid set has empty stdout" "" "$OUT"

    run_cmd "$@" get com.sun.test "$POOL/data"
    assert_rc 2 "$RC" "get com.sun.test (no colon) refused"
    assert_first_line "bad property list lead (parity)" \
        "bad property list: invalid property 'com.sun.test'" "$ERR"

    run_cmd "$@" inherit com.sun.test "$POOL/data"
    assert_rc 2 "$RC" "inherit com.sun.test (no colon) refused"
    assert_first_line "invalid inherit lead (parity)" \
        "invalid property 'com.sun.test'" "$ERR"

    # A name at ZAP_MAXNAMELEN (256) — otherwise valid — is `too long`.
    local name
    name="a$(printf 'b%.0s' $(seq 253)):x"
    run_cmd "$@" set "${name}=hello" "$POOL/data"
    assert_rc 255 "$RC" "set 256-char name (too long) refused"
    assert_eq "too long error text (parity)" \
        "cannot set property for '$POOL/data': property name '${name}' is too long" "$ERR"
}

# Raw-value reads for the `available=` pins (C `-p` for the literal form;
# the oxide engine always renders literals). Defined here, called after the
# branch set `SUDO` / `OFS`. `run_cmd` stashes the output in `$OUT` (a global
# the caller may clobber), so each helper prints it for command substitution.
get_avail() {
    if [ "$BACKEND" = zfs ]; then
        run_cmd "${SUDO[@]}" zfs get -p -H -o value available "$1"
    else
        run_cmd "$OFS" get -H -o value available "$1"
    fi
    printf '%s\n' "$OUT"
}

get_used() {
    if [ "$BACKEND" = zfs ]; then
        run_cmd "${SUDO[@]}" zfs get -p -H -o value used "$1"
    else
        run_cmd "$OFS" get -H -o value used "$1"
    fi
    printf '%s\n' "$OUT"
}

# nrel <label> <a> <op> <b> — relational numeric comparison (lib.sh's
# assert_* are exact-text; the P2.48 pins are relational by design).
# The single-bracket `test` takes `A OP B` and knows only the named
# integer operators, so dispatch explicitly (the `=` arm is string
# equality — fine on both sides, which are always decimal here).
nrel() {
    local label="$1" a="$2" op="$3" b="$4" result=1
    case "$op" in
        =)  [ "$a" = "$b" ] && result=0 ;;
        !=) [ "$a" != "$b" ] && result=0 ;;
        "<")  [ "$a" -lt "$b" ] && result=0 ;;
        "<=") [ "$a" -le "$b" ] && result=0 ;;
        ">")  [ "$a" -gt "$b" ] && result=0 ;;
        ">=") [ "$a" -ge "$b" ] && result=0 ;;
        *)  fail "nrel: unknown operator '$op'" ;;
    esac
    if [ "$result" -eq 0 ]; then
        ok "$label"
    else
        fail "$label: [$op] $a [$b] is false"
    fi
}

# The `available=` reporting pins (P2.48, C `dsl_get_available` /
# `dsl_dir_space_available`): a reservation rolls up into the parent's used
# (the root's used rises and its available falls by the SAME delta, `none`
# releases the hold); a refreservation is headroom (the child's available is
# unchanged); a refquota caps the available below the walk. All holds are
# released before the section ends (the pool is shared across D01–D11/S/X).
#
# The restore checks are BOUNDED, not byte-exact: C settles the dnode
# overhead of a cleared property over the following txgs (live-probed
# residual ≤ 3072 B — small multiples of the 512 B dnode, clearing after an
# unpredictable number of roundtrips — `zfs_delayed_free` slack), while the
# oxide engine restores exactly (the bound then holds trivially). The hold
# itself (the MiB-scale delta) is always pinned exactly by the relational
# checks.
shared_available_pins() {
    local used0 avail0 used1 avail1 delta child0 child1 walk q4 q1
    local SLACK=65536 # C dnode-settlement slack (observed ≤ 3072 B)

    # (1) The reservation rollup (C `dsl_dir_set_reservation_sync_impl`):
    # `delta = MAX(used, new) - MAX(used, old)` charged to the root's used
    # (`DD_USED_CHILD_RSRV`), the root's available down by the same delta.
    used0="$(get_used "$POOL")"
    avail0="$(get_avail "$POOL")"
    run_cmd "$@" set reservation=4m "$POOL/data"
    assert_rc 0 "$RC" "set reservation=4m (rollup)"
    used1="$(get_used "$POOL")"
    avail1="$(get_avail "$POOL")"
    nrel "the rollup raises the root's used" "$used1" ">" "$used0"
    nrel "the rollup lowers the root's available" "$avail1" "<" "$avail0"
    delta=$((used1 - used0))
    nrel "the used rise == the available fall (within dnode slack)" \
        "$delta" "<=" "$((avail0 - avail1 + SLACK))"
    nrel "the used rise == the available fall (within dnode slack)" \
        "$delta" ">=" "$((avail0 - avail1 - SLACK))"
    nrel "the rollup is at most the 4 MiB hold" "$delta" "<=" 4194304
    nrel "the rollup is above 0" "$delta" ">" 0
    run_cmd "$@" set reservation=none "$POOL/data"
    assert_rc 0 "$RC" "set reservation=none (rollup release)"
    used1="$(get_used "$POOL")"
    avail1="$(get_avail "$POOL")"
    nrel "the release restores the root's used (within dnode slack)" \
        "$used1" "<=" "$((used0 + SLACK))"
    nrel "the release does not shrink the root's used past baseline" \
        "$used1" ">=" "$((used0 - SLACK))"
    nrel "the release restores the root's available (within dnode slack)" \
        "$avail1" ">=" "$((avail0 - SLACK))"
    nrel "the release does not grow the root's available past baseline" \
        "$avail1" "<=" "$((avail0 + SLACK))"

    # (2) The refreservation is headroom (C
    # `dsl_dataset_set_refreservation`): its rollup into the root's used is
    # exactly offset by the `dsl_get_available` headroom, so the child's
    # available is unchanged (within the dnode slack on C).
    child0="$(get_avail "$POOL/data")"
    run_cmd "$@" set refreservation=4m "$POOL/data"
    assert_rc 0 "$RC" "set refreservation=4m (headroom)"
    child1="$(get_avail "$POOL/data")"
    nrel "the refreservation is headroom, not a loss (within dnode slack)" \
        "$child1" ">=" "$((child0 - SLACK))"
    nrel "the refreservation headroom covers the rollup (within dnode slack)" \
        "$child1" "<=" "$((child0 + SLACK))"
    run_cmd "$@" set refreservation=none "$POOL/data"
    assert_rc 0 "$RC" "set refreservation=none (headroom release)"
    child1="$(get_avail "$POOL/data")"
    nrel "the release restores the child's available (within dnode slack)" \
        "$child1" ">=" "$((child0 - SLACK))"
    nrel "the release does not shrink the child's available" \
        "$child1" "<=" "$((child0 + SLACK))"

    # (3) The refquota caps the available (C `dsl_get_available`'s refquota
    # branch: `min(walk, refquota - referenced)`); a tighter cap is
    # strictly smaller; `none` restores the walk.
    walk="$(get_avail "$POOL/data")"
    run_cmd "$@" set refquota=4m "$POOL/data"
    assert_rc 0 "$RC" "set refquota=4m (cap)"
    q4="$(get_avail "$POOL/data")"
    nrel "the cap binds below the walk" "$q4" "<" "$walk"
    nrel "the cap is within the 4 MiB refquota" "$q4" "<=" 4194304
    nrel "the cap is above 0" "$q4" ">" 0
    run_cmd "$@" set refquota=1m "$POOL/data"
    assert_rc 0 "$RC" "set refquota=1m (tighter cap)"
    q1="$(get_avail "$POOL/data")"
    nrel "the tighter cap is strictly smaller" "$q1" "<" "$q4"
    nrel "the tighter cap is within the 1 MiB refquota" "$q1" "<=" 1048576
    nrel "the tighter cap is above 0" "$q1" ">" 0
    run_cmd "$@" set refquota=none "$POOL/data"
    assert_rc 0 "$RC" "set refquota=none (cap release)"
    q1="$(get_avail "$POOL/data")"
    nrel "the release restores the child's available (within dnode slack)" \
        "$q1" ">=" "$((walk - SLACK))"
    nrel "the release does not shrink the child's available" \
        "$q1" "<=" "$((walk + SLACK))"
}

if [ "$BACKEND" = zfs ]; then
    SUDO=( $SUDO_CMD )
    printf 'D06 [zfs]\n'
    # D04 leaves the harness dataset destroyed — recreate it for the property
    # surface (the property state is per-dataset, so a fresh head is fine).
    run_cmd "${SUDO[@]}" zfs create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    # Set two stored properties (one string, one integer) — silent on success.
    run_cmd "${SUDO[@]}" zfs set compression=lz4 "$POOL/data"
    assert_rc 0 "$RC" "set compression=lz4 $POOL/data"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "${SUDO[@]}" zfs set recordsize=8192 "$POOL/data"
    assert_rc 0 "$RC" "set recordsize=8192 $POOL/data"

    # Read them back, value-only (C `zfs get -H -o value`); `-p` for the
    # integer to pin the literal form the engine always renders.
    run_cmd "${SUDO[@]}" zfs get -H -o value compression "$POOL/data"
    assert_rc 0 "$RC" "get compression"
    assert_eq "compression value (C parity)" "lz4" "$OUT"
    run_cmd "${SUDO[@]}" zfs get -p -H -o value recordsize "$POOL/data"
    assert_rc 0 "$RC" "get recordsize"
    assert_eq "recordsize value (literal, C parity)" "8192" "$OUT"

    # A derived property resolves (C `zfs get -H -o value type`).
    run_cmd "${SUDO[@]}" zfs get -H -o value type "$POOL/data"
    assert_rc 0 "$RC" "get type (derived)"
    assert_eq "type value (C parity)" "filesystem" "$OUT"

    # The read-only gate (C `zfs set` `'<prop>' is readonly`, rc 255).
    run_cmd "${SUDO[@]}" zfs set used=1 "$POOL/data"
    assert_rc 255 "$RC" "set used (readonly) refused"
    assert_eq "readonly error text (C parity)" \
        "cannot set property for '$POOL/data': 'used' is readonly" "$ERR"

    shared_reservation_pins "${SUDO[@]}" zfs
    shared_refreservation_pins "${SUDO[@]}" zfs
    shared_refquota_pins "${SUDO[@]}" zfs
    shared_available_pins "${SUDO[@]}" zfs
    shared_inherit_pins "${SUDO[@]}" zfs
    shared_userprop_pins "${SUDO[@]}" zfs
elif [ "$BACKEND" = oxide ]; then
    OFS="$BIN/ofs"
    printf 'D06 [oxide]\n'
    run_cmd "$OFS" create "$POOL/data"
    assert_rc 0 "$RC" "create $POOL/data"
    run_cmd "$OFS" set compression=lz4 "$POOL/data"
    assert_rc 0 "$RC" "set compression=lz4 $POOL/data"
    assert_eq "set is silent" "" "$OUT"
    run_cmd "$OFS" set recordsize=8192 "$POOL/data"
    assert_rc 0 "$RC" "set recordsize=8192 $POOL/data"

    # Value-only reads (the engine always renders integers literally).
    run_cmd "$OFS" get -H -o value compression "$POOL/data"
    assert_rc 0 "$RC" "get compression"
    assert_eq "compression value (C parity)" "lz4" "$OUT"
    run_cmd "$OFS" get -H -o value recordsize "$POOL/data"
    assert_rc 0 "$RC" "get recordsize"
    assert_eq "recordsize value (literal, C parity)" "8192" "$OUT"

    run_cmd "$OFS" get -H -o value type "$POOL/data"
    assert_rc 0 "$RC" "get type (derived)"
    assert_eq "type value (C parity)" "filesystem" "$OUT"

    run_cmd "$OFS" set used=1 "$POOL/data"
    assert_rc 255 "$RC" "set used (readonly) refused"
    assert_eq "readonly error text (C parity)" \
        "cannot set property for '$POOL/data': 'used' is readonly" "$ERR"

    shared_reservation_pins "$OFS"
    shared_refreservation_pins "$OFS"
    shared_refquota_pins "$OFS"
    shared_available_pins "$OFS"
    shared_inherit_pins "$OFS"
    shared_userprop_pins "$OFS"
else
    fail "D06: unknown BACKEND $BACKEND"
fi
