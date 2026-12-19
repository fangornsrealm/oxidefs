# 25.14 — Dataset Encryption

> **Goal:** land the dataset-level encryption feature — the
> `encryption`/`keyformat`/`keylocation` properties, the `zfs key` command
> (the `add`/`set`/`remove`/`unlock`/`lock` surface), key inheritance
> (the `zfs create -x key` / the child-gets-an-independent-key), the per-
> block apply/verify path (the `dnode_setbonus_type` crypt + the
> `arc_hdr_decrypt`/`fill_hdr_crypt`), the `zpool create -O encryption`
> surface, the import/export `-l` (load-keys) surface, and the encrypted
> clone/snapshot/recv. This is the **security-critical** feature the `95_`
> register marks "🆕 … the key feature missing from every plan". The AES
> block-cipher primitives + the HKDF/HMAC key derivation + the key
> wrap/unwrap are **already implemented** (`95_` 🆕: "the AES block-cipher
> primitives are already implemented") + the salt plumbing (P1.15 ✅, the
> keyed-digest substrate) is ✅ — this doc lands the *feature* (the
> properties + the command + the per-block path + the key management).
>
> **Retires (95_ register):** the **🆕 encryption** row (the `95_` §"🔶
> ZFS dataset encryption — the key feature missing from every plan" table,
> the "P2 — it layers on top of the P0/P1 data path … security-critical …
> belongs in the first post-MVP wave" row) + **P3.10** (ARC-level
> encryption — `arc_hdr_decrypt`/`fill_hdr_crypt`; the `95_` P3.10
> "deferred … out of MVP scope … needs ZIO crypt + salt plumbing" note is
> satisfied by Step 4's per-block crypt path). It is promoted to this doc
> by the `25_13` §3.3 resolution (the encryption home).
>
> **Prereq:** 25_02 (raw send/recv — the encrypted-replication substrate,
> the `95_` 🆕 table: "Encrypted clone/snapshot/recv … relies on K6 raw
> send/recv"), 25_03 (the SA/bonus + ACL substrate — the `zn_` bonus
> layout for the crypt attrs), the AES/HKDF primitives (✅, `95_` 🆕),
> the salt plumbing (P1.15 ✅), the DSL property surface (P0.10 ✅).
>
> **Date:** 2026-12-19.
>
> **Note:** this is a **security-critical** feature — the per-block
> apply/verify path is the *data path* (every read/write touches it). The
> correctness bars are the AES/HKDF oracle tests (the NIST vectors + the
> C-oracle golden, the `43` T2/T3 substrate) + the encrypted round-trip
> (an encrypted dataset, created by OxideFS, is readable by stock C 2.4.4
> with the key, and **unreadable without the key** — the security
> invariant).

---

## 1. Current status (verified)

- **The AES/HKDF primitives are ✅** — `95_` 🆕: "the AES block-cipher
  primitives (`aes-{128,192,256}-{gcm,ccm}`, HKDF-SHA512/HMAC-SHA512 key
  derivation, key wrap/unwrap) **are already implemented** (`43 T2/T3`; `31
  R1`; `90 §3.7`)". The `12.01` §0.2 (the AES-CCM + AES-192-GCM + the
  HKDF/HMAC + the key wrap/unwrap — all ✅). The keyfile *read path* is
  "not yet supported" (`95_` 🆕: "only the live `keyformat=keyfile` parity
  row is 'gated' … because the keyfile read path is not yet supported").
- **The salt plumbing is ✅** (P1.15, 2026-12-18) — the `cksum_salt`
  (`arc/mod.rs:313`) is loaded from the pool dir ZAP + threaded into the
  ZIO on read/write. The keyed-digest substrate (the skein/edonr/blake3
  salted checksums) is ✅.
- **The dataset-encryption feature is 🆕 absent** — the `95_` 🆕 table:
  the `encryption`/`keyformat`/`keylocation` properties are "🆕 absent"
  (the `encryption` prop is in `dsl/prop.rs:889-891` but "the MVP reports
  the default `off`, source `default`" — the prop *exists* as a default-
  `off` surface, the *feature* is not built), the `zfs key` command is
  "🆕 absent (no `zfs key` command at all)", the per-block apply/verify is
  "deferred (`34 §2, 33 §2`)". The `encryption`/`keyformat`/`keylocation`
  property *wiring* is the gap.
- **The C surface** (`zfs-2.4.4/`):
  - **key management:** `lib/libzfs/libzfs_crypto.c` (the `zfs_key_*`
    surface: `zfs_key_add`/`zfs_key_set`/`zfs_key_remove`/
    `zfs_key_unlock`/`zfs_key_lock`, the `zfs_keystore_*`, the key
    format/location surface).
  - **per-block crypt:** `module/zfs/dsl_crypt.c` (the `dsl_crypt_*` —
    the per-block crypt apply/verify, the `zfs_crypt_key_t`, the key
    inheritance), `module/zfs/zio.c` (the `zio_crypt`/`zio_decrypt` —
    the ZIO-path crypt transform), `module/zfs/dnode.c` + `dbuf.c` (the
    `dnode_setbonus_type` crypt + the `dbuf_read_verify_dnode_crypt`),
    `module/zfs/arc.c` (the `arc_hdr_decrypt`/`fill_hdr_crypt` — the ARC-
    level crypt).
  - **encrypted send/recv:** `module/zfs/dmu_send.c` + `dmu_recv.c` (the
    `zio_crypt` in the send/recv path — the encrypted-replication), the
    `lib/libzfs/libzfs_sendrecv.c` (the `zfs_key` in the send/recv).
  - **`zpool create -O encryption`:** `lib/libzfs/libzfs_dataset.c` (the
    `zfs_create` with the `encryption`/`keyformat`/`keylocation` props).
  - **import/export `-l`:** `lib/libzfs/libzfs_pool.c` (the `zpool
    import -l`/`export -l`/`split -l` — the load-keys surface).

> **The security invariant:** an encrypted dataset, created by OxideFS,
> is **readable by stock C 2.4.4 with the key** (the per-block crypt
> apply/verify is C-parity) + **unreadable without the key** (the
> `dbuf_read_verify_dnode_crypt` refuses — the data is not recoverable).
> The AES/HKDF oracle tests (the NIST vectors + the C-oracle golden, the
> `43` T2/T3 substrate) pin the primitives; the encrypted round-trip pins
> the feature.

---

## 2. OpenZFS reference (verified against `zfs-2.4.4/`)

| Concern | C source |
|---------|----------|
| key management (`zfs key`) | `lib/libzfs/libzfs_crypto.c` — `zfs_key_add`/`zfs_key_set`/`zfs_key_remove`/`zfs_key_unlock`/`zfs_key_lock`, the `zfs_keystore_*`, the `zfs_key_format`/`zfs_key_location` surface |
| per-block crypt apply/verify | `module/zfs/dsl_crypt.c` (the `dsl_crypt_*` — the per-block crypt, the `zfs_crypt_key_t`, the key inheritance), `module/zfs/zio.c` (the `zio_crypt`/`zio_decrypt` — the ZIO-path crypt transform) |
| dnode/dbuf/ARC crypt | `module/zfs/dnode.c` + `dbuf.c` (the `dnode_setbonus_type` crypt + the `dbuf_read_verify_dnode_crypt`), `module/zfs/arc.c` (the `arc_hdr_decrypt`/`fill_hdr_crypt`) |
| encrypted send/recv | `module/zfs/dmu_send.c` + `dmu_recv.c` (the `zio_crypt` in the send/recv), `lib/libzfs/libzfs_sendrecv.c` (the `zfs_key` in the send/recv) |
| `zpool create -O encryption` | `lib/libzfs/libzfs_dataset.c` (the `zfs_create` with the `encryption`/`keyformat`/`keylocation` props) |
| import/export `-l` | `lib/libzfs/libzfs_pool.c` (the `zpool import -l`/`export -l`/`split -l` — the load-keys surface) |
| the AES/HKDF primitives (✅) | `43 T2/T3` (the AES-CCM + AES-192-GCM), `31 R1` (the HKDF/HMAC), `90 §3.7` (the key wrap/unwrap) — the `12.01` §0.2 (all ✅) |

---

## 3. Scope

**In scope (the dataset-encryption feature):**

1. **The `encryption`/`keyformat`/`keylocation` properties** — the
   `encryption=on|off|aes-{128,192,256}-{ccm,gcm}` + the
   `keyformat=raw|hex|passphrase|keyfile` + the `keylocation=prompt|
   file:///path|env://VAR` + the `key` (the key state). The `encryption`
   prop is in `dsl/prop.rs:889-891` (the default-`off` surface) — the
   *wiring* is the gap.
2. **The `zfs key` command** — the `add`/`set`/`remove`/`unlock`/`lock`
   surface (the C `zfs_key_*` model). The `zfs get encryption`/`keyformat`/
   `keylocation`/`key` inspect surface.
3. **Key inheritance** — the `zfs create -x key` (the child gets an
   independent key) + the clone/snap key inheritance (the C `dsl_crypt.c`
   key-inheritance model).
4. **The per-block apply/verify path** — the `dnode_setbonus_type` crypt +
   the `dbuf_read_verify_dnode_crypt` (the DMU), the `arc_hdr_decrypt`/
   `fill_hdr_crypt` (the ARC), the `zio_crypt`/`zio_decrypt` (the ZIO-path
   crypt transform). The AES/HKDF primitives (✅) + the salt plumbing
   (P1.15 ✅) are the substrate.
5. **The `zpool create -O encryption` surface** — the `zfs_create` with
   the `encryption`/`keyformat`/`keylocation` props (the `zpool create -O`
   surface).
6. **The import/export `-l` (load-keys) surface** — the `zpool import
   -l`/`export -l`/`split -l` (the load-keys surface, the `95_` 🆕 table:
   "the `-l` flag is missing from the Phase-G import/export gap, P2.28" —
   the P2.28 CLI flags are ✅, the *behavior* (the load-keys) is the gap).
7. **The encrypted clone/snapshot/recv** — the inherited key on
   clone/snap + the `zfs send --raw` + `zfs receive` of encrypted (the
   `95_` 🆕 table: "relies on K6 raw send/recv, P1" — the `25_02` raw
   send/recv is the substrate).
8. **Tests** (see §5).

**Out of scope:**

- The **AES/HKDF primitives** (✅ — the `43 T2/T3` + `31 R1` + `90 §3.7`
  substrate, do not re-plan).
- The **salt plumbing** (P1.15 ✅ — the keyed-digest substrate, do not re-
  plan).
- The **raw send/recv** (25_02's job — the encrypted-replication
  substrate, cross-ref).
- The **ZIL crypt** (the ZIL on an encrypted dataset — the ZIL LWB is on
  the *cleartext* log vdev (the SLOG, 25_04); the ZIL records are
  unencrypted (C parity — the ZIL is a durability surface, not a
  confidentiality surface); document it).
- The **full-disk encryption** (the `luks`/`cryptsetup` surface — a host-
  OS concern; C's `zfs` encryption is dataset-level, not disk-level; the
  dataset-level is the parity).

---

## 4. Steps (in order)

### Step 1 — the `encryption`/`keyformat`/`keylocation` properties

- **What:** the `encryption=on|off|aes-{128,192,256}-{ccm,gcm}` + the
  `keyformat=raw|hex|passphrase|keyfile` + the `keylocation=prompt|
  file:///path|env://VAR` + the `key` (the key state). The `encryption`
  prop is in `dsl/prop.rs:889-891` (the default-`off` surface) — the
  *wiring* (the prop → the per-block crypt gate) is the gap.
- **Where:** `crates/oxidefs-zfs/src/dsl/prop.rs` (the
  `encryption`/`keyformat`/`keylocation`/`key` props — the `:889-891`
  surface extended), `crates/oxidefs-zfs/src/dsl/dataset.rs` (the
  `ds_encryption`/`ds_keyformat`/`ds_keylocation` dataset header fields —
  the C `dsl_crypt.c` dataset-header crypt attrs), `commands/ofs/src/set.rs`
  + `get.rs` (the `ofs set`/`get` `encryption`/`keyformat`/`keylocation`
  surface).
- **Tests:** an `encryption`-prop pin (an `ofs set encryption=on` → the
  prop is set, the `ofs get encryption` shows it); a `keyformat`/
  `keylocation` pin (the `keyformat=passphrase` + `keylocation=prompt`
  props).

### Step 2 — the `zfs key` command

- **What:** the `add`/`set`/`remove`/`unlock`/`lock` surface (the C
  `zfs_key_*` model). The `zfs get encryption`/`keyformat`/`keylocation`/
  `key` inspect surface.
- **Where:** `commands/ofs/src/key.rs` (new — the `ofs key` verb: `add`/
  `set`/`remove`/`unlock`/`lock`), `crates/oxidefs-server/src/engine.rs`
  (the `Pool::key_*` engine verbs), `crates/oxidefs-zfs/src/dsl/dataset.rs`
  (the `ds_key`/`ds_keyformat`/`ds_keylocation` + the `key` state).
- **Tests:** a `zfs key add` pin (an `ofs key add <ds>` → the key is
  added, the `ofs get key` shows `unlocked`); a `zfs key remove` pin (the
  key is removed, the dataset is `locked`); a `zfs key lock`/`unlock` pin
  (the lock/unlock round-trip).

### Step 3 — key inheritance

- **What:** the `zfs create -x key` (the child gets an independent key) +
  the clone/snap key inheritance (the C `dsl_crypt.c` key-inheritance
  model). A child of an encrypted dataset inherits the key (the
  `dsl_crypt.c` key-inheritance); the `zfs create -x key` breaks the
  inheritance (the child gets an independent key).
- **Where:** `crates/oxidefs-zfs/src/dsl/dataset.rs` (the key-inheritance
  — the C `dsl_crypt.c` model), `crates/oxidefs-zfs/src/dsl/pool/` (the
  clone/snap key-inheritance), `commands/ofs/src/create.rs` (the `ofs
  create -x key` surface).
- **Tests:** a key-inheritance pin (a child of an encrypted dataset
  inherits the key — the `ofs get encryption` on the child shows `on`);
  a `-x key` pin (a `ofs create -x key` → the child gets an independent
  key, the `ofs get key` on the child shows a different key).

### Step 4 — the per-block apply/verify path

- **What:** the `dnode_setbonus_type` crypt + the
  `dbuf_read_verify_dnode_crypt` (the DMU), the `arc_hdr_decrypt`/
  `fill_hdr_crypt` (the ARC), the `zio_crypt`/`zio_decrypt` (the ZIO-path
  crypt transform). The AES/HKDF primitives (✅) + the salt plumbing
  (P1.15 ✅) are the substrate. The **security invariant**: an encrypted
  block, written by OxideFS, is **readable by stock C 2.4.4 with the
  key** + **unreadable without the key** (the
  `dbuf_read_verify_dnode_crypt` refuses).
- **Where:** `crates/oxidefs-zfs/src/dmu/` (the `dnode_setbonus_type`
  crypt + the `dbuf_read_verify_dnode_crypt`), `crates/oxidefs-zfs/src/
  arc/mod.rs` (the `arc_hdr_decrypt`/`fill_hdr_crypt`),
  `crates/oxidefs-zfs/src/io/zio.rs` (the `zio_crypt`/`zio_decrypt` —
  the ZIO-path crypt transform), the `43 T2/T3` AES/HKDF primitives (the
  substrate), the `14.15` salt plumbing (P1.15 ✅, the keyed-digest
  substrate).
- **Tests:** the encrypted round-trip (an encrypted dataset → write →
  read → the data is `md5`-identical, the AES/HKDF oracle tests (the NIST
  vectors + the C-oracle golden, the `43 T2/T3` substrate) are green);
  the security-invariant test (an encrypted block → **unreadable without
  the key** — the `dbuf_read_verify_dnode_crypt` refuses, the data is not
  recoverable).

### Step 5 — the `zpool create -O encryption` surface

- **What:** the `zfs_create` with the `encryption`/`keyformat`/
  `keylocation` props (the `zpool create -O` surface). The `zpool create
  -O encryption=on -O keyformat=…` (the `95_` 🆕 table: "Pool create —
  `zpool create -O encryption=on -O keyformat=…` 🆕 absent").
- **Where:** `commands/opool/src/create.rs` (the `opool create -O
  encryption=on` surface — the `23_PLAN` Phase G flags are ✅, the
  *behavior* is the gap), `crates/oxidefs-server/src/spa_engine.rs` (the
  `SpaPool::create` with the `encryption` prop).
- **Tests:** a `zpool create -O encryption` pin (an `opool create -O
  encryption=on` → the pool is encrypted, the `opool get encryption`
  shows `on`).

### Step 6 — the import/export `-l` (load-keys) surface

- **What:** the `zpool import -l`/`export -l`/`split -l` (the load-keys
  surface, the `95_` 🆕 table: "Load on import/export — `zpool import
  -l` / `export -l` / `split -l` 🆕 absent (the `-l` flag is missing from
  the Phase-G import/export gap, P2.28)"). The P2.28 CLI flags are ✅;
  the *behavior* (the load-keys) is the gap.
- **Where:** `commands/opool/src/import.rs`/`export.rs`/`split.rs` (the
  `-l` flag — the `23_PLAN` Phase G flags are ✅, the behavior is the
  gap), `crates/oxidefs-server/src/spa_engine.rs` (the
  `SpaPool::import`/`export`/`split` with the load-keys).
- **Tests:** an `import -l` pin (an `opool import -l` → the keys are
  loaded, the encrypted datasets are readable); an `export -l` pin (an
  `opool export -l` → the keys are unloaded).

### Step 7 — the encrypted clone/snapshot/recv

- **What:** the inherited key on clone/snap + the `zfs send --raw` +
  `zfs receive` of encrypted (the `95_` 🆕 table: "Encrypted clone/
  snapshot/recv — inherited key on clone/snap; `zfs send --raw` + `zfs
  receive` of encrypted 🆕 absent (relies on K6 raw send/recv, P1)").
  The `25_02` raw send/recv is the substrate.
- **Where:** `crates/oxidefs-zfs/src/dsl/pool/` (the clone/snap key-
  inheritance — the Step 3 substrate), `crates/oxidefs-zfs/src/dmu/
  sendrecv/` (the encrypted send/recv — the `zio_crypt` in the send/recv
  path, the `25_02` raw send/recv substrate).
- **Tests:** an encrypted clone/snap pin (a clone/snap of an encrypted
  dataset → the key is inherited, the data is readable); an encrypted
  send/recv pin (an encrypted dataset → `ofs send --raw` → `ofs receive`
  → the data is `md5`-identical, the key is carried).

### Step 8 — no-regression gate

- **What:** the 1482-test `oxidefs-zfs` lib net, the AES/HKDF oracle
  tests (the `43 T2/T3` substrate), the salt plumbing tests (P1.15 ✅),
  the raw send/recv tests (the `25_02` substrate), and the `cargo test
  --workspace` + the `--features no_std` + the `--features zstd` builds
  all stay green. The encryption is *additive* (a new prop + a new command
  + a new per-block path) — the existing paths are unchanged (the
  unencrypted path is the default, the `encryption=off` default).
- **Where:** the full test suite + the `no_std` build gate.

---

## 5. Green gate

- **L4:** the `encryption`-prop pin, the `zfs key` pins (the `add`/
  `remove`/`lock`/`unlock`), the key-inheritance pin, the `-x key` pin,
  the encrypted round-trip, the security-invariant test, the `zpool
  create -O encryption` pin, the `import -l`/`export -l` pins, the
  encrypted clone/snap/recv pins — all green.
- **L1:** an encrypted dataset, created by OxideFS, is **readable by
  stock C 2.4.4 with the key** (the per-block crypt apply/verify is C-
  parity, the `dsl_crypt.c` + `zio.c` + `arc.c` + `dnode.c`/`dbuf.c`
  oracle) + **unreadable without the key** (the
  `dbuf_read_verify_dnode_crypt` refuses) — the O-matrix domain (add the
  encryption row).
- **The security invariant (the headline bar):** the encrypted block is
  **unreadable without the key** (the data is not recoverable) — the
  `dbuf_read_verify_dnode_crypt` refuses + the AES/HKDF oracle tests
  (the NIST vectors + the C-oracle golden) are green.
- **Supervised live-C bar (Wedge discipline):** the **oxide→zfs**
  direction (C imports an OX encrypted dataset + reads it with the key) —
  the safe primary bar, `timeout`-bounded. The **zfs→oxide** direction
  (OX imports a C encrypted dataset) — the HAZARD leg,
  `--dangerous-ox2z` gated.
- **Regression net:** the 1482-test lib net + the AES/HKDF oracle tests +
  the salt plumbing tests + the `no_std` build all stay green (Step 8).
- **Register closure:** the `95_` 🆕 encryption row → `✅ done` (the
  dataset-encryption feature).

---

## 6. Risks & mitigations

| Risk | Mitigation |
|------|-----------|
| the per-block crypt path is the *data path* (every read/write touches it) — a perf regression | the AES/HKDF primitives are ✅ (the `43 T2/T3` substrate — the hardware-accelerated `aes` crate); the per-block crypt is the *transform* (the `zio_crypt`/`zio_decrypt`), the ZIO path (the existing `arc/mod.rs` + `io/zio.rs` substrate); the `25_12` ARC 2Q is the perf substrate (cross-ref). |
| the key-inheritance is a new dataset-header field (a MOS byte delta) | the `ds_encryption`/`ds_keyformat`/`ds_keylocation`/`ds_key` are *new* dataset-header fields (the C `dsl_crypt.c` model), the existing header is unchanged (the `encryption=off` default); the O4/O5 dataset-record bars are the regression net (Step 1/3). |
| the `dbuf_read_verify_dnode_crypt` refuses a *valid* block (a false negative) | the AES/HKDF oracle tests (the NIST vectors + the C-oracle golden, the `43 T2/T3` substrate) pin the primitives; the encrypted round-trip (Step 4) pins the apply/verify; the security-invariant test (Step 4) pins the refusal (a wrong key → the refusal). |
| the keyfile read path is "not yet supported" (`95_` 🆕) | the `keyformat=keyfile` + `keylocation=file:///path` is the surface (Step 1/2); the keyfile *read* (the `file:///path` → the key bytes) is the gap — the C `zfs_key_load` model (the `libzfs_crypto.c`) is the oracle (Step 2). |
| the encrypted send/recv is a new send/recv path (a send/recv regression) | the `25_02` raw send/recv is the substrate (the `zio_crypt` in the send/recv path); the encrypted send/recv test (Step 7) pins it; the existing send/recv tests (K6 ✅) are the regression net. |
| the ZIL on an encrypted dataset (the ZIL records are unencrypted) | C parity (the ZIL is a *durability* surface, not a *confidentiality* surface — the ZIL LWB is on the *cleartext* log vdev, the 25_04 SLOG substrate); document it (the out-of-scope note, §3). |
| the import/export `-l` (load-keys) is a new import/export path (an import regression) | the P2.28 CLI flags are ✅ (the `-l` flag is there); the *behavior* (the load-keys) is the gap (Step 6); the existing import/export tests (K3 ✅) are the regression net. |

---

## 7. Cross-references

- `95_MISSING_FEATURES_PRIORITY.md` — the 🆕 encryption table (the source
  of every row in this doc), P1.15 (the salt plumbing ✅), P2.28 (the
  import/export `-l` flags ✅).
- `43_PLAN_LAYER_01_missing_algorithms.md` — T2/T3 (the AES-CCM + AES-
  192-GCM primitives ✅), the HKDF/HMAC substrate.
- `12.01_PLAN_LAYER_01_zio.md` — §0.2 (the AES/HKDF primitives ✅).
- `14.15_salt_cksum_parity_handoff.md` — the salt plumbing (P1.15 ✅, the
  keyed-digest substrate).
- `25_13_OUT_OF_SCOPE_AND_DIVERGENCES.md` — §3.3 (the encryption home
  resolution, the promotion to this doc).
- **25_02** (send/recv) — the raw send/recv (the encrypted-replication
  substrate, Step 7).
- **25_03** (ZPL surface) — the SA/bonus + ACL substrate (the `zn_` bonus
  layout for the crypt attrs, Step 1).
- **25_04** (pool plane) — the SLOG (the ZIL LWB on the cleartext log
  vdev, the out-of-scope note).
- **25_08** (ZVOL surface) — the zvol + encryption interaction (cross-
  referenced, out of scope).
