# Wire Parity — `opool status` / `ofs list`

K0 acceptance gate (see `PLAN_K0.md` §3): the OxideFS CLIs must produce
**byte-for-byte identical** output to the corresponding live OpenZFS CLIs when
reading a live pool through `/dev/zfs`, before any OxideFS kernel code is
involved.

Verified against **OpenZFS 2.4.4** with a single-file pool `tank`
(`/tmp/tank.img`), datasets `tank`, `tank/data`, `tank/data/deep`,
altroot `/zfs`.

## Verified surfaces

| OxideFS invocation       | Matches          | Notes                                                                                          |
|--------------------------|------------------|------------------------------------------------------------------------------------------------|
| `opool status`           | `zpool status`   | All active pools; consecutive pool sections separated by one blank line                         |
| `opool status tank`      | `zpool status tank` | `config:` tree (file vdev row included), `errors: No known data errors` footer             |
| `opool status bogus`     | `zpool status bogus` | stderr `cannot open 'bogus': no such pool`, rc=1, no stdout                                |
| `ofs list`               | `zfs list`       | Default columns NAME/USED/AVAIL/REFER/MOUNTPOINT; human byte sizes; 2-space separator          |
| `ofs list <name>...`     | `zfs list <name>...` | Each name lists **exactly** that dataset (pool names included, no recursion), in given order |
| `ofs list -o a,b,...`    | `zfs list -o a,b,...` | Column order per spec; numerics right-justified, text left-justified, last column unpadded   |
| `ofs list nonexistent`   | `zfs list nonexistent` | stderr `cannot open 'nonexistent': dataset does not exist`, rc=1, no stdout (header is lazy)|
| `ofs list tank bogus`    | `zfs list tank bogus` | Table for the good name on stdout + error on stderr, rc=1                                  |
| `ofs list -o bogus`      | `zfs list -o bogus` | First stderr line + rc=2 (see deviation D1)                                                  |

## How it is verified

**Parity tests** (spawn the built binary and diff stdout/stderr/rc against the
live `zpool`/`zfs`; self-skip when `zpool`/`zfs` or the `tank` pool is
unavailable):

- `commands/opool/tests/parity_status.rs` — 3 tests
- `commands/ofs/tests/parity_list.rs` — 7 tests

```sh
cargo test -p opool -p ofs
```

**Manual byte diff** (catches anything the tests don't cover):

```sh
diff <(./target/debug/opool status tank) <(zpool status tank)
diff <(./target/debug/opool status)      <(zpool status)
diff <(./target/debug/ofs list)          <(zfs list)
# or byte-exact:
test -p <(./target/debug/opool status tank | cat -A) <(zpool status tank | cat -A)
```

**Wire-shape probe** (deeper property-parity work — raw `OBJSET_STATS`
`props` / `OBJSET_ZPLPROPS` nvlist shapes from a live pool, through this
project's own `oxidefs-user` decode path): `crates/oxidefs-user/examples/wire_probe.rs`
(`cargo run -p oxidefs-user --example wire_probe <dataset>`; see the example's
header for when to use it).

## Intentional deviations

The following are **deliberately not reproduced** for this parity scope. They
are acceptable by design (K0 gate) and must be re-checked if the parity scope
widens.

- **D1 — `zfs list -o <bad>` usage dump.** We match the first stderr line
  (`bad property list: invalid property 'bogus'`) and rc=2. OpenZFS then
  prints a long, version-specific usage dump; reproducing it would pin us to
  one `libzfs` version and is out of scope. (`parity_list.rs` header.)
- **D2 — no `-r/--recursive` on `ofs list`.** Positional names list exactly
  that dataset (including pool names), which is exactly what `zfs list <name>`
  does *without* `-r`. Recursive subtree listing is not implemented.
- **D3 — single pool for `opool status <name>`.** `zpool status a b`
  (multiple positional pools) is not reproduced; `opool status` with no name
  already covers the all-pools form, which is the live behavior here.
- **D4 — `opool status -v` is accepted but a no-op.** Verbose output only
  differs from non-verbose when a pool has data errors; `tank` has none, so
  the two forms are byte-identical on the live target. The flag is parsed for
  interface stability, not rendered.
- **D5 — OxideFS-only options are retained.** `--json`, `--mount` (global on
  both CLIs) and `--pool`/`--snaps` on `ofs list` have no counterpart in
  `zfs`/`zpool`. They are exercised only through the OxideFS descriptor / FUSE
  paths and never affect the parity text output.

## Where the rendering lives

- Value accessors + pure render helpers: `crates/oxidefs-user/src/pool.rs`
  (`render_pool_status`, `push_vdev_row`, …) and
  `crates/oxidefs-user/src/dataset.rs` (`render_dataset_list`,
  `parse_list_columns`, `dataset_list_row`, …).
- CLIs are thin wrappers: `commands/opool/src/main.rs::cmd_status`,
  `commands/ofs/src/main.rs::cmd_list`.
- Mountpoints are derived client-side from the pool `altroot` property
  (kernel does not return a `mountpoint` dataset property), cached per pool.
