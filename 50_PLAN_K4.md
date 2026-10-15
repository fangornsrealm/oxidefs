# K4 — Datasets: full lifecycle, properties, delegation, quotas

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §4/§5/§7-K4).
> **Prerequisite: K3 green** (pool core + import/export working on both backends).
> **Interop caveat:** the interop direction where **OpenZFS reads an
> OxideFS-created pool** (e.g. `zfs mount` on an OxideFS pool) is gated on
> **K8a** (MOS persistence, `PLAN_K8.md` §2) — K8a must be green for that half of
> the interop tests to pass.

**Phase goal / scope**
- Dataset (ZPL) lifecycle on top of an existing pool: create, list, destroy
  (incl. recursive), rename, and real filesystem mount/unmount with working
  file I/O.
- Property management: set, get, inherit (full inheritance chain: dataset →
  parent dir → pool → compile-time default).
- Delegation: allow / unallow (per-dataset permission ACLs).
- Quota introspection: userspace / groupspace / projectspace (read-only
  enumeration), project (per-inode xattr).
- Pool-level: upgrade (feature-flag enablement).
- Sharing: share / unshare (NFS / SMB export management).
- Snapshot-adjacent operations (planned here for completeness; implementation
  gated on **K5**): rollback, bookmark, diff.
- This is the first phase that needs the DSL + ZPL + VFS layers.

---

## 1. Implementation (work items)

### 1.1 Port list (datasets)
```
dsl_pool.c, dsl_dataset.c, dsl_dir.c,
dsl_prop.c, dsl_synctask.c,
dsl_destroy.c, dsl_deadlist.c,
dsl_userhold.c, dsl_bookmark.c,
dsl_deleg.c,                       → oxidefs-zfs::dsl      (K4)
dmu_diff.c,                        → oxidefs-zfs::dmu      (K4)
zfs_sa.c, zfs_znode.c, zfs_quota.c,
zfs_vnops.c, zil.c, zfs_fuid.c     → oxidefs-zfs::zfsfs    (K4)
libzfs_share.c                     → oxidefs-user          (K4)
```

### 1.2 Operations

**Dataset create (§5.9)**
```
C path:
  zfs_do_create (cmd/zfs/zfs_main.c) → zfs_create (libzfs_dataset.c)
    → ZFS_IOC_CREATE (0x5a17) → zfs_ioc_create (module/zfs/zfs_ioctl.c:3998)
    → dsl_dataset.c dsl_dataset_create + dmu_objset.c dmu_objset_create
       + zfs_sa.c objset + dmu_tx; props via dsl_prop.c
Rust targets:
  oxidefs-zfs::dsl::dataset::create
  oxidefs-zfs::dmu::objset::create
  oxidefs-zfs::dsl::prop::set
  (zvol out of MVP: -V returns ENOSUP with the same error message.)
```

**Dataset list (§5.10)** — builds on the K0 read client:
```
C path:
  zfs_do_list → zfs_open (libzfs_dataset.c) + props
    → ZFS_IOC_OBJSET_STATS (0x5a12) → zfs_ioc_objset_stats (zfs_ioctl.c:2585)
       → dmu_objset.c dmu_objset_stats fills zc_objset_stats
    → ZFS_IOC_DATASET_LIST_NEXT (0x5a14) for enumeration
    → props: dsl_prop.c (dsl_prop_get + inheritance chain)
Rust targets:
  oxidefs-core::cabi::DmuObjsetStats  (exact dmu_objset_stats_t, include/sys/fs/zfs.h)
  oxidefs-zfs::dmu::objset::stats
  oxidefs-zfs::dsl::prop::{get,inherit}
  oxidefs-user::list  # formatting matching zfs_util.c print logic
```

**Dataset destroy (incl. recursive) (§5.11)**
```
C path:
  zfs_do_destroy → zfs_destroy (libzfs_dataset.c)
    → ZFS_IOC_DESTROY (0x5a18) → zfs_ioc_destroy (module/zfs/zfs_ioctl.c:4713)
    → dsl_dataset.c dsl_dataset_destroy + dsl_deadlist.c + dnode free
    → recursive: zfs_destroy_recursive (enumerate children first)
Rust targets:
  oxidefs-zfs::dsl::destroy::{dataset,recursive}
  oxidefs-zfs::dsl::deadlist::*
  dnode free + space accounting
```

**Dataset mount / unmount (§5.12)**
```
C path (userspace):
  zfs_do_mount → zfs_mount (lib/libzfs/libzfs_mount.c)
    → zfs_open + set mountpoint prop (ZFS_IOC_SET_PROP 0x5a16) + mount(2) "zfs"
C path (kernel side):
  zfs_vnops.c (root/lookup/read/write/create/rename/getattr/setattr),
  zfs_znode.c, zfs_sa.c, dmu.c read path, zil.c (zfs_zil_*), zfs_fuid.c
Rust targets:
  oxidefs-kmodule::vfs::*   # inode ops mirroring zfs_vnops.c
  oxidefs-zfs::zfsfs::{znode,vnops,zil,fuid}
  oxidefs-user::mount       # mount(2) against the module's fs type "zfs" for full
                            #   parity; if module not loaded, fall back to oxidefs-fuse
                            #   FUSE mount — CLI behavior identical, documented deviation
```

### 1.3 Additional dataset operations

The following operations complete the `zfs` dataset command surface. They are
ordered by dependency level: operations that build only on the K4 base
(create / list / destroy / mount) come first; operations that need K5
(snapshots) are last and marked **K5-gated**.

---

**Dataset rename (§5.13)**
```
C path:
  zfs_do_rename (cmd/zfs/zfs_main.c:4092) → zfs_rename (libzfs_dataset.c)
    → ZFS_IOC_RENAME (0x5a1a) → zfs_ioc_rename (zfs_ioctl.c:5224)
    → dataset:    dsl_dir.c dsl_dir_rename (rename the name in the dir ZAP,
                 update parent's child_dir_zapobj, update mountpoint prop)
    → snapshot:   dsl_dataset.c dsl_dataset_rename_snapshot (dsl_dataset.c:3103,
                 sync-task check+sync: update the head's ds_snapnames ZAP key,
                 unmount old name if mounted, -r recurses into children)
Rust targets:
  oxidefs-zfs::dsl::pool::rename_dataset     # dataset rename (name ZAP + mountpoint)
  oxidefs-zfs::dsl::pool::rename_snapshot    # snapshot tag rename (snapnames map)
  oxidefs-user::ioctl::rename                # CLI plumbing (ZFS_IOC_RENAME)
  oxidefs-user::dataset                      # output formatting
Dependencies:
  K4 base (create / list / destroy / name ZAP). No K5 dependency for
  dataset rename. Snapshot rename requires the snapnames map populated by K5.
Implementation notes:
  - Dataset rename: remove the old name from the pool's name ZAP, insert the
    new name → same dsobj, update the dataset's stored `name` field, and
    re-derive the `mountpoint` property (C `dsl_dir_rename` at dsl_dir.c:104).
    If the dataset is mounted, unmount the old path and remount at the new
    path (C `zfs_ioc_rename` checks `dmu_objset_type` for this).
  - Snapshot rename: update the `snapnames` BTreeMap key in the head dataset
    (C `dsl_dataset_rename_snapshot_sync_impl`, dsl_dataset.c:3038). The
    `-r` flag renames all child snapshots (C: `dsl_dataset_rename_snapshot`
    with `recursive=true` iterates `ds_next_snap_obj` chain).
  - Error parity: ENOENT (source not found), EEXIST (target exists),
    EXDEV (snapshot rename across datasets — "cannot rename: snapshots
    must be in the same filesystem").
```

**Status (2026-10-13): ✅ DONE — both C `zfs rename` forms (the head
rename and the snapshot tag rename, incl. the abbreviated target forms and
the recursive `-r`), pinned against live OpenZFS 2.4.4.**
- DSL: `oxidefs-zfs::dsl::rename::{dsl_rename, dsl_rename_snapshot}` — the
  snapshot branch removes `head@old` from the name ZAP, rewrites the
  snapshot record's `.name`, swaps the head's `snapnames` entry, adds
  `head@new`, and persists both records; `-r` covers the head + every
  descendant carrying the old tag (C `dsl_dataset_rename_snapshot_check_impl`
  gates: old missing → skip, new exists → EEXIST, `namelen+1+taglen ≥ 256`
  → ENAMETOOLONG). 8 unit tests in `dsl/rename.rs`; engine surface
  `oxidefs-server::engine::Pool::rename_snapshot`.
- CLI: `commands/ofs/src/rename.rs` — C's gate order (`-r`-on-a-head →
  message + usage rc 2 before the open; `zfs_open(source)`; no-op `strcmp`;
  snapshot branch: abbreviated reconstruction + same-head check, then
  `zfs_validate_name` on the reconstructed name reported with the *original*
  target; the verb) with the byte-pinned wordings, incl. the recursive
  EEXIST wording `a child dataset already has a snapshot with the new name`
  (C `flags.recursive && errno == EEXIST`, head or child collision) and the
  `entity_namecheck` component order. 5 e2e tests (`cargo test -p ofs
  --test rename`).
- Parity: `tests/parity/d05_rename.sh` — D05 **PASS on both backends**
  (zfs vs. live 2.4.4 + oxide): every head-gate pin retained, plus the
  snapshot section (no-op, missing snapshot source, cross-head, `#`,
  empty tag (both forms), multi-`@`, non-recursive EEXIST, the full /
  bare-tag / `@`-leading roundtrip, the recursive re-tag of head + child,
  recursive EEXIST (child and head collision), and the recursive skip of a
  descendant lacking the old tag).
- Documented remaining gap: the C `-p` (create the parent chain) and `-u`
  (unshare) flags are not exposed.

**Property set (§5.14)**
```
C path:
  zfs_do_set (cmd/zfs/zfs_main.c:4560) → zfs_prop_set (libzfs_dataset.c)
    → ZFS_IOC_SET_PROP (0x5a16) → zfs_ioc_set_prop (zfs_ioctl.c:3397)
    → zfs_set_prop_nvlist (zfs_ioctl.c:3154)
       → zfs_check_settable (zfs_ioctl.c:5292)  # per-prop validation
       → dsl_prop.c dsl_prop_set (store value + source=LOCAL in dd_props)
    → ZPL-specific: zfs_znode.c zfs_setattr, zfs_sa.c (recordsize, compression
       are applied at the objset level, not per-znode)
Rust targets:
  oxidefs-zfs::dsl::prop::set              # store in DslProps with source=Local
  oxidefs-zfs::dsl::prop::validate         # port of zfs_check_settable
  oxidefs-user::ioctl::set_prop            # CLI plumbing (ZFS_IOC_SET_PROP)
Dependencies:
  K4 base. The property registry (KNOWN_PROPS) and DslProps::set are
  already in dsl/prop.rs. The validation logic (zfs_check_settable) is
  the new work: per-property type checks, range checks, cross-property
  constraints (e.g. reservation ≤ available, quota ≥ referenced).
Implementation notes:
  - set stores the value with `DslPropSource::Local` in the dataset's
    `DslProps` map (already supports this — `DslProps::set` exists).
  - Validation (port `zfs_check_settable`, zfs_ioctl.c:5292):
    * `recordsize` must be a power of 2 in [4096, 1 MiB].
    * `quota` / `reserved` must be 0 or ≥ 128 KiB.
    * `reservation` ≤ `available` space (C checks `dsl_dir_willuse_space`).
    * `compression` must be a known algorithm name.
    * `checksum` must be a known checksum name.
    * Snapshots: only a subset of props are settable (C: `zfs_prop_settable`
      returns false for many props on snapshots — e.g. quota, reservation).
  - User properties (`com.sun.*` / arbitrary dot-prefixed): stored as
    `DslPropKind::Str` with source `Local`. C uses `ZPROP_USERPROP`.
```

**Property get (§5.15)**
```
C path:
  zfs_do_get (cmd/zfs/zfs_main.c:2223) → zfs_prop_get (libzfs_dataset.c)
    → ZFS_IOC_OBJSET_STATS (0x5a12) + ZFS_IOC_OBJSET_ZPLPROPS (0x5a13)
    → dsl_prop.c dsl_prop_get (resolve the inheritance chain)
       → dsl_prop.c dsl_prop_inherit (walk up: ds → parent dir → pool → default)
    → zfs_util.c zfs_prop_get_numeric / _string (format the value)
Rust targets:
  oxidefs-zfs::dsl::prop::get              # resolve a single prop (value + source)
  oxidefs-zfs::dsl::prop::get_all          # iterate all known + user props
  oxidefs-zfs::dsl::prop::inherit          # walk the chain (already stubbed)
  oxidefs-user::dataset::DatasetInfo       # already has prop accessors
  oxidefs-user::ioctl::get_props           # CLI plumbing
Dependencies:
  K4 base. `DslProps` and `KNOWN_PROPS` exist. The inheritance chain
  (dataset → parent → pool → default) is the new work.
Implementation notes:
  - `get` for a single property: check the dataset's `DslProps` map for a
    `Local` or `Inherited` record; if absent, walk up to the parent dir's
    dataset (C `dsl_prop_inherit`, dsl_prop.c:700), then to the pool
    (C: pool-level props in `dsl_pool_t`), then to the compile-time default
    (`DslPropDesc::default`).
  - `get` for all properties (`zfs get -a`): iterate `KNOWN_PROPS`, resolve
    each, and also include any user properties in the `DslProps` map.
  - The `source` column: `local` / `default` / `inherited` / `received` /
    `none` (C `zprop_source_t` → `DslPropSource`, already defined).
  - Output format: C `zfs_get_cbdata` in zfs_util.c — columns are
    `name, property, value, source` (or `-H` for scriptable). The existing
    `oxidefs-user::dataset::dataset_list_row` / `render_dataset_list`
    pattern can be extended.
```

**Property inherit (§5.16)**
```
C path:
  zfs_do_inherit (cmd/zfs/zfs_main.c:2519) → zfs_prop_inherit (libzfs_dataset.c)
    → ZFS_IOC_INHERIT_PROP (0x5a2b) → zfs_ioc_inherit_prop (zfs_ioctl.c:3444)
    → zfs_set_prop_nvlist with source=ZPROP_SRC_INHERITED (clears the local
      value, falls through to the inherited/default value)
    → -r (recursive): applies to all descendants
    → -S (set to received): reverts to the received value (K6-gated)
Rust targets:
  oxidefs-zfs::dsl::prop::inherit          # clear Local record, re-resolve
  oxidefs-user::ioctl::inherit_prop        # CLI plumbing (ZFS_IOC_INHERIT_PROP)
Dependencies:
  K4 base. Requires `prop::set` (§5.14) and `prop::get` (§5.15).
  The `-S` (received) variant requires K6 (receive).
Implementation notes:
  - inherit = delete the `Local` record for the property from `DslProps`,
    then re-resolve via the inheritance chain (which now finds the
    inherited or default value). C does this by calling
    `zfs_set_prop_nvlist` with `ZPROP_SRC_INHERITED`, which clears the
    local value.
  - Recursive (`-r`): iterate all descendant datasets (C: `zfs_for_each`
    with `ZFS_ITER_RECURSE`), call inherit on each.
  - Inheritability check: C `zfs_prop_inheritable` returns false for
    `quota`, `reservation`, `volsize` — these cannot be inherited (they
    have no meaningful parent value). Return EINVAL for those.
```

**Snapshot holds — list (§5.17)**
```
C path:
  zfs_do_holds (cmd/zfs/zfs_main.c:6910) → zfs_snapshot_get_holds
    (libzfs_dataset.c) → zfs_for_each over snapshots → dsl_userhold.c
    dsl_userhold_get_holds (enumerate the holds ZAP / map)
  → print_holds (zfs_main.c:6960) — format "DATASET  TAG  TIME  CREATOR"
Rust targets:
  oxidefs-zfs::dsl::userhold::user_get_holds   # already exists
  oxidefs-user::dataset::DatasetInfo           # add holds accessor
  oxidefs-user::holds (new)                    # CLI formatting
Dependencies:
  K4 base. `user_hold` / `user_release` / `user_get_holds` are already
  in `dsl/userhold.rs`. The new work is the CLI listing command and
  the formatting.
Implementation notes:
  - `ofs holds tank/data@snap1`: resolve the snapshot, read its
    `DslDataset::userholds` BTreeMap, print each tag with its hold time.
  - `ofs holds -r tank/data`: iterate all snapshots of `tank/data` (the
    `snapnames` map), collect holds for each, print with dataset column.
  - Output format (C `print_holds`): columns are `DATASET`, `TAG`,
    `TIME`, `CREATOR`. The `CREATOR` field is the uid of the process
    that placed the hold — in the MVP, store the uid in the hold record
    (C stores it in the holds ZAP value; the MVP `DslUserHold` struct
    already has a `uid` field).
```

**Allow / unallow — delegation (§5.18)**
```
C path:
  zfs_do_allow (cmd/zfs/zfs_main.c:6676) / zfs_do_unallow (:6682)
    → zfs_do_allow_unallow_impl (:6571) → dsl_deleg.c
       dsl_deleg_set / dsl_deleg_unset (dsl_deleg.c:274)
         → dsl_deleg_set_sync / dsl_deleg_unset_sync (sync-task)
            → store in the dataset's dd_acl_zapobj (a ZAP object)
    → dsl_deleg_get (dsl_deleg.c:306) — read the delegation entries
    → dsl_deleg_access (dsl_deleg.c:385+) — permission check at runtime
Rust targets:
  oxidefs-zfs::dsl::deleg::{set, unset, get}   # new module (dsl/deleg.rs)
  oxidefs-user::ioctl::allow / unallow         # CLI plumbing
Dependencies:
  K4 base. The delegation records are stored in the dataset's block 0
  (MVP: header extras, same pattern as userholds). The sync-task
  machinery (`DslPool::sync_task`) is already in place.
Implementation notes:
  - A delegation entry is: `{principal (user/group/name), permissions
    (snapshot|mount|share|userquota|allow|userprop), inherit (bool)}`.
    C stores these in a ZAP object (`dd_acl_zapobj`); the MVP stores
    them in the dataset's block-0 extras (same as `userholds`).
  - `allow` (dsl_deleg_set): parse the ACL string
    (e.g. `local=rx` → principal="local", perm="rx"), validate each
    permission against the dataset's type (snapshots can't have
    `mount`/`share`), insert into the delegation map.
  - `unallow` (dsl_deleg_unset): remove matching entries.
  - `zfs allow` output: `DATASET  PRINCIPAL  PERMS  INHERIT`.
  - The `dsl_deleg_access` runtime check (dsl_deleg.c:385) is only needed
    if OxideFS enforces delegation at the VFS layer; for the MVP, the
    delegation records are stored and displayed but not enforced (the
    VFS layer does not check ACLs — a documented deviation).
  - Error parity: EPERM (no `allow` permission on the parent),
    EINVAL (invalid principal or permission string).
```

**Pool upgrade (§5.19)**
```
C path:
  zfs_do_upgrade (cmd/zfs/zfs_main.c:2734) → zpool_upgrade (libzfs_pool.c)
    → ZFS_IOC_POOL_UPGRADE (0x5a09) → zfs_ioctl.c:1830
    → zfeature.c: set the pool's feature flags (spa_feature_table)
    → dmu_objset.c: upgrade the objset (grow objset_phys_t if needed)
Rust targets:
  oxidefs-zfs::dsl::pool::upgrade            # set feature flags in the pool
  oxidefs-user::pool::upgrade                # CLI plumbing (ZFS_IOC_POOL_UPGRADE)
Dependencies:
  K3 (pool core). The pool's superblock and feature table must be
  read/writable. The MVP pool already stores the feature flags in the
  superblock (K3).
Implementation notes:
  - `zfs upgrade tank`: set the pool's `spa_feature` bitflags to the
    target version (C: `zfeature_upgrade_pool` at zfeature.c). In the
    MVP, this means setting the `DmuSuperblock::feature` field to the
    requested feature set and re-writing the superblock.
  - `zfs upgrade -v` (list available versions): enumerate the known
    feature names and their status (enabled / not enabled). C reads
    `spa_feature_table` from the superblock and compares against the
    kernel's compiled-in feature table.
  - The upgrade is largely a no-op in the MVP (the on-disk format is
    fixed), but the CLI must accept the command and report success
    (or ENOSUP for feature names not in the MVP table) to satisfy
    CLI parity.
```

**Share / unshare (§5.20)**
```
C path:
  zfs_do_share (cmd/zfs/zfs_main.c:7674) → zfs_share_nfs / zfs_share_smb
    (lib/libzfs/libzfs_share_nfs.c / libzfs_share.c)
    → set `sharenfs` / `sharesmb` props → invoke OS-level share management
       (NFS: `exportfs -a` or `mountd`; SMB: `smbd` / `samba`)
  zfs_do_unshare (:8106) → reverse
Rust targets:
  oxidefs-user::share::{share, unshare}      # set sharenfs/sharesmb props +
                                              # invoke OS-level export
  oxidefs-user::ioctl::share                 # CLI plumbing (ZFS_IOC_SHARE 0x5a2a)
Dependencies:
  K4 base (property set). NFS/SMB share management is OS-level
  (e.g. `exportfs` on Linux); the OxideFS side only sets the
  `sharenfs` / `sharesmb` dataset properties and invokes the OS tool.
Implementation notes:
  - `ofs share -n tank/data`: set `sharenfs=on` on the dataset, then
    invoke the OS-level NFS export (C: `libzfs_share_nfs.c` calls
    `zfs_share_nfs` which uses `rpcbind` + `exportfs`).
  - `ofs unshare -n tank/data`: set `sharenfs=off`, remove the NFS export.
  - The MVP can stub the OS-level share management (set the prop,
    print a message) and document that actual NFS/SMB export is
    delegated to the host OS. The prop set/get is the OxideFS part.
  - Error parity: "cannot share 'NAME': filesystem is not mounted"
    (C checks the mountpoint is not "legacy" before sharing).
```

**Status (2026-10-07): ✅ GREEN (live-C-oracle parity, both backends).**
Implemented as a hand-rolled CLI in `commands/ofs/src/share.rs`
(intercepted before `Cli::parse`, the D08/D09 pattern) mirroring the live
OpenZFS 2.4.4 `zfs_do_share` / `zfs_do_unshare` byte-for-byte
(`cmd/zfs/zfs_main.c` `share_mount` + `unshare_unmount` + `share_mount_one`
+ `sa_protocol_decode`):
- MVP invariant — `sharenfs` and `sharesmb` are both `off` on every dataset
  (the properties the engine does not lower; they are absent from
  `oxidefs-zfs::dsl::prop`), so every dataset is a C **legacy share** (the
default ZFS state). The live oracle confirms: `zfs share <ds>` / `zfs
unshare <ds>` → the op-specific two-line legacy error (rc 1, stderr), and
`zfs share -a [nfs|smb]` / `zfs unshare -a` silently skip them all (C
`share_mount_one` `explicit = B_FALSE`) → rc 0.
- `-a [nfs|smb]` protocol validation is case-sensitive (C
`sa_protocol_decode`); a bad protocol → `share type must be one of: nfs,
smb` + usage (rc 2); the no-arg / too-many-args / invalid-option gates →
usage on stderr, rc 2. Byte-pinned usage texts:
`commands/ofs/src/{share,unshare}_usage.txt`.
- Validated: `cargo test -p ofs --test share` (3 tests, byte-exact
rc/stdout/stderr); parity harness `tests/parity/d11_share_unshare.sh`
(registered as **D11** in `run.sh`, both backends) — **D11 PASS on zfs
and oxide**; full `make parity` green both backends.

**Userspace / groupspace / projectspace — quota queries (§5.21)**
```
C path:
  zfs_do_userspace (cmd/zfs/zfs_main.c:3391) → zfs_userspace_cb (libzfs_iter.c)
    → ZFS_IOC_USERSPACE_ONE (0x5a2d) → zfs_ioc_userspace_one (zfs_ioctl.c:6783)
       → zfs_quota.c zfs_userspace_one (line 262)
         → zfs_userquota_prop_to_obj (zfs_quota.c:138) — resolve the
           userquota ZAP object id from the zfsvfs
         → zap_lookup_int64 — read the per-uid/gid/proj quota from the ZAP
    → ZFS_IOC_USERSPACE_MANY (0x5a2e) → zfs_ioc_userspace_many (zfs_ioctl.c:6816)
       → zfs_quota.c zfs_userspace_many (line 189)
         → zap_cursor_init / zap_cursor_next — enumerate all entries
         → batch of 1000 entries per call (C `batch_limit`)
    → ZFS_IOC_USERSPACE_UPGRADE (0x5a2f) → zfs_ioc_userspace_upgrade
       (zfs_ioctl.c:6856) — enable the userused feature (grow objset_phys_t)
Rust targets:
  oxidefs-zfs::zfsfs::quota::{userspace_one, userspace_many}
  oxidefs-user::ioctl::userspace_one / userspace_many
Dependencies:
  K4 ZPL (mounted dataset). The per-inode uid/gid/projid are stored in
  the znode record (SA — synthetic attributes, `zfs_sa.c` znode fields
  `zp_uid` / `zp_gid` / `zp_projid`). The userquota ZAP object is
  allocated at objset creation time (C: `zfs_userquota_prop_to_obj`
  resolves it from `zfsvfs->z_qsa` — the SA attribute array).
  The MVP must allocate the userquota ZAP object at dataset creation
  (object 101 for userquota, 102 for groupquota, etc. — C uses
  `ZFS_ZAP_SALT` + offset) and store the per-uid/gid/projid values
  there when `zfs set userquota@uid=SIZE` is called.
Implementation notes:
  - `userspace_one(uid)`: look up the uid in the userquota ZAP, return
    the quota + used space. C reads from `zfsvfs->z_qsa` (the SA
    attribute table) to find the ZAP object id.
  - `userspace_many()`: enumerate all entries in the userquota ZAP
    (C: `zap_cursor_init` → `zap_cursor_next` loop, 1000-entry batches).
    Return a sorted list of `{uid, quota, used}`.
  - `used` space: C tracks this via `dsl_dataset_space_delt` + the
    per-inode `zp_uid` / `zp_gid` / `zp_projid` fields in the znode
    record. The MVP must maintain per-uid/gid/projid space counters
    (a ZAP object: uid → bytes). On file create/write/delete, update
    the counter. On read, return the counter value.
  - This is the most complex of the K4 additions: it requires the SA
    (synthetic attribute) layer (`zfs_sa.c`, `zfs_quota.c`) to be
    functional, the per-inode uid/gid/projid to be stored in the znode
    record, and the space counters to be maintained on every I/O.
  - Error parity: "invalid user" / "invalid group" for unknown ids;
    "feature not enabled" if the userused feature is not active.
  - **Status (2026-10-11): ✅ MVP introspection (slices 3+4) + enforcement
    (P1.8) + the `ofs set`/`ofs get` quota-property routing (slice 5)
    done — `ofs userspace`/`groupspace` set/get + used-per-owner +
    `objused`/`objquota` object counters, with EDQUOT enforcement on the
    mutation path.** The per-owner limits live in a single shared quota
    table object whose id is a new `ZfsHeader.quota_obj` field (header
    240 → 248 B, `quota_obj` at offset 240, `0` = no table) and whose blocks
    are 32-byte `QuotaRecord`s (abi.rs: `user_limit` + `group_limit` +
    `user_objquota` + `group_objquota`, so `userquota@N`/`groupquota@N` and
    `userobjquota@N`/`groupobjquota@N` all coexist at the same owner id
    without clobbering — the collision C avoids by using four separate
    `userquota`/`groupquota`/`userobjquota`/`groupobjquota` ZAP objects).
    `Zfs::set_user_quota`/`set_group_quota` and `Zfs::set_user_objquota`/
    `set_group_objquota` (fs.rs) auto-allocate the table on first set
    (object id = `next_zoid`, durably via the superblock) and
    read-modify-write the owner's `QuotaRecord`, preserving the other
    fields; `Zfs::get_user_quota`/`get_group_quota`/
    `get_user_objquota`/`get_group_objquota` read `0` (C "none") when the
    table/owner is absent. `Zfs::user_used`/`group_used` and (slice 4)
    `Zfs::user_objused`/`group_objused` share one walk of
    `[ZFS_FIRST_ZOID, next_zoid)` that skips `quota_obj` and returns
    `(logical bytes, live-znode count)` over the znodes matching the owner's
    `zn_uid`/`zn_gid` — holes (freed zoids) never count, and the engine
    tracks logical size only, so the bytes sum is not C's `dsl_dir_diduse`
    space-delta counters. `statfs` subtracts the live quota table object
    from `f_files`. The `ofs` CLI (slices 3+4) routes the engine `Zfs` to
    these: `ofs userspace <ds> <uid>` prints C's default column set
    `type name used quota objused objquota` (quota/objquota `0` → `none`,
    sizes and counts via `zfs_nicenum`, C `print_us_node`); `ofs userspace
    <ds> <uid> <size>` sets `userquota@<uid>` (silent on success, C `zfs set
    userquota@<uid>=<size>`); `groupspace` is the gid twin.
    **Slice 5 (quota-property routing, done):** the C `zfs set`/`zfs get`
    quota surface now routes through `ofs set`/`ofs get` —
    `userquota@N`/`groupquota@N`/`userobjquota@N`/`groupobjquota@N`
    (settable) and the `*used@N` counters (read-only), served from the
    dataset's ZPL (C `zfs_valid_proplist` / `zfs_prop_get_userquota`
    semantics). Proven by the zfsfs tests `set_get_user_quota_roundtrip` /
    `set_get_group_quota_roundtrip` /
    `user_and_group_used_sum_owned_file_sizes` /
    `quota_survives_crash_reopen` (durability + no uid/gid collision at
    owner 0), `objquota_set_get_roundtrip_preserves_sibling_fields` /
    `user_and_group_objused_count_live_znodes` (slice 4), and the `ofs` CLI
    tests `size_arg_round_trips_through_parse_size` /
    `quota_column_is_none_when_unset`. **Enforcement (P1.8, done):**
    C's model (zfs_quota.c `zfs_id_overblockquota`, checked before each
    write chunk in `zfs_vnops.c`) is a `used >= quota` test on the owner's
    id, returning EDQUOT; the crossing write is allowed, the next is
    rejected. The MVP enforces it at `Zfs::write` (uid or gid over →
    `Error::QuotaExceeded`, i.e. EDQUOT), `Zfs::truncate` on a size
    *growth* (C skips this — its used counters track allocated blocks and a
    truncate growth allocates none — but the MVP sums logical `zn_size`, so
    an un-gated `ftruncate` would bypass the quota), and `Zfs::setattr` on a
    uid/gid change to an already-over-quota owner (C `zfs_setattr` →
    `zfs_id_overquota` = byte **or** object quota). `create`/`mkdir` are not
    gated and the write loop checks byte quotas only — both matching C,
    whose objquota bites only on ownership/ACL changes (slice 4 added the
    object-quota half of the chown check). Proven by
    `write_rejected_once_user_quota_reached` /
    `write_rejected_once_group_quota_reached` /
    `write_allowed_when_quota_absent_or_cleared` /
    `truncate_growth_rejected_when_owner_over_quota` /
    `setattr_chown_rejected_when_new_owner_over_quota` /
    `setattr_chown_rejected_when_new_owner_over_objquota` /
    `write_and_create_not_gated_by_objquota_c_parity`. Proven at the
    CLI level by the `ofs` integration tests `set_get_quota_roundtrip` /
    `set_quota_gate_wording` / `get_quota_wording` (slice 5). **Dataset
    `quota=` ENOSPC (P1.8, done):** the plain `quota` property is the
    dataset's space budget — `ofs set quota=<size>` writes it to the DSL
    record (the property-of-record surface, `ofs get quota`) *and* mirrors
    it onto the ZPL's objset record (`Zfs::set_dataset_quota` →
    `ObjsetRecord.quota`); `Zfs::write` / `Zfs::truncate` (growth) gate a
    size-growing write on the dataset's used space (the sum of live znodes'
    logical sizes, `Zfs::dataset_used`) — a write that would overshoot the
    budget is refused `Error::NoSpaceLeft` (ENOSPC), distinct from the
    per-owner EDQUOT path above. Proven by
    `set_get_dataset_quota_roundtrip` /
    `dataset_quota_survives_crash_reopen` /
    `write_rejected_when_dataset_quota_would_be_overshot` /
    `write_refused_when_dataset_quota_spans_files` /
    `dataset_quota_clear_readmits_writes` /
    `truncate_growth_refused_when_dataset_quota_would_be_overshot` + the
    `ofs` CLI `set_get_dataset_quota_roundtrip`. What stays: C's
    `projectquota@`/`projectobjquota@` (projectspace) has no MVP counterpart
    (projid itself works; the project family carries C's ENOTSUP/readonly
    wordings on `set` and the `-`/`-` fetch-failure row on `get`). The
    `tests/parity/d10_userquota.sh` port (the exit-99 self-skip) is
    **done (2026-10-11)**: D10 is a real assertion harness, PASS on both
    backends (D01–D11 restored in `tests/parity/run.sh`).
```

