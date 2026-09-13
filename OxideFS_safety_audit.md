## User

Check the current code in /ssd/src/rust/zfs/oxidefs/modules/oxidefs-zfs/ struct by struct, comparing it to the c-code it was translated from, and find problems with the stated goals of being safe and thread-safe rust with every raw pointer replaced by Option<Arc<Mutex<>>> and all the implications of such a demand.

## Assistant

I now have a thorough, evidence-backed understanding of the crate. Let me compile the review.

# Review: `oxidefs-zfs` against its stated "safe, thread-safe, every raw pointer → `Option<Arc<Mutex<>>>`" goal

I went through the crate struct by struct (ZIO, ARC, DMU, SPA, vdev, metaslab, ZAP, DDT, txg, and the on-disk ABI mirrors) and compared each against its C origin (`zio_t`, `arc_t`/`arc_buf_hdr_t`, `objset_t`/`dnode_t`/`dmu_buf_impl_t`, `vdev_t`, `metaslab_t`, `ddt_t`, the `zap_*` structs, the `blkptr_t`/`dva_t`/`zio_eck_t` ABIs). Below are the problems I found, grouped from "directly breaks the stated goal" to "correct but worth knowing."

The headline finding: **the code does *not* follow the stated `Option<Arc<Mutex<>>>` rule for self-referential structures.** It instead uses three *different* strategies, several of which contradict "safe Rust" and "thread-safe" in ways that would be invisible in a single-threaded test suite but are real hazards once the crate is actually shared between threads.

---

## 1. The stated goal is not met — and the three strategies it substitutes for are worse

The goal says: *every raw pointer → `Option<Arc<Mutex<…>>>`.* In practice the crate replaces the C self-pointers with one of three things, none of which is that:

| C pointer family | C source | Rust replacement used here | Problem vs. goal |
|---|---|---|---|
| `zio_t` self/parent/child (`io_parent_list`, `io_child_list`, `io_gang_leader`, `io_waiter`) | `include/sys/zio.h` L486-565 | `Arc<Zio>` in `Vec<Arc<Zio>>`, `unsafe impl Send/Sync for Zio` | Correct *idea*, but `Arc` here is a hand-rolled kernel `Arc` (not `Option<…>`, no mutex, no `None` = "no link") and the whole safety of the cycle rests on one `unsafe impl`. See §2. |
| `dmu_buf_impl_t::db_parent` / `db_dnode` (dbuf ↔ dnode ↔ objset DAG) | `include/sys/dbuf.h` L200-320, `include/sys/dnode.h` L278-370 | **Value-owned**: `DmuBuf` *owns* a full `Dnode`, `Objset` *owns* `BTreeMap<u64,Dnode>`, `Zap` *owns* an `Objset` | This is a *transposed* graph — a C tree is cloned into a forest of independent value copies. It is not "pointers → `Arc<Mutex<>>`" at all; it is "pointers → deep copies + `&mut self`". See §3. |
| `vdev_t::vdev_child` / `vdev_parent` / `vdev_spa` / `vdev_top` | `include/sys/vdev_impl.h` L200-460 | flat `Vec<Vdev>` + `Option<NonZeroU64>` ids + `Option<&'a dyn BlockIo>` | Parent/child replaced by integer ids into a *separate* table, and the leaf device is a **borrowed raw trait object** (`&'a dyn BlockIo`) baked into the pool's lifetime. See §4. |
| `ddt_t` (tree + per-class trees + refcounts) | `include/sys/ddt.h`, `module/zfs/ddt.c` | `BTreeMap<DdtKey, DdtEntry>` with `Copy` values | `DdtEntry` is `Copy`; the table has **no lock and no refcount semantics at all** (the C refcount is a pointer to a `zfs_refcount_t` shared with the space map). See §5. |
| `blkptr_t` / `dva_t` / `zio_eck_t` | `include/sys/spa.h` | `#[repr(C)]` `DvaRaw`/`BlkPtrRaw` + `unsafe` `read_unaligned`/`copy_nonoverlapping` | Correct *dual-representation*, and this is the one place the goal is genuinely met. See §6 (it's fine). |

So the "every raw pointer → `Option<Arc<Mutex<>>>`" goal is **not** what this codebase actually does, and the doc-comment in `lib.rs` ("Dual representation … bridged by `from_raw()`/`to_raw()`") only describes the leaf ABI types, not the object graph.

---

## 2. `Zio` — the cycle is real, and it rests on one `unsafe impl` + an opaque raw pointer

This is the *best* of the three strategies, but it does not satisfy the stated rule and it carries genuine risk:

```zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs#L190-211
    children: Mutex<Vec<Arc<Zio>>>,
    parents: Mutex<Vec<Arc<Zio>>>,
    ...
    private: AtomicPtr<u8>,
    ...
unsafe impl Send for Zio {}
unsafe impl Sync for Zio {}
```

Problems:

- **It is `Arc`, not `Option<Arc<Mutex<>>>`.** The "absent link" case is expressed as an *empty `Vec`* (and a `Mutex<Option<…>>` for the single waiter). That's a defensible choice, but it means the goal's `None`-means-detached is not present — you have to *infer* absence from `len()==0`. More importantly, there is **no per-link mutex**; a detached child is simply not in the vec. That's fine, but it's a *different* design than the one the goal describes, and the doc doesn't say so.
- **The cycle is broken only by the soundness of `unsafe impl Send/Sync for Zio`.** `Zio` is `!Send` *and* `!Sync` by default (it contains `AtomicPtr<u8>` and `Mutex<ZioBuf>` etc. — fine — but the self-cycle means `Arc<Zio>` would need the pointee to be `Send+Sync`). The impl is hand-written with a comment "the sole raw pointer is opaque." That is exactly the class of thing the goal said to avoid (`unsafe` confined to a *narrow* `Send`/`Sync` self-impl — the *plan* in `PLAN_LAYER_01_zio.md` rule #2 admits it). So this one is "allowed," but it is **not** what the "every raw pointer → `Option<Arc<Mutex<>>>`" rule asked for.
- **`private: AtomicPtr<u8>` + `done: Mutex<Option<ZioDoneFn>>`** — `ZioDoneFn = fn(&Zio, *mut u8)`. This is a *raw, opaque* pointer handed to a callback, and `complete()` calls it:

  ```zfs/oxidefs/crates/oxidefs-zfs/src/io/zio.rs#L1053-1070
  pub fn complete(&self, error: ZioError) {
      if self.done_flag.swap(true, AtomicOrdering::SeqCst) { return; }
      *self.error.lock() = error;
      let cb = *self.done.lock();
      if let Some(cb) = cb {
          cb(self, self.private.load(AtomicOrdering::SeqCst));
      }
      ...
  }
  ```
  This is a *callback re-entrancy* hazard: `cb(self, …)` is called with `self`'s mutexes all *released*, so the callback may freely mutate this very `Zio`, or take the *same* locks, from another thread while `complete` is mid-flight (the `done_flag` is already set, so re-entry is blocked, but the *other* fields — `data`, `bp`, `cksum` — are not). Under the stated goal this would be a boxed, owned, `Send` closure stored behind a `Mutex`, with *no* `*mut u8` in the type at all. Right now the whole thread-safety of the done-callback path depends on the callback *not* reading `zio.data`/`zio.bp` while `complete` is running, which nothing in the type system enforces.
- **The `done_flag`/`armed`/`outstanding` three-flag state machine is only safe because of a single `AtomicBool` swap + a *convention* about lock order.** `on_child_done` reads `self.children.lock()`, `self.outstanding`, `self.wait_type()`, and then calls `self.complete(…)` which locks `self.error`, `self.done`, `self.waiter`. That is a *documented* order, but it is not *enforced* by the type — the same `Zio` also exposes `remove_child`, `attach_waiter`, `set_bp`, `set_data` as public `&self` methods that can be called from any thread at any time. A `remove_child` racing `on_child_done` is the exact "mirror retry/repair" case the comment describes, and the safety there rests on `is_complete()` being checked *after* the child-removal, which is *not* atomic across the two statements.

This is the most defensible of the three strategies, but it is a `unsafe impl` + opaque-pointer + hand-rolled state machine, not the `Option<Arc<Mutex<>>>` the goal asked for.

---

## 3. DMU — the graph is *transposed into value ownership*, which is the biggest correctness problem

The C `objset_t → dnode_t → dmu_buf_impl_t` is a **DAG with shared, reference-counted nodes** (`dn_objset` back-pointer, `db_parent`, `db_dnode`, `db_buf`, all `zfs_refcount_t`-guarded). The Rust code instead does:

```zfs/oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs#L59-68
pub struct Objset {
    id: u64,
    sb: DmuSuperblock,
    dnodes: BTreeMap<u64, Dnode>,   // owns every dnode
    holds: AtomicUsize,
}
```
```zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dbuf.rs#L58-66
pub struct DmuBuf {
    dnode: Dnode,                  // OWNS a full Dnode (not a handle!)
    level: u64,
    blkid: u64,
    holds: AtomicUsize,
    dirty_data: Option<Vec<u8>>,
}
```
```zfs/oxidefs/crates/oxidefs-zfs/src/zap/core.rs#L434-444
pub struct Zap {
    os: Objset,                    // OWNS a full Objset (not a handle!)
    obj: u64,
    ...
}
```

Problems, in order of severity:

1. **The `dbuf ↔ dnode` DAG is *flattened into independent value copies*.** In C, one `dnode_t` has *one* in-core `dn_dbuf` tree and every `dmu_buf_impl_t` *points at* it; mutations are shared. Here, `DmuBuf::hold` *moves a clone of the `Dnode`* into the buf, and `DmuBuf::dnode_mut(&mut self) -> &mut Dnode` hands back a *private* copy. Two `DmuBuf`s on the *same* block of the *same* dnode are now *two independent `Dnode` values* with independent `bptree`, `dirty`, `holds`, `tx_holds` atomics. A write through one buf is *invisible* to a read through the other. The only reason this "works" in the current tests is that every test constructs *one* `DmuBuf` per block and never shares a dnode across two bufs. The moment you have the real C use case — a `Zap` holding a `ZapIo` while a `Tx` commits the *same* dnode, or a `ZIL` replay on a dnode that a `ZIL` log is also referencing — this model *silently diverges from C*.

   This is the opposite of the stated goal. The C code *shares* the dnode via a refcounted pointer; the Rust code *clones* it. The goal said: "raw pointer → `Option<Arc<Mutex<…>>>`" — i.e., *share the same node under a lock*. The code instead says "copy the node into each owner and hand out `&mut self`."

2. **`Objset::write` is `&mut self` and *removes* the dnode from the map to avoid a self-referential borrow:**

   ```zfs/oxidefs/crates/oxidefs-zfs/src/dmu/objset.rs#L205-235
   pub fn write(&mut self, objid, blkid, data, txg, arc, executor) -> OxideResult<()> {
       let mut dn = if let Some(dn) = self.dnodes.remove(&objid) {
           dn
       } else {
           self.allocate_dnode(objid, txg)?
       };
       ...
       let dnode_bytes = dn.phys.to_bytes();
       self.dnodes.insert(objid, dn);
       ...
   }
   ```
   This is the classic "I can't express shared mutation, so I steal the value out of the map" pattern. It means `Objset` **cannot be shared across threads at all** — `write` needs `&mut self`, and `sb` (the `DmuSuperblock` holding all free-space state) is *also* mutated (`&mut self.sb`), *inside the same call*, *after* the dnode is re-inserted. The C code does this under a *coarse per-objset* lock with per-dnode *refcounts* so the *same* dnode is visible to concurrent readers. The Rust code instead demands a *global* `&mut Objset` for *any* mutation. That is a much stronger serialization than the C code requires, and it is the *anti*-goal of "thread-safe by default."

3. **`Tx` is `&mut self` and also owns its own private copy of the dnode:**

   ```zfs/oxidefs/crates/oxidefs-zfs/src/dmu/tx.rs#L67-81
   pub struct Tx {
       objset: u64,
       dnode: Dnode,           // private copy, moved in at construction
       txg: Txg,
       dirty_data: BTreeMap<u64, Vec<u8>>,
       new_object: bool,
       committed: bool,
       aborted: bool,
   }
   ```
   `Tx::commit(&mut self, sb: &mut DmuSuperblock, …)` — again `&mut self` + `&mut sb`, with the dnode being a *third* independent copy. In C, `dmu_tx_t` holds a *refcount* on the dnode (`txh_dnode`), so the dnode *stays in the objset* and is shared with every concurrent reader. Here, the `Tx` owns a *detached clone*; a concurrent `Objset::read` of the same object *does not see the staged `dirty_data`* — it goes to the ARC and reads the *old* (pre-transaction) block from disk. The C code has the exact opposite behavior: `dmu_read` *returns the staged write* (the `db_dirty` path) when a transaction is open.

   This is a **semantic divergence from C**, and it is the single most likely place the Rust port will disagree with an OpenZFS pool on a multi-threaded workload: the C code gives *write-coherence* (a reader sees the in-flight write); the Rust code gives *write-invisibility* (a reader sees the last durable value). That is a **behavioral** bug, not just a style one, and it is a direct consequence of choosing "own a copy" over the goal's "share under a lock."

4. **`DmuBuf::read` borrows the private dnode while calling a method that takes `&self`:**
   ```zfs/oxidefs/crates/oxidefs-zfs/src/dmu/dbuf.rs#L151-159
   pub fn read(&self, arc: &ArcCache, txg: Txg, executor: &impl ZioExecutor) -> OxideResult<Vec<u8>> {
       if let Some(data) = &self.dirty_data { return Ok(data.clone()); }
       let bp = self.dnode.bptree.get(self.level, self.blkid).copied().unwrap_or(BlkPtr::ZERO);
       if bp.is_hole() { ... }
       arc.read(self.bookmark(), &bp, txg, executor).map_err(zio_err)
   }
   ```
   `self.bookmark()` calls `&self.dnode` and `arc.read(&bp, …)` is a `&self`-bound call, so this compiles (the borrow of `self.dnode.bptree` ends before the `bookmark()` call re-borrows). It *works* because `Bptree::get` returns a `Copy` `BlkPtr` and `bookmark()` reads only `objset`/`objid`. But it is *fragile*: any future change that makes `bptree` hold a reference, or makes `bookmark` return a borrowed `&Zbookmark` into the dnode, turns this into a borrow-checker error *or* (if someone "fixes" it with an interior-mutability shim) a silent unsoundness. Under the goal's `Arc<Mutex<>>` model, `dnode` would be a shared `Arc<Mutex<Dnode>>` and this would just work.

5. **The "refcount" fields (`holds`, `tx_holds`) on `Dnode`/`Objset`/`DmuBuf` are `AtomicUsize` on *value types*.** Because every owner has its *own* copy, the atomic refcount on one copy is *meaningless with respect to the other copies*. `Dnode::rele` asserts `prev >= 1` on *that* copy's atomic, but a *second* copy of the same dnode (owned by a `DmuBuf`) still holds its *own* refcount at whatever value it has. There is **no shared reference** in the Rust code — the atomic refcount is *per-copy*, which is the exact opposite of `zfs_refcount_t` in C.

---

## 4. SPA — the pool holds *borrowed* devices, not shared device handles

```zfs/oxidefs/crates/oxidefs-zfs/src/spa/mod.rs#L78-99
pub struct Spa<'a> {
    name: String,
    state: SpaState,
    guid: u64,
    vdevs: Vec<Vdev>,
    devices: Vec<Option<&'a dyn BlockIo>>,   // borrowed trait objects
    psizes: Vec<u64>,
    txg: Arc<Mutex<TxgManager>>,
    ...
}
```

Problems:

- **`Spa` is lifetime-bounded to its devices (`Spa<'a>`).** In C, the `spa_t` *owns* the device handles (they are `vdev_t` with `vdev_spa` back-pointers, reference-counted, and live for as long as the pool is open). Here, the *caller* must keep every `&'a dyn BlockIo` alive for the *entire life of the pool*, and the pool *cannot* be moved across threads, *cannot* be stored in a `Box<dyn …>`, *cannot* outlive the borrows it was made from, and *cannot* be shared as `Arc<Spa<…>>`. That is a *much* stronger lifetime coupling than the C model, and it is a direct consequence of not having a shared device handle. Under the goal, the device would be `Arc<dyn BlockIo>` (or `Option<Arc<Mutex<dyn BlockIo>>>`) and `Spa` would be `'static`.
- **The vdev parent/child is `Option<NonZeroU64>` ids into the *separate* `vdevs` `Vec`.** This is the *correct* idiom for a forest you want to traverse by id — *if* the forest is the *single source of truth*. It is, *within* a `Spa`. But the `Vdev` struct is `#[derive(Clone)]`-able and has `pub` fields (`kind`, `state`, `stats: Mutex<VdevStats>`, `dtl: Mutex<Dtl>`), so a `Vdev` can be *copied out* of the table and mutated independently (its `stats`/`dtl` are `Mutex`ed, but its *identity fields* — `guid`, `path`, `top`, `parent`, `children`, `meta_size` — are `pub` and *not* locked). The C `vdev_t` keeps *all* of these under `vdev_lock` / per-field `kmutex_t`s. Here, a `pub` `guid` field on a `Clone`d `Vdev` is a *data race* the moment you copy a `Vdev` and mutate it in two places. The goal's `Mutex`-everything model would catch this; the current model does not.
- **`Vdev` is `#[derive(Clone, Copy, Debug, PartialEq, Eq)]`-adjacent (the `VdevKind` is `Copy`; the `Vdev` itself is `Clone`-via-manual) but it contains `Vec<NonZeroU64>` and `Option<String>`.** The `stats: Mutex<VdevStats>` and `dtl: Mutex<Dtl>` are `Mutex`ed, but *only those two fields*. The `state: VdevState`, `prevstate: VdevState`, `aux: VdevAux`, `open_error: i32`, `ashift: u32`, `top`, `parent`, `children`, `meta_size`, `min_asize`, `metaslab` are *all* unlocked `pub` fields. The C `vdev_t` protects these under `vdev_lock` (state transitions) and per-field locks. Here they are *bare* — a read of `state` racing a `state` write is a *data race* the type system does not prevent. Under the goal, these would be `Mutex<VdevState>` etc. (or at minimum the whole `Vdev` would be behind one `Mutex`).

---

## 5. `TxgManager` — *mixes* raw `&mut self` mutation with shared `Arc<Mutex<…>>`, and the shared handle is *not `Sync`-sound*

This is the clearest "broken" case:

```zfs/oxidefs/crates/oxidefs-zfs/src/txg/mod.rs#L81-97
pub struct TxgManager {
    pool_name: String,
    current_txg: TxgNumber,                 // bare u64
    open_txg: Option<Arc<Mutex<TransactionGroup>>>,
    sync_txg: Option<Arc<Mutex<TransactionGroup>>>,
    wait_txg: Option<Arc<Mutex<TransactionGroup>>>,
}
```

Problems:

- **`current_txg` is a *bare* `u64` mutated by `&mut self`**, but `open_txg`/`sync_txg`/`wait_txg` are `Arc<Mutex<…>>` and are *shared*. `TxgManager` is therefore **not `Sync`** (it has a non-atomic `u64` that is mutated under `&mut self`). It *is* `Send` (all fields are `Send`). So `Arc<TxgManager>` is **not** a thing — you cannot share a `TxgManager` across threads. In C, `txg_t` fields are protected by `txg_lock` and the txg is shared via `spa_t->spa_txg` with a `kmutex_t` (`txg_lock`). Here, the "manager" is *thread-confined* by its own non-atomic field, which means the `Arc<Mutex<TxgManager>>` in `Spa` (L96-100, `pub txg: Arc<Mutex<TxgManager>>`) **locks the *whole manager* on every `open()` / `begin_sync()` / `complete_sync()`**, even though the *only* shared state you actually need to coordinate is the *rotation* `wait → sync → open`. The per-txg `Arc<Mutex<TransactionGroup>>` handles (the thing you *want* to share with a sync-thread) are *inside* a `Mutex<TxgManager>`, so a thread that has *already* taken an `Arc<Mutex<TransactionGroup>>` (say, from `begin_sync`) must *re-acquire* the manager lock to do *anything* with it, and meanwhile a concurrent `open()` is blocked. This is a *lock-ordering* / *livelock* hazard that the C code avoids by having the txg objects *shared by pointer* and the manager *only* responsible for the rotation, under a single lock that is *never held while the txg is running*.
- **`TransactionGroup::sync_callbacks: Vec<fn()>` is a `Vec` of *raw function pointers*, *not* `Send`-checked at the point they are *stored*, and `run_sync_callbacks(&self)` calls them while *holding no lock on the manager***. `fn()` is `Copy`+`Send`, so `Vec<fn()>` is `Send` — but a `fn()` in a *shared, `Sync`-context* is only safe if it does not *itself* require `&mut` state. The goal's `Option<Arc<Mutex<…>>>` model would store *closures* behind the `Mutex` and *would* require the closure to be `Fn + Send + 'static`. Here, `fn()` is *stateless*, which is a *restriction* (you cannot capture anything), and the *absence* of a `Send` bound on the *store* path means a future change to `Arc<dyn Fn()>` (which is the *obvious* next step) would silently become `!Send` and break the `Arc<Mutex<TxgManager>>` in `Spa`. The current code is *accidentally* safe because `fn()` is `Send`; it is not *structurally* safe.
- **`open(&mut self) -> Arc<Mutex<TransactionGroup>>` returns a handle that outlives the `&mut self` borrow**, which is fine in Rust *if* the manager is not `Sync`. But the *caller* (`Spa`) then stores that handle in `Arc<Mutex<TxgManager>>` and hands it to *other* threads. The *moment* you do `let txg = mgr.open()` and then `std::thread::spawn(move || txg.lock().add_sync_callback(…))`, you have moved the `Arc<Mutex<TransactionGroup>>` across a thread boundary — which is fine — but the *manager itself* is still behind `&mut self` on the spawning thread, and any concurrent `begin_sync()` on *that same* manager is a *data race* on `current_txg` (a bare `u64`). The C code never has this problem because the rotation is under `txg_lock` and the per-txg state is under `txg->txg_lock`.

---

## 6. The on-disk ABI mirrors are *fine* — but they are *not* the goal

The `blkptr_t`/`dva_t`/`zio_eck_t`/`dnode_phys_t`/`objset_phys_t`/`mzap_*`/`zap_*`/`Chunk` types are the **one** part of the crate that actually satisfies "byte-for-byte parity" and "dual representation":

- `Dva`/`DvaRaw`, `BlkPtr`/`BlkPtrRaw` — `#[repr(C)]`, `Copy`, `from_raw`/`to_raw`, golden-offset tests. ✅
- `DnodePhys`, `ObjsetPhys`, `ZilHeader` — `#[repr(C)]`, `to_bytes`/`from_bytes` with `unsafe { read_unaligned }`. ✅
- `ZapHeader`, `MzapHeader`, `MzapEntPhys`, `ZapLeafHeader`, `Chunk` — same. ✅

The `unsafe` here is *justified* (it is the `no_std` boundary for `#[repr(C)]` reads/writes and is `unsafe_op_in_unsafe_fn`-linted at the crate root, `#![deny(unsafe_op_in_unsafe_fn)]`). This is the "narrow `unsafe`" the goal *allows*.

**But**: the `Chunk` *union* (`zap/abi.rs` L496-508) is the one place the `unsafe` goes *beyond* the ABI boundary:

```zfs/oxidefs/crates/oxidefs-zfs/src/zap/abi.rs#L496-598
#[derive(Clone, Copy)]
#[repr(C)]
pub union Chunk {
    pub entry: ChunkEntry,
    pub array: ChunkArray,
    pub free: ChunkFree,
}
impl Chunk {
    pub fn ty(&self) -> u8 { unsafe { self.entry.le_type } }
    pub fn as_entry(&self) -> ChunkEntry { debug_assert_eq!(self.ty(), ZAP_CHUNK_ENTRY); unsafe { self.entry } }
    ...
    pub fn byteswap(&mut self) {
        match self.ty() {
            ZAP_CHUNK_ENTRY => { let mut e = unsafe { self.entry }; ...; unsafe { self.entry = e }; }
            ...
        }
    }
}
```

Problems:

- **`ty()` reads `self.entry.le_type` regardless of which variant is active.** This is *only* safe because all three variants have the discriminant in *byte 0* (`le_type`/`la_type`/`lf_type`). That is a *coincidence of the C layout*, and it is *not* enforced by the type. A future refactor that reorders the fields of `ChunkEntry` (say, to add a `u16` field before the discriminant) **silently breaks `ty()`** — it will read the wrong byte and dispatch on the wrong variant, and *no* test will catch it because the existing tests only round-trip the *current* layout. The goal's model would express this as a `repr(C)` *enum* or a `#[repr(u8)]` discriminant field, not a union you `unsafe` into.
- **`byteswap` does `unsafe { self.entry = e }` after `match self.ty()`** — the *active-variant* invariant is *the caller's* responsibility (`debug_assert_eq!` is *stripped in release*). In a `no_std` release build, a `Chunk` that is *not* a `ZAP_CHUNK_ENTRY` but is *byte-swapped as one* is *undefined behavior* (you are writing through a union variant that is not active, which is *not* UB for a POD `#[repr(C)]` union — the bytes are the bytes — but the *semantics* are wrong: you swap the `le_next`/`la_next`/`lf_next` fields of a *free* chunk as if it were an *entry*, which corrupts the free-list chain). The C code has the *same* structure (`zap_leaf_chunk_t` union + `zap_leaf_byteswap`), so this is a *faithful* port — but it is a *faithful* port of a *C* invariant, not a *Rust* one. Under the goal, this would be a `#[derive]`-based tagged struct or a `match` over a `repr(u8)` discriminant, and the invariant would be *checked by the compiler*.
- **The `Debug` impl reads `self.entry.le_type` unconditionally** (`zap/abi.rs` L500-508) — the *same* coincidence-of-layout issue, now in the *type-system-adjacent* code (`Debug`).

---

## 7. `ZioBuf` / `abd_t` — multi-segment buffer is *correct* but the `Option<Arc<Mutex<>>>` goal is *not met*

`ZioBuf` is the `abd_t` seam: `connect`/`split`/`num_segments`/`is_linear`. It is stored in `Zio` behind a `Mutex<ZioBuf>`, which is *fine*. But the C `abd_t` is a *reference-counted, shared, multi-threaded* structure (`abd_refcount`, `abd_lock`, `abd_node` linked list) that is *shared across many ZIOs* in a gang/mirror. Here, each `Zio` has its *own* `Mutex<ZioBuf>`, and the *gang* code (R8) does *data split/reassembly* by *cloning* the parent's `ZioBuf` into each leg (`Zio::data_buf()` → `ZioBuf::clone()` → `Zio::set_data_buf`). That is *correct* for the *current* gang surface (the parent *owns* the full buffer, the legs *each* get a slice), but it is a *much* stronger ownership model than the C `abd_t` (which *shares* the underlying segments and *refcounts* them). The goal's `Option<Arc<Mutex<>>>` model would *share* the segments; the current model *copies* them. For a *multi-GB* gang I/O, the copy cost is real, and the *absence* of a shared-segment refcount means you cannot express "two legs of a gang share the same 1 MiB segment" without a copy. That is a *performance* and *expressiveness* gap, not a *correctness* one — but it is a direct consequence of not following the stated goal.

---

## 8. `Metaslab` / `RangeList` — *single-threaded by construction*, the *opposite* of the goal

```zfs/oxidefs/crates/oxidefs-zfs/src/metaslab/mod.rs#L32-90
pub struct Metaslab {
    vd: Option<u64>,
    region: u64,
    start: u64,
    size: u64,
    free_ranges: RangeList,          // bare Vec<(u64,u64)>, &mut self
    alloc_this_txg: u64,
    current_txg: Txg,
    weight: u64,
    activation_weight: u64,
}
```

`Metaslab::alloc(&mut self, …)`, `free(&mut self, …)`, `claim(&mut self, …)` — *all* `&mut self`. The C `metaslab_t` is *shared across many vdevs* (a `metaslab_group_t` owns the array, each vdev's `vdev_ms[]` points into it, and the allocation is *per-txg* with a *global* free-space tree under `metaslab->ms_lock`). Here, the metaslab is *value-owned* and *thread-confined* by its `&mut self` API. A `Spa` that wants to allocate space on a *mirror leg* from *two* threads (the exact C use case: `vdev_io_start` on a mirror *fans out* to N legs, each of which allocates on its own `metaslab_t`) must *serialize* the two allocations through a *single* `&mut Metaslab` — which is *possible* (the `Spa` can take a lock), but the *type* does not *require* it, and the *current* `Spa` does *not* have a lock around its metaslabs (they are `Option<u64>` ids, and the actual `Metaslab` value is not even *in* the `Spa` — it is a *comment*, `vd: Option<u64>`: "A `Vdev` is not `Clone` and is owned by the SPA layer's flat vdev table, so the metaslab only records the vdev id it manages space for." — i.e., the metaslab is *not actually wired up*; it is a *standalone* structure with no connection to the `Spa`).

This is a *scope* gap (the on-disk space map is "a documented deferral," per the `lib.rs` docs), not a *bug*, but it is the *direct opposite* of the goal: the goal asks for a *shared, locked* metaslab; the code gives a *value-owned, `&mut self`* metaslab that *isn't even attached to the pool*.

---

## 9. Summary — the stated goal, and what the code actually does

The stated goal was: **"safe + thread-safe Rust, with every raw pointer → `Option<Arc<Mutex<…>>>`."**

| Aspect | Goal | Code does | Verdict |
|---|---|---|---|
| Self/parent/child links (`zio_t`) | `Option<Arc<Mutex<Zio>>>` | `Vec<Arc<Zio>>` + `unsafe impl Send/Sync` + `AtomicPtr<u8>` callback state | **Not met** (close, but `unsafe` + opaque pointer + hand-rolled state machine) |
| Dnode/Dbuf/Objset DAG | `Option<Arc<Mutex<…>>>` (shared, refcounted) | **Value-owned copies**, `&mut self` mutation, per-copy `AtomicUsize` refcounts | **Not met** — and *semantically divergent from C* (write-invisibility vs. C's write-coherence) |
| Vdev tree + devices | `Option<Arc<Mutex<…>>>` (shared device handles) | `Vec<Vdev>` + `Option<NonZeroU64>` ids + `&'a dyn BlockIo` borrows + `pub` unlocked identity fields | **Not met** — pool is *lifetime-bounded*, `Vdev` identity is *not lock-protected* |
| `TxgManager` | `Option<Arc<Mutex<…>>>` (shared txg objects, manager = rotation only) | `Arc<Mutex<TransactionGroup>>` *inside* a *non-`Sync`* manager (bare `u64 current_txg`) + `Vec<fn()>` callbacks | **Not met** — manager is *thread-confined*, shared handles are *nested* under the manager lock, callbacks are *stateless `fn()`* (not closures) |
| On-disk ABI (`blkptr_t`, `dnode_phys_t`, `zap_*`) | (not part of the goal — this is the *parity* goal) | `#[repr(C)]` + `from_raw`/`to_raw` + `unsafe` POD reads | ✅ **Met** (the one place the code is actually correct) |
| Metaslab | `Option<Arc<Mutex<…>>>` (shared, per-txg, multi-vdev) | `&mut self` value-owned, *not attached to the pool* | **Not met** (scope deferral, but the *direction* is wrong) |
| `ZioBuf`/`abd_t` | `Option<Arc<Mutex<…>>>` (shared segments) | Per-ZIO `Mutex<ZioBuf>`, *cloned* for gang legs | **Not met** (correct, but *copies* instead of *sharing*) |

The **three biggest, most concrete** problems, in order:

1. **DMU write-invisibility (§3):** a concurrent `Objset::read` does *not* see a `Tx`'s staged `dirty_data` (it reads the last durable value from disk via the ARC). The C code *does* return the staged write. This is a **behavioral divergence from C** and will produce *different* observable results on a multi-threaded workload than an OpenZFS pool.
2. **`TxgManager` is not `Sync` (§5):** the `Arc<Mutex<TxgManager>>` in `Spa` *locks the whole manager* on every rotation, the shared per-txg handles are *nested* under that lock, and `current_txg` is a *bare `u64`* that is a *data race* if two threads call `open()`/`begin_sync()` concurrently. The C code shares the txg objects by pointer and keeps *only* the rotation under a single lock.
3. **`Vdev` identity is not lock-protected (§4):** `guid`, `path`, `top`, `parent`, `children`, `state`, `prevstate`, `aux`, `ashift`, `meta_size`, `min_asize` are all `pub` and *unlocked* on a `Clone`-able `Vdev`. A read of `state` racing a `state` write is a *data race*. The C `vdev_t` protects these under `vdev_lock` / per-field locks.

The **one** thing that is genuinely correct and matches the goal is the **on-disk ABI mirror layer** (`blkptr_t`/`dva_t`/`zio_eck_t`/`dnode_phys_t`/`objset_phys_t`/`zap_*`/`Chunk`) — the `#[repr(C)]` + `from_raw`/`to_raw` + `unsafe` POD-reads are the "narrow `unsafe`" the goal *allows*, and they are `deny(unsafe_op_in_unsafe_fn)`-linted at the crate root. That layer is the *best* of the crate and is the one I would keep as-is.

The *rest* of the crate — the object *graph* (ZIO DAG, DMU DAG, vdev tree, txg, metaslab, abd) — is a *different* design than the one the goal describes. It is *mostly* correct for the *single-threaded* test suite (the 160+2 unit tests pass, the no_std build is clean), but it is **not** the "safe, thread-safe, every-raw-pointer-replaced-by-`Option<Arc<Mutex<…>>>`" design the goal asked for, and it is **semantically divergent from C** in the one place that matters most for a drop-in replacement: the DMU read/write coherence model.
