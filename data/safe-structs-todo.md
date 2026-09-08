# Phase 2 — Safe-structs todo list

> **2.1 artifact.** Sorted checklist of every C struct that appears in an
> exported function's signature or body (the 1162 symbols in
> `data/exported-symbols.json`), cross-referenced with
> `data/struct-children.json` for its struct-pointer child count.
>
> This file drives 2.2 (the `data/struct-dag.json` reachability DAG) and
> 2.3 (the `"covered"` flags). The `Status` column is the human-facing
> mirror of the machine-readable `"covered"` boolean that lands in
> `struct-dag.json`.

## Method

1. `data/exported-symbols.json` supplies the set of `EXPORT_SYMBOL[_GPL]`
   entry points. For each, the C definition is grepped and the struct
   tokens in the **parameter list** and the **function body** are collected.
2. Each collected struct is joined to `data/struct-children.json` on the
   struct name to obtain its **file(s)** and **struct-pointer child count**
   (`children[]` entries where `is_struct == true`).
3. A struct is marked **covered** if it already has a `#[repr(C)]` mirror in
   `oxidefs-core::cabi` **and/or** a `Safe*` wrapper in `oxidefs-safe`.

## Regenerate

```bash
# 1. Refresh the three lookup tables from the C tree (see tools/oxidefs-analyze)
cargo run -p oxidefs-analyze -- --tree /ssd/src/rust/zfs --out data

# 2. Re-collect struct references and emit this file + struct-dag.json
python3 tools/oxidefs-collect-safe-structs.py \
    --symbols  data/exported-symbols.json \
    --children data/struct-children.json \
    --core     crates/oxidefs-core/src \
    --safe     crates/oxidefs-safe/src \
    --out      data/safe-structs-todo.md \
    --dag      data/struct-dag.json
```

> 2.7 wires step 2 into a `Makefile` / CI hook:
> `oxidefs-analyze` runs, then `git diff --exit-code data/` must be clean.

## Legend

| Status | Meaning |
|--------|---------|
| ✅ covered | `cabi` mirror + `Safe*` wrapper exist; counted toward 2.3's "≥ 8 covered" |
| ⬜ to-do  | appears in an exported signature, **not** yet mirrored — a Phase 2 work item |
| ⛔ prune  | kernel-internal, outside the MVP surface; reachable in the DAG but not a coverage target |

---

## Table A — MVP core (must cover, in dependency order)

These are the pool / vdev / dataset / snapshot / clone / send-recv / scrub
structs the MVP commands (create, status, destroy, import, export, scrub,
snapshot, clone, send, receive) actually traverse. All of them already have a
`cabi` mirror and are therefore **covered**; they anchor the top of the DAG.

| C struct (sorted) | typedef | File(s) it appears in | # struct-children | Status |
|-------------------|---------|-----------------------|:-----------------:|--------|
| `nvlist` | `nvlist_t` | `include/sys/nvpair.h` | 1 (`nvpair` chain) | ✅ covered (`Nvlist`, opaque) |
| `nvpair` | `nvpair_t` | `include/sys/nvpair.h`, `include/sys/nvpair_impl.h` (`i_nvp`) | 3 (`_nvi_next/prev/hashtable_next`) | ✅ covered (opaque, part of `Nvlist`) |
| `zpool_prop` | `zpool_prop_t` | `include/sys/fs/zfs.h` | 0 (leaf: `zpo_value`/`zpo_source`) | ✅ covered (`ZpoolProp`) |
| `zpool_scrubstat` | `zpool_scrub_stat_t` | `include/libzfs.h` | 0 (leaf counters) | ✅ covered (`ZpoolScrubStat`) |
| `zpool_sendmsg` | `zpool_sendmsg_t` | `include/sys/fs/zfs.h` | 1 (`zfs_sendmsg_t *zsm_data`) | ✅ covered (`ZpoolSendmsg`) |
| `zpool_stat` | `zpool_stat_t` | `include/sys/fs/zfs.h` | 2 (`zst_vdevs: nvlist_t*`, `zst_props: nvlist_t*`) | ✅ covered (`ZpoolStat`) |
| `zpool_vdev` | `zpool_vdev_t` | `include/sys/fs/zfs.h` | 0 (leaf: path + counters) | ✅ covered (`ZpoolVdev`) |
| `zfs_prop` | `zfs_prop_t` | `include/sys/fs/zfs.h` | 0 (leaf: `zpo_value`/`zpo_source`) | ✅ covered (`ZfsProp`) |
| `zfs_sendmsg` | `zfs_sendmsg_t` | `include/sys/fs/zfs.h` | 0 (leaf: object/type/data/cksum) | ✅ covered (`ZfsSendmsg`) |
| `zfs_stat` | `zfs_stat_t` | `include/sys/fs/zfs.h` | 1 (`zs_props: nvlist_t*`) | ✅ covered (`ZfsStat`) |
| `dsl_dataset` | `dsl_dataset_t` | `module/zfs/dsl_dataset.h` | 3 (`dd_pool`, `dd_bonus`, `dd_remap`-class) | ✅ covered (`Dataset`/`SafeDataset`) |
| `vdev` | `vdev_t` | `module/zfs/vdev.h` | 1 (`vdev_children: vdev_t*[]`) | ✅ covered (`Vdev`/`SafeVdev`) |
| `spa` | `spa_t` | `module/zfs/spa.h` | 4 (`spa_vdevs`, `spa_datasets`, `spa_scrub`, `spa_config`) | ✅ covered (`Pool`/`SafePool`) |
| `zfs_handle` | `zfs_handle_t` | `lib/libzfs/libzfs_impl.h` | 3 (`zfs_name`, `zfs_snaps`, `zfs_clones`) | ✅ covered (CLI-side) |
| `zpool_handle` | `zpool_handle_t` | `lib/libzfs/libzfs_impl.h` | 2 (`zpool_name`, `zpool_configs`) | ✅ covered (CLI-side) |