**Project — per-inode xattr (§5.22)**
```
C path:
  zfs_do_project (cmd/zfs/zfs_main.c) → zfs_project (libzfs_dataset.c)
    → set / get the `security.zfs.projectid` xattr on a znode
    → zfs_vnops.c zfs_setxattr / zfs_getxattr (the xattr VFS ops)
    → zfs_znode.c: zp_projid field (SA attribute ZPL_PROJID)
Rust targets:
  oxidefs-zfs::zfsfs::znode::set_projid / get_projid
  oxidefs-user::fs::set_project / get_project
Dependencies:
  K4 ZPL (mounted dataset). The znode record must carry the projid
  (C: `zp_projid` in the SA attribute `ZPL_PROJID`, zfs_sa.c:70).
  The VFS xattr path (`zfs_setxattr` / `zfs_getxattr`) must route
  `security.zfs.projectid` to the znode's projid field.
Implementation notes:
  - `zfs project -s tank/data/file 1234`: set the projid on the znode.
    C: `zfs_setxattr(zp, "security.zfs.projectid", "1234")` →
    `zfs_znode.c zfs_setattr` → `zp_projid = 1234` (SA update).
  - `zfs project -g tank/data/file`: get the projid. C: `zfs_getxattr`.
  - The projid is stored in the znode's SA record (C: `ZPL_PROJID`,
    `zpl_attr_t` index **21** — `ZPL_END` is 22 — `include/sys/zfs_sa.h`;
    `SA_ZPL_PROJID(z)` = `z->z_attr_table[ZPL_PROJID]`, `zfs_znode.h:114`).
  - **`z_is_sa` model (C `zfs_sa_upgrade`, zfs_sa.c:306):** a znode that
    carries a dynamic SA attr is upgraded from a legacy `DMU_OT_ZNODE`
    bonus (locked to layout 0) to a **dedicated `DMU_OT_SA`** bonus —
    `dmu_set_bonustype(db, DMU_OT_SA, tx)` + `zp->z_is_sa = B_TRUE`
    (zfs_sa.c:430/436). `sa.c:780` enforces the invariant: ZNODE ⇒ layout
    0, SA ⇒ layout > 1. `sa.c:800` gates `dmu_rm_spill` on `if (hdl->sa_spill)`
    + `!spilling`, so a spill is only dropped when one was previously present
    (a ZNODE bonus can never spill, C `sa.c:705`).
  - **Status (2026-10-10): ✅ SA-layer half done + ✅ slice 1 (zfsfs
    set/get) done.** `SA_ZPL_PROJID` is
    registered as a dynamic SA attr (`sa/abi.rs`) and set/get on a
    `DMU_OT_SA` object is proven by
    `sa_object_carries_projid_alongside_legacy_zpl` (280 B bonus =
    8 hdr + 264 legacy + 8 projid; no spill; layout > 1; all 16 legacy
    attrs intact; projid round-trips). A C-parity `rm_spill` fix landed with
    it: gate on a prior spill, because the dnode spill slot overlaps the
    last 128 B of the bonus union — an unconditional clear clobbers a
    >= 192 B bonus. **Slice 1 (zfsfs surface, done):** zfsfs znodes are
    table records (object 1, block `zoid`) with no dnode bonus — no
    `set_bonustype` API and no `zoid→sa_objid` mapping to upgrade to
    `z_is_sa` — so the per-znode id is a zfsfs-native `ZnodeRecord.zn_projid`
    field (record 120 → 128 B, `zn_projid` at offset 112); `Zfs::set_projid`
    / `Zfs::get_projid` set/get it (`0` = unset, C `ZFS_DEFAULT_PROJID`),
    proven by `set_get_projid_roundtrip` / `set_projid_rejects_directory` /
    `set_get_projid_missing_zoid` / `set_projid_survives_crash_reopen` (durability
    via the record write + superblock, a zero-txtype itx — C has no
    `TX_SETPRID`). Note: C's `sa_add_projid` (sa.c:1581) permits projid on a
    directory (for inheritance); the MVP rejects dirs (`IsADirectory`, the
    `truncate` idiom) — relax if full C parity is wanted. **Slice 2 (D10
    `ofs project` CLI, done):** `ofs project -s <dataset>/<file> <id>` / `ofs
    project -g <dataset>/<file>` routes the engine `Zfs` to
    `Zfs::set_projid`/`get_projid` (silent on set, prints the bare value on
    get; `0` = unset, C `ZFS_DEFAULT_PROJID`). The single `path` splits at
    the LAST slash into dataset + file (`tank/data/file` = dataset
    `tank/data`, file `file`). Proven by the `engine` facade test
    `zpl_project_id_survives_remount` (set > get > remount > get) and the `ofs`
    CLI test `split_dataset_file_splits_at_last_slash`. **Remaining (K4 ZPL /
    mounted-dataset surface, P1.8):** `oxidefs-user::fs::set_project`/`get_project`
    (userspace/groupspace quota counters) and the
    `security.zfs.projectid` xattr routing (FUSE
    `setxattr`/`getxattr`) — the Phase-3 `data.rs` stack, separate from the
    zfsfs engine this slice builds on.
  - Error parity: EPERM (no write permission), ENOATTR (not set).
```

**Rollback (§5.23) — K5-gated**
```
C path:
  zfs_do_rollback (cmd/zfs/zfs_main.c) → zfs_rollback (libzfs_dataset.c)
    → ZFS_IOC_ROLLBACK (0x5a19) → zfs_ioc_rollback (zfs_ioctl.c:5123)
    → dsl_dataset.c dsl_dataset_rollback (line 3325)
       → dsl_dataset_rollback_check (line 3156) — validate target exists,
         check for dependent snapshots/clones
       → dsl_dataset_rollback_sync (line 3284) — destroy all snapshots
         after the target, remap the head's dnode to the target's state
Rust targets:
  oxidefs-zfs::dsl::pool::rollback          # new (K5)
  oxidefs-user::ioctl::rollback             # CLI plumbing (ZFS_IOC_ROLLBACK)
Dependencies:
  **K5** (snapshots must exist to roll back to). The rollback operation
  destroys all snapshots after the target and remaps the head dataset's
  dnode to the target snapshot's object state. This requires the
  snapshot chain (`ds_prev_snap_obj` / `ds_next_snap_obj`), the
  deadlist (to free blocks that become unreachable), and the dnode
  remap machinery (C: `dnode_sync_clone` + `dnode_block_remapped`).
  All of these are K5 work items (60_PLAN_K5.md §2.1–2.3).
Implementation notes:
  - `zfs rollback tank/data@snap1`: destroy all snapshots of
    `tank/data` created after `snap1` (C: `dsl_dataset_rollback_check`
    iterates the `ds_next_snap_obj` chain from `snap1`, destroying each).
    Then remap the head's dnode to `snap1`'s state (C:
    `dsl_dataset_rollback_sync` calls `dsl_dir_remap` +
    `dnode_sync_clone`).
  - `-R` (recursive): also destroy dependent clones (C:
    `dsl_dataset_rollback_check` checks `dd_clones`).
  - Error parity: "cannot rollback: snapshot 'NAME' not found",
    "cannot rollback: dependent clones exist (use -R)",
    "cannot rollback: snapshot has holds (use -f)".
  - This is planned here for completeness; the implementation lands in
    K5 (60_PLAN_K5.md).
```

**Bookmark (§5.24) — K5-gated**
```
C path:
  zfs_do_bookmark (cmd/zfs/zfs_main.c:8305) → zfs_snapshot_create_bookmark
    (libzfs_dataset.c) → ZFS_IOC_BOOKMARK (0x5a43) → zfs_ioctl.c
    → dsl_bookmark.c
       dsl_bookmark_create (dsl_bookmark.c:214)
         → dsl_bookmark_create_check / _sync (sync-task)
            → store the bookmark in the head dataset's ds_bookmarks ZAP
       dsl_bookmark_lookup (dsl_bookmark.c:105)
         → read the bookmark from the ZAP
       dsl_bookmark_destroy (dsl_bookmark.c)
         → remove the bookmark from the ZAP
    → zfs_ioc_get_bookmarks (zfs_ioctl.c:4503) — enumerate
    → zfs_ioc_get_bookmark_props (zfs_ioctl.c:4521) — read a single
Rust targets:
  oxidefs-zfs::dsl::bookmark::{create, lookup, destroy, list}  # new (K5)
  oxidefs-user::ioctl::bookmark / get_bookmarks
Dependencies:
  **K5** (the bookmark references a snapshot, which must exist).
  The bookmark record is stored in the head dataset's block 0
  (MVP: header extras, same pattern as userholds) or in a dedicated
  ZAP (C: `ds_bookmarks_zapobj`).
Implementation notes:
  - `zfs bookmark tank/data@snap1 tank/data@bm1`: create a bookmark
    `bm1` pointing to the same txg/state as snapshot `snap1`.
    C: `dsl_bookmark_create_check` validates the source snapshot
    exists, then `dsl_bookmark_create_sync` stores
    `{bookmark_name → (objset_id, object, level, blkid)}` in the
    head's bookmarks ZAP.
  - `zfs bookmark tank/data` (list): enumerate all bookmarks.
    C: `zfs_ioc_get_bookmarks` → `dsl_bookmark_get_all`.
  - `zfs destroy tank/data@bm1`: destroy the bookmark (not the
    snapshot). C: `dsl_bookmark_destroy`.
  - Error parity: "cannot create bookmark: snapshot not found",
    "cannot create bookmark: bookmark already exists".
  - This is planned here for completeness; the implementation lands in
    K5 (60_PLAN_K5.md).
```

**Diff (§5.25) — K5-gated**
```
C path:
  zfs_do_diff (cmd/zfs/zfs_main.c:8129) → zfs_diff (libzfs_dataset.c)
    → ZFS_IOC_DIFF (0x5a36) → zfs_ioc_diff (zfs_ioctl.c:7047)
    → dmu_diff.c dmu_diff (line 168)
       → dmu_diff_walk (dmu_diff.c:117) — traverse the DMU object space
         between two snapshots, reporting:
         C (create), M (modify), D (delete), U (unchanged) per object
       → report_dnode (dmu_diff.c:90) — format each record
Rust targets:
  oxidefs-zfs::dmu::diff::diff              # new (K5)
  oxidefs-user::ioctl::diff                 # CLI plumbing (ZFS_IOC_DIFF)
Dependencies:
  **K5** (two snapshots to diff). The diff operation requires:
  - The DMU object traversal API (C: `dmu_diff_walk` uses
    `dmu_object_next` + `dnode_sync` to compare two object spaces).
    The Rust DMU dnode has `allocate` / `sync_block` / `free_all`
    but no object-space comparison API.
  - The birth-txg tracking (C: `bpobj` / `dnode` birth records) to
    determine which objects were created / modified / deleted between
    the two snapshots. This is K5 work item D1 (60_PLAN_K5.md).
Implementation notes:
  - `zfs diff tank/data@snap1 tank/data@snap2`: traverse the DMU
    object space of both snapshots, compare, and report:
    `C  /path/to/newfile` (created)
    `M  /path/to/modifiedfile` (modified)
    `D  /path/to/deletedfile` (deleted)
  - The output is a list of `{action, path}` tuples, sorted by path.
  - This is the most complex of the K5-gated features: it requires a
    full DMU object-space diff engine.
  - This is planned here for completeness; the implementation lands in
    K5 (60_PLAN_K5.md).
```

**Reference anchors (verified):**
- `module/zfs/zfs_ioctl.c:3998` — `zfs_ioc_create`
- `module/zfs/zfs_ioctl.c:2585` — `zfs_ioc_objset_stats`
- `module/zfs/zfs_ioctl.c:4713` — `zfs_ioc_destroy`
- `module/zfs/zfs_ioctl.c:5224` — `zfs_ioc_rename`
- `module/zfs/zfs_ioctl.c:3397` — `zfs_ioc_set_prop`
- `module/zfs/zfs_ioctl.c:3444` — `zfs_ioc_inherit_prop`
- `module/zfs/zfs_ioctl.c:5123` — `zfs_ioc_rollback`
- `module/zfs/zfs_ioctl.c:6716` — `zfs_ioc_promote`
- `module/zfs/zfs_ioctl.c:7047` — `zfs_ioc_diff`
- `module/zfs/zfs_ioctl.c:7087` — `zfs_ioc_hold`
- `module/zfs/zfs_ioctl.c:7161` — `zfs_ioc_release`
- `module/zfs/zfs_ioctl.c:6783` — `zfs_ioc_userspace_one`
- `module/zfs/zfs_ioctl.c:6816` — `zfs_ioc_userspace_many`
- `module/zfs/zfs_ioctl.c:6856` — `zfs_ioc_userspace_upgrade`
- `module/zfs/zfs_ioctl.c:4503` — `zfs_ioc_get_bookmarks`
- `module/zfs/dsl_dir.c` — `dsl_dir_rename`
- `module/zfs/dsl_dataset.c:3103` — `dsl_dataset_rename_snapshot`
- `module/zfs/dsl_dataset.c:3325` — `dsl_dataset_rollback`
- `module/zfs/dsl_dataset.c:3451` — `dsl_dataset_promote_check`
- `module/zfs/dsl_deleg.c:274` — `dsl_deleg_set`
- `module/zfs/dsl_deleg.c:306` — `dsl_deleg_get`
- `module/zfs/dsl_bookmark.c:105` — `dsl_bookmark_lookup`
- `module/zfs/dsl_bookmark.c:214` — `dsl_bookmark_create_check`
- `module/zfs/dmu_diff.c:168` — `dmu_diff`
- `module/zfs/zfs_quota.c:189` — `zfs_userspace_many`
- `module/zfs/zfs_quota.c:262` — `zfs_userspace_one`
- `module/zfs/zfs_quota.c:138` — `zfs_userquota_prop_to_obj`
- `module/zfs/zfs_vnops.c`, `module/zfs/zfs_znode.c`, `module/zfs/zfs_sa.c`,
  `module/zfs/zil.c`, `module/zfs/zfs_fuid.c`
- `lib/libzfs/libzfs_share_nfs.c` — NFS share management
- `cmd/zfs/zfs_main.c:4092` — `zfs_do_rename`
- `cmd/zfs/zfs_main.c:4560` — `zfs_do_set`
- `cmd/zfs/zfs_main.c:2223` — `zfs_do_get`
- `cmd/zfs/zfs_main.c:2519` — `zfs_do_inherit`
- `cmd/zfs/zfs_main.c:6910` — `zfs_do_holds`
- `cmd/zfs/zfs_main.c:6676` — `zfs_do_allow`
- `cmd/zfs/zfs_main.c:2734` — `zfs_do_upgrade`
- `cmd/zfs/zfs_main.c:7674` — `zfs_do_share`
- `cmd/zfs/zfs_main.c:3391` — `zfs_do_userspace`

---

## 2. Checking (green gate)

**Gate — K4 is done when ALL of the following hold:**
1. **D01–D10** (test IDs in `PLAN_integration_test_harness.md`) green on OxideFS:
   - **D01** dataset create: create `tank/data`; nested create; duplicate → same error as zfs.
   - **D02** dataset list: `list -o name,type,used,available,mountpoint,origin` normalized diff.
   - **D03** dataset destroy: destroy; recursive `-R`; EBUSY on hold; space reclaimed.
   - **D04** mount/unmount + I/O: `mount`; write 4 KiB + sparse + rename + rm + mkdir; `umount`; md5 match.
   - **D05** dataset rename: `ofs rename tank/data tank/data2`; `ofs list` shows new name; old name → ENOENT; snapshot rename `ofs rename tank/data@snap1 tank/data@snap2` updates the tag; cross-dataset snap rename → EXDEV.
     **Status (2026-10-13): ✅ DONE — both C `zfs rename` forms** (the
     head rename and the snapshot tag rename, incl. the abbreviated
     target forms and recursive `-r`), pinned against live OpenZFS 2.4.4:
     `tests/parity/d05_rename.sh` **D05 PASS on both backends** (zfs +
     oxide), the snapshot-source section (no-op, missing source, cross-head,
     `#`/empty-tag/multi-`@` validation wordings, non-recursive + recursive
     EEXIST incl. the `a child dataset already has a snapshot with the new
     name` wording, the recursive skip of a descendant lacking the old tag)
     byte-pinned; the C rc-2 `-r`-on-a-head gate asserts the first line
     (usage block follows). DSL `dsl/rename.rs` (`dsl_rename_snapshot` +
     8 unit tests); CLI `commands/ofs/src/rename.rs` (5 e2e tests). The C
     `-p`/`-u` flags remain unexposed (documented gap).
   - **D06** property set/get/inherit: `ofs set tank/data quota=1G`; `ofs get tank/data quota` → `1G local`; `ofs get tank/data recordsize` → `128K default`; `ofs inherit tank/data quota` → value falls to inherited/default; `ofs set tank/data com.sun.test=hello` (user prop); `ofs get -o name,property,value,source -r tank` normalized diff vs `zfs get`.
     **Status (2026-10-10): ✅ DONE (the `get`/`set` surface —
     `46_PLAN_ofs_get_set.md`).** The full C `zfs get` option set
     (`-r -H -p -j --json-int -d -o -t -s`, multiple datasets, the
     comma-list property surface) plus `zfs set`'s gate order and error
     wordings are implemented in `commands/ofs/src/get_set/` and pinned
     byte-for-byte against OpenZFS 2.4.4 by
     `commands/ofs/tests/properties.rs` + `commands/ofs/tests/get_full.rs`
     (14 end-to-end suites: C output, error wordings, rc, validation
     order). The `props` surface is C's — `get <property[,...]>` is the
     FIRST positional (the D06 prose's `get tank/data quota` is shorthand;
     the authoritative order is `get_usage.txt`/C). Documented
     deviations: `-o all` selects the four columns (`received` is C's
     fifth, out of scope — K6 — and rejected like any unknown field);
     `-s none` selects the source-`-` (derived) rows; integer values
     render in the literal form (C's default is a nicenum, e.g. `128K`;
     `-p` is accepted as a no-op); the JSON `inherited` source carries
     `data: "-"`; `bookmark` is accepted but selects nothing.
     **P1.3 (2026-10-13): ✅ `ofs inherit` + the parent/pool inheritance
     chain for `ofs get` DONE** — the C `zfs_do_inherit` gate order
     (readonly → non-inheritable / no-received → received `volsize`/`version`
     → invalid property), the non-recursive type-invalid error (rc1) vs.
     the recursive silent-skip (rc0), the snapshot-head skip, and the `-S`
     set-to-received gate wordings are byte-pinned against live OpenZFS
     2.4.4: `commands/ofs/src/inherit.rs` (CLI, `-r`/`-S`),
     `commands/ofs/tests/inherit.rs` (9 integration tests),
     `get_set/get.rs` (the ds→parent→pool→default chain via `prop_chain` +
     `PropertyRow.origin`, the `inherited from <origin>` render), the
     `tank/data/deep` origin pins in `get_full.rs`, and the shared
     byte-parity inherit pins in `tests/parity/d06_properties.sh` (+
     `assert_first_line` in `tests/parity/lib.sh`). The `-S` received-*value*
     resolution itself is the K6 surface (P1.37, ✅ done).
     **P1.50 (2026-10-13): ✅ user properties DONE — the last open item of
     the full D06 gate**: C `ZPROP_USERPROP` names (`zfs_prop_user`: every
     char is `zprop_valid_char` = `a-z0-9-_.:` and at least one `:`) across
     `ofs set` / `ofs get` / `ofs inherit`, byte-pinned against live OpenZFS
     2.4.4 — a valid user prop round-trips (silent set, source `local`; unset
     is the `-`/`-` row), one set on the pool root reads `inherited from
     <pool>` for a child (C walks the `spa` level) — on a filesystem, a
     volume, and a head's snapshot (the OLD-layout snapshot now chains to its
     head via `dd_parent_obj`), `inherit` clears it per-dataset (not
     type-gated — fs and vol), the `set` gates (`len >= 256` → `property name
     '<prop>' is too long`; no-colon / invalid char → `invalid property
     '<prop>'`, both rc 255), `get` invalid name → rc 2 `bad property list`,
     `inherit` invalid name → rc 2 `invalid property` + usage, and `get all`
     **includes** the chain-visible user props after the registry rows
     (C-probed). One documented divergence: C lists multiple user props in
     per-level ZAP insertion order, the engine in name order. Evidence:
     `dsl/prop.rs` (`user_prop_valid` / `user_prop_too_long` /
     `USERPROP_MAXLEN` = C `ZAP_MAXNAMELEN` 256; `user_prop_resolve` the
     chain walk; `DslProps::user_prop_names`), `dsl/pool.rs` (`snapshot_old`
     sets `dd_parent_obj` = the head's dsobj), `get_set/set.rs` (the
     user-prop branch + too-long gate), `get_set/get.rs` (`parse_prop_list`
     accepts user props), `commands/ofs/src/inherit.rs` (type-gate bypass for
     valid user props), `engine.rs` (`prop_chain` user-prop chain resolution
     + `get_properties` `all` expansion), `commands/ofs/tests/user_props.rs`
     (10 e2e tests), `tests/parity/d06_properties.sh` (`shared_userprop_pins`).
     The `set` command takes a single dataset (C also takes several) — a
     documented `set`-wide divergence, pinned in the e2e suite.
   - **D07** holds list: `ofs hold tank/data@snap1`; `ofs holds tank/data` shows the tag; `ofs holds -r tank/data` shows all snapshot holds; `ofs release` clears it.
   - **D08** allow/unallow: `ofs allow tank/data local=rx`; `ofs get tank/data` shows the delegation entry; `ofs unallow tank/data local=rx` removes it; `zfs allow` / `zfs unallow` on the same pool produce identical entries.
   - **D09** upgrade: `ofs upgrade tank` succeeds; `ofs upgrade -v tank` lists features; `zfs upgrade tank` on the same pool reports the same state.
   - **D10** userspace/groupspace/projectspace: create a file as uid 1000; `ofs userspace tank/data 1000` shows quota + used; `ofs groupspace tank/data 1000` shows group quota; `ofs project -s tank/data/file 42` sets projid; `ofs project -g tank/data/file` → 42. (Gated on K4 ZPL + SA layer; if SA is not yet complete, D10 is marked INVAL and documented.)
     **Status (2026-10-11): ✅ D10 acceptance passes end-to-end —
     projid (slices 1+2) + userspace/groupspace set/get + used-per-owner
     (slice 3) + quota enforcement (P1.8: EDQUOT on write / truncate
     growth / chown) + `objused`/`objquota` object counters (slice 4) +
     the `ofs set`/`ofs get` quota-property family (slice 5 — C
     `zfs_valid_proplist` / `zfs_prop_get_userquota` semantics); the
     dataset `quota=` ENOSPC is **done (P1.8: `Zfs::set_dataset_quota` +
     `Zfs::write`/`truncate` gate on the dataset's used space → ENOSPC)**;
     the project family is out of scope (C's ENOTSUP/readonly wordings on
     `set`, the `-`/`-` row on `get`). The `d10_userquota.sh`
     parity-harness port is **done (2026-10-11)**: D10 is a real PASS on
     both backends (shared byte-parity pins + per-branch verb pins),
     the D01–D11 series is restored in `tests/parity/run.sh`, and the
     stale oxide D03 hold model was fixed while the gate went green.**
     **P2.46 (2026-10-11): the `reservation=` pool-space hold and the two
     `quota` set-gates are done — `quota=0`/`0K` is refused (`use 'none'
     to disable quota/refquota`), a non-zero quota below the used space is
     refused (`size is less than current used or reserved space`),
     `none` bypasses and clears, and an over-available reservation is the
     C ENOSPC (`size is greater than available space`) — pinned on the
     shared D06/D10 parity surface + `quota_props.rs`.**
     **P2.47 (2026-10-11): the `refquota=` / `refreservation=` siblings
     (C `dsl_dataset_set_refquota` / `dsl_dataset_set_refreservation`)
     landed the same way — same set-gate wordings (`refquota=0`/`0K` →
     `use 'none' to disable quota/refquota`; a non-zero `refquota` below
     the used space → `size is less than current used or reserved space`;
     an over-available `refreservation` → C ENOSPC `size is greater than
     available space`, `0` accepted like `reservation`), C-style
     `none`/nicenum render, and **own** records (a `refquota` set leaves
     `quota` untouched and vice versa; both feed `reservations_used()` →
     `space_available()`). `refquota` is record + set-gates only — C's
     `ds_quota` enforcement field has no MVP counterpart (the ZPL budget
     is the `quota` surface; documented divergence) — pinned in D06
     (both backends) + `quota_props.rs`.**
     **P2.48 (2026-10-11): the `available=` reporting surface (C
     `dsl_get_available` / `dsl_dir_space_available`) landed — `zfs
     list AVAIL` / `zfs get available` now reflect the P2.46/P2.47
     holds: the pool slop floor (`spa_get_slop_space` — HALF THE POOL on
     small pools, the C-probed `AVAIL ≈ size/2`), the per-dataset dir
     walk (the `quota`/`dd_quota` cap, pool-adjusted-size-capped at the
     root, the `dd_reserved` headroom), the `refreservation` headroom
     over the referenced space, and the `refquota` cap; a
     `reservation`/`refreservation` set rolls up into the parent's
     `used` (C `dsl_dir_diduse_space_impl` — `DD_USED_CHILD_RSRV` /
     `DD_USED_REFRSRV`, the C `ZFS_DEBUG` breakdown-sum invariant kept)
     while the child's own `available` is unchanged (the headroom
     exactly offsets the rollup). The write gate `space_available()`
     stays the **separate** untouched surface (C `reservations_used` vs
     `dsl_get_available`), and `zfsfs::statfs` stays raw (no dataset
     context at that layer — documented divergence); the parent lookup
     is layout-agnostic (`Pool::parent_dataset_of` — the legacy
     `dd_parent_obj` is the parent's *dataset* object, the C-importable
     layout the parent's *dir* object). Pinned by the pool.rs unit
     tests (`slop_floors_at_half_the_pool_on_small_pools`,
     `reservation_rollup_raises_parent_used_and_caps_available`,
     `refreservation_rollup_and_headroom`, `refquota_caps_available`,
     `quota_caps_the_dir_walk`, `reservation_rollup_survives_a_reopen`,
     …) + `quota_props.rs` `set_reservation_rolls_up_into_parent_used`
     + the D06 shared `available` pins (relational raw values — the pool
     geometry differs across backends) + the `get_full` table pins.**
     The SA prerequisite has
     landed:
     `oxidefs-zfs::sa` registers `SA_ZPL_PROJID` as a dynamic SA attr and
     carries it on a dedicated `DMU_OT_SA` object (C `z_is_sa`/`zfs_sa_upgrade`
     model) — proven by
     `sa_object_carries_projid_alongside_legacy_zpl` (and a C-parity `rm_spill`
     gate fix that came with it). The zfsfs znode surface has landed too:
     `Zfs::set_projid`/`get_projid` read/write the zfsfs-native
     `ZnodeRecord.zn_projid` field (record 120 → 128 B), and **slice 2**
     exposes it as the `ofs project -s/-g` CLI (routes the engine `Zfs` to
     `Zfs::set_projid`/`get_projid`); the D10 `ofs project -s/-g` acceptance
     test passes end-to-end — proven by the `engine` test
     `zpl_project_id_survives_remount` and the CLI test
     `split_dataset_file_splits_at_last_slash`. **Slice 3 (userspace/
     groupspace, done):** `ofs` now exposes the `userspace`/`groupspace`
     verbs (C `zfs userspace`/`groupspace`, `zfs_main.c:3362`) — `ofs
     userspace <ds> <uid>` prints C's default column set `type name used
     quota objused objquota` (quota/objquota `0` → `none`, sizes and
     counts via `zfs_nicenum`, C `print_us_node`); `ofs userspace
     <ds> <uid> <size>` sets the limit (silent on success, C `zfs set
     userquota@<uid>=<size>`); `groupspace` is the gid twin. **Slice 4
     (object counters, done):** the same verbs print the `objused`/
     `objquota` columns from `Zfs::user_objused`/`group_objused` /
     `get_user_objquota`/`get_group_objquota` (see below). The per-owner
     limits live in ...
     `groupspace` is the gid twin. The per-owner
     limits live in a single shared quota table object (a new
     `ZfsHeader.quota_obj` field, header 240 → 248 B) of 32-byte
     `QuotaRecord`s (`user_limit` + `group_limit` + `user_objquota` +
     `group_objquota` — `userquota@N`/`groupquota@N`/`userobjquota@N`/
     `groupobjquota@N` coexist per owner without clobbering, the collision
     C avoids by using four separate ZAP objects); `Zfs::user_used`/
     `group_used` sum `zn_size` over the owner's znodes (logical bytes —
     the engine tracks no `dsl_dir_diduse` space-delta counters) and
     (slice 4) `Zfs::user_objused`/`group_objused` count the owner's live
     znodes in the same walk, with
     `set_user_objquota`/`set_group_objquota` (0 = clear) +
     `get_user_objquota`/`get_group_objquota` persisting the object quotas
     in the same record. Proven by
     `set_get_user_quota_roundtrip` / `set_get_group_quota_roundtrip` /
     `user_and_group_used_sum_owned_file_sizes` /
     `quota_survives_crash_reopen`, `objquota_set_get_roundtrip_preserves_sibling_fields` /
     `user_and_group_objused_count_live_znodes` (slice 4), and the `ofs`
     tests `size_arg_round_trips_through_parse_size` /
     `quota_column_is_none_when_unset`. **Enforcement (P1.8, done):**
     `Zfs::write` / `Zfs::truncate` (size growth) / `Zfs::setattr` (a
     uid/gid change to an over-quota owner) reject with
     `Error::QuotaExceeded` (EDQUOT — C `zfs_id_overblockquota`
     semantics: `used >= quota` fires on the mutation *after* the quota is
     reached, so the crossing write is allowed; the chown check covers byte
     **or** object quota per C `zfs_id_overquota`, slice 4). Proven by
     `write_rejected_once_user_quota_reached` /
     `write_rejected_once_group_quota_reached` /
     `write_allowed_when_quota_absent_or_cleared` /
     `truncate_growth_rejected_when_owner_over_quota` /
     `setattr_chown_rejected_when_new_owner_over_quota` /
     `setattr_chown_rejected_when_new_owner_over_objquota` /
     `write_and_create_not_gated_by_objquota_c_parity`. **Slice 5
     (quota-property routing, done):** the C `zfs set`/`zfs get` quota
     surface now routes through `ofs set`/`ofs get` — the 12
     `userquota@`/`groupquota@`/`...objquota@`/`...used@` prefixes
     classify in `get_set/quota.rs`, `set` runs C's gate order (open →
     invalid owner → readonly → project ENOTSUP → bad value, all rc 255
     via `cannot set property for '<ds>': <aux>`), `get` resolves the
     rows from the ZPL with source `local` (C's fetch-failure row
     `-`/`-` for an undecodable owner / the project family / a missing
     ZPL), and `0` renders `none` on a settable family but `0B`/`0`
     on the counters (C `zfs_prop_get_userquota`) — proven by the CLI
     tests `set_get_quota_roundtrip` / `set_quota_gate_wording` /
     `get_quota_wording`; the dataset `quota=` ENOSPC is **done (P1.8:
     `Zfs::set_dataset_quota` + `Zfs::write`/`truncate` gate on the
     dataset's used space → ENOSPC)**. What keeps D10 from fully matching
     the C oracle: the project-quota family (no MVP counterpart — C's
     ENOTSUP/readonly wordings and the `-`/`-` row are the documented
     MVP behavior). The parity-harness port is **done (2026-10-11)**:
     `tests/parity/d10_userquota.sh` is now a real assertion harness
     (shared byte-parity pins run identically on both backends +
     per-branch verb pins; the exit-99 self-skip is gone), D10 PASSES
     on both backends, and the D01–D11 series stripped by in-progress
     commit `ad966d2` is restored in `tests/parity/run.sh`; the full
     gate is green, with the stale oxide D03 hold model (pre-K8b
     dataset-tag holds) fixed to the C/K8b snapshot-hold flow while the
     gate was being made green. **P2.46 (2026-10-11) landed the
     `reservation=` pool-space hold and the two `quota` set-gates on the
     same shared surface (both backends; see the D10 acceptance status
     above) — `tests/parity/d06_properties.sh` pins the reservation
     roundtrip and its ENOSPC gate plus the P2.47 `refreservation`
     roundtrip + ENOSPC gate and the `refquota` roundtrip + `0`-refusal
     gate (the `refquota` below-used wording stays in `quota_props.rs` —
     a D06 data write would pollute the shared pool's used space), and
     `tests/parity/d10_userquota.sh` pins the quota-below-used gate.**
2. **Interop (cross-backend mount)** — *split by direction (K8a gates the
   OpenZFS-reads-OxideFS half):*
   - `ofs mount` + file I/O on an **OpenZFS** pool works (OxideFS reads it — K3/K4).
   - `zfs mount` + file I/O on an **OxideFS** pool works (OpenZFS reads it —
     **gated on K8a**, `PLAN_K8.md` §2; `gate3.sh G3_IMPORT=1` must be green).
     **Status (2026-09-27): ✅ GREEN.** `k4_matrix.sh` **62 pass / 0 fail /
     0 INVAL** — both halves: A→B (C→OxideFS) import/status/list/write+cmp/
     no-clobber green; B→A (OpenZFS reads an OxideFS pool) import ONLINE,
     real `zfs` fstype, 4 MiB dd/cmp green on all three shapes. Defect #4
     (the deadlist seed entry — the `invalid BLK_BIRTH 1` wedge of the
     2026-09-27 baseline) is **FIXED + LIVE-VALIDATED** (deadlists seeded
     with mintxg `0`, the C invariant; `42_PLAN_K9.md` §3.9), and the
     dedicated probe `tests/parity/k4probe_defect4.sh` additionally exercised
     `zfs snapshot` + `zfs destroy` (add_key/clone/move_bpobj/merge) cleanly
     on root + child trees. History: the 47/3/3 baseline's 3 `zfs mount`
     FAILs + 3 I/O INVALs pre-dated the ZPL bootstrap landing (Defect #3 —
     the missing ZPL object set — since FIXED + live-validated); the harness
     now accepts C's import auto-mount instead of false-failing on `zfs
     mount`'s rc=1 "already mounted".
     **Fixed 2026-09-27 (earlier blocker):** the 0-seeded `dd_used_bytes`
     dir bonus that underflowed C's signed space delta
     (`dsl_dir_diduse_space_impl` — the `16.0E` used / `0` avail misread); B→A
     create now seeds it + the breakdown to the pool's real used space
     (matching a healthy C pool) — `42_PLAN_K9.md` §3.9 / §4 gate 6.
3. **Acceptance detail (from the operation plans):**
   - create: `ofs create tank/data` works on a pool created by the other backend;
     `zfs list` shows identical row.
   - list: `ofs list -o name,type,used,available,mountpoint,origin` ≡ `zfs list …`
     (normalized) for the same pool.
   - destroy: destroy removes dataset (and snapshots, unless held) identically; `-R`
     recurses; **EBUSY on held snapshot / open clone with identical message**.
   - mount: `echo/cp/mkdir/rm/ls` behave identically (open/write/close semantics,
     sparse files, EIO paths); `umount` clean (no stale state after module reload).

**Success criteria this phase satisfies:**
- **CLI parity** for dataset `create, list, destroy, rename, mount, unmount,
  set, get, inherit, holds, allow, unallow, upgrade, share, unshare,
  userspace, groupspace, projectspace, project`.
  **Status (2026-10-07):** every verb above is green except the D10 quota
  verbs (`userspace` / `groupspace` / `projectspace` / `project`) — the
documented INVAL (the SA-layer projid foundation landed 2026-10-10, but the
quota ZAP + `ofs project` CLI remain). `share` / `unshare`
(§5.20) landed as the last remaining verb — live-C-oracle byte parity, D11
PASS on both backends (see the §1.3 share/unshare status note).
- **On-disk parity** — datasets are readable/writable across backends.
- **K5-gated operations** (rollback, bookmark, diff) are planned and
  specified; their implementation and tests land in K5.

**Risk (this phase):** ZIL omission changes crash-consistency semantics →
port `zil.c` minimally in K4 (it is small); otherwise document that crash
semantics differ.

**See also:** `PLAN_integration_test_harness.md` (D01–D10),
`PLAN_K3.md` (pools it builds on), `PLAN_K8.md` §2 (K8a — gates the
OpenZFS-reads-OxideFS interop half), `PLAN_K5.md` (snapshots/clones —
rollback, bookmark, diff are K5-gated and specified in §5.23–5.25).