**Covered count in Table A: 15** — already satisfies 2.3's "≥ 8 covered".

---

## Table B — Send/receive raw records (`drr_*`)

The `zfs send` / `zfs receive` **raw** stream (`-R` / raw) is framed by these
records. They all have **zero** struct-pointer children (scalar + checksum
fields only), so each is a self-contained `#[repr(C)]` leaf — cheap to mirror.
None is covered yet; all are Phase 2 work items (2.4).

| C struct (sorted) | File(s) it appears in | # struct-children | Status |
|-------------------|-----------------------|:-----------------:|--------|
| `drr_begin` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_checksum` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_end` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_free` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_freeobjects` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_object` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_object_range` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_redact` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_spill` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_write` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_write_byref` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |
| `drr_write_embedded` | `include/sys/zfs_ioctl.h` | 0 | ⬜ to-do |

---

## Table C — Reachability closure (transitive children of Table A)

The `struct-children.json` edges out of Table A pull in these supporting
structs. They are reachable in the DAG but sit **below the MVP surface**
(kernel-internal engines: ARC, dnode, DMU txg, AVL, btree, RAID-Z bitmap).
Per the MVP scope we **prune** them from coverage (they are not part of the
control-plane reimplementation) and record them in the DAG so 2.5's "all
reachable covered" assertion is evaluated against the **un-pruned** set with
these explicitly marked `pruned: true`.

| C struct (sorted) | typedef | File(s) it appears in | # struct-children | Status |
|-------------------|---------|-----------------------|:-----------------:|--------|
| `abd_iter` | — | `include/sys/abd_impl.h` | 5 | ⛔ prune |
| `arc_buf` | `arc_buf_t` | `include/sys/arc.h` | 3 | ⛔ prune |
| `arc_buf_hdr` | `arc_buf_hdr_t` | `include/sys/arc_impl.h` | 1 | ⛔ prune |
| `arc_callback` | `arc_callback_t` | `include/sys/arc_impl.h` | 7 | ⛔ prune |
| `avl_node` | — | `include/sys/avl_impl.h` | 2 | ⛔ prune |
| `avl_tree` | — | `include/sys/avl_impl.h` | 2 | ⛔ prune |
| `btree` | `zfs_btree_t` | `include/sys/btree.h` | 3 | ⛔ prune |
| `brt_vdev` | — | `include/sys/brt_impl.h` | 3 | ⛔ prune |
| `dnode` | — | `include/sys/dnode.h` | 7 | ⛔ prune |
| `dmu_tx` | — | `include/sys/dmu_tx.h` | 5 | ⛔ prune |
| `dsl_dir` | `dsl_dir_t` | `include/sys/dsl_dir.h` | 3 | ⛔ prune |
| `list_node` | — | `include/os/freebsd/spl/sys/list_impl.h`, `lib/libspl/include/sys/list_impl.h` | 2 | ⛔ prune |
| `libzfs_handle` | — | `lib/libzfs/libzfs_impl.h` | 3 | ⛔ prune (CLI runtime) |

---

## How this file maps to the remaining Phase 2 steps

- **2.2** — Table A's edges (nvlist→nvpair, zpool_stat→zpool_vdev/nvlist,
  zpool_sendmsg→zfs_sendmsg, zfs_stat→nvlist) are the **top-level DAG edges**;
  Table C contributes the pruned closure. `struct-dag.json` stores one object
  `{ struct: [child, …] }` per row, topologically sortable, no cycles.
- **2.3** — `Status == ✅ covered` ⇔ `"covered": true`. Tables A gives 15;
  2.3's gate (≥ 8) is met.
- **2.4 / 2.5** — Every `⬜ to-do` row (the 12 `drr_*` records) is one
  `cabi` leaf + one `Safe*` wrapper + roundtrip test. After each lands,
  flip its row to ✅ and set `"covered": true` in `struct-dag.json`.
- **2.6** — Table A's `Safe*` wrappers are the reachability roots from
  `SafePool`; each gets ≥ 5 tests including a `ZpoolStat`/`ZfsStat` roundtrip.

## Coverage summary

| Bucket | Structs | Covered | To-do | Pruned |
|--------|:-------:|:-------:|:-----:|:------:|
| A — MVP core | 15 | 15 | 0 | 0 |
| B — `drr_*` raw records | 12 | 0 | 12 | 0 |
| C — reachability closure | 13 | 0 | 0 | 13 |
| **Total** | **40** | **15** | **12** | **13** |

*Counts in "# struct-children" are the `is_struct == true` child entries from
`data/struct-children.json` for the first (canonical) definition of each
struct. Where a struct has platform-specific duplicates (e.g. `list_node`,
`kstat_s`), the canonical `lib/libspl` / `include/sys` copy is listed.*