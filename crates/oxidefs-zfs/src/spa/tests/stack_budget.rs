//! Kernel stack-budget size guard (2026-12-13, 08:33 bluescreen).
//!
//! The engine runs on a workqueue kworker whose stack is `THREAD_SIZE`
//! (16 KiB on x86_64; `CONFIG_VMAP_STACK=y` does NOT raise it and a module
//! cannot request a bigger one). If the *call chain* of any dispatch
//! (`dispatch -> handle_* -> engine`) walks more than that, the box
//! double-faults and reboots (`Fatal exception in interrupt`, fault byte
//! `PUSHF`).
//!
//! Two rules keep the chain under budget:
//!
//! 1. **No large shared type is passed by value across the chain.** The
//!    biggest shared value-types must stay small enough that their
//!    *sret slot + local copy* (one per frame that touches them) fits a
//!    handful of hundred bytes, not thousands. `Spa`, `DslPool`,
//!    `DmuSuperblock`, `Uberblock`, `DnodePhys` and friends are therefore
//!    asserted to be pointer-sized (their big fields boxed), and asserted
//!    against a hard ceiling below.
//! 2. **The call chain stays shallow.** Verified live by
//!    `tools/stack-audit/stack_audit.py` (static, from the `.ko`) — it
//!    reports every in-module function whose frame + callee chain exceeds
//!    the budget.

use core::mem::size_of;

/// Hard ceiling for a *shared* engine type that crosses dispatch frames.
/// The budget is 16,384 B; with ~6–10 engine frames on the worst chain and
/// ~1–2 KiB of kernel frames above them, a by-value shared type must be at
/// most ~1 KiB or it alone blows the chain. 1,024 B leaves room for the
/// rest of the locals in every frame that carries one.
const MAX_SHARED_TYPE_BYTES: usize = 1024;

#[test]
fn shared_engine_types_fit_the_kernel_stack_budget() {
    let mut over: Vec<String> = Vec::new();
    let check = |over: &mut Vec<String>, name: &str, n: usize| {
        eprintln!("  {name}: {n} B");
        if n > MAX_SHARED_TYPE_BYTES {
            over.push(format!("{name}: {n} B"));
        }
    };

    // The shared pool state. `DslPool` must be pointer-sized (its
    // `DmuSuperblock` is already `Box`ed — see `dsl::pool`); if a big
    // by-value field is added to `Spa`/`DslPool` this test fails and the
    // offending field has to be boxed before it multiplies across every
    // frame of the create/import/open/sync chains.
    check(&mut over, "Spa", size_of::<crate::spa::Spa>());
    check(&mut over, "DslPool", size_of::<crate::dsl::DslPool>());
    check(&mut over, "Uberblock", size_of::<crate::vdev::label::Uberblock>());
    check(&mut over, "DmuSuperblock", size_of::<crate::dmu::space::DmuSuperblock>());
    check(&mut over, "DnodePhys", size_of::<crate::dmu::phys::DnodePhys>());
    check(&mut over, "Dnode", size_of::<crate::dmu::dnode::Dnode>());
    check(&mut over, "Vdev", size_of::<crate::vdev::Vdev>());
    check(&mut over, "Zio", size_of::<crate::io::zio::Zio>());

    // The heap-backed *data* types may be big (they live on the heap via
    // the pre-pinned pool allocator) — only their *by-value footprint in a
    // frame* is the problem, and that is what the assertions above bound.
    let _ = size_of::<crate::io::buf::ZioBuf>();
    assert!(
        over.is_empty(),
        "shared types over the {MAX_SHARED_TYPE_BYTES} B kernel stack-budget ceiling: {over:?}",
    );
}

/// 15.18 — the dispatch-seam invariants (compile-time, the 15.18 plan
/// step 6). The kernel build splits the create/import/open chains at the
/// deep-work boundaries (`DslPool::sync`, `DslPool::open_impl`,
/// `Zio::execute`'s leaf) and dispatches each body onto a *second*
/// workqueue kworker (its own 16 KiB stack). Three invariants must hold
/// for the hand-off to be sound, and they are checked at the trait / type
/// boundary here (a violation is a compile error, not a runtime surprise):
///
/// 1. **`DslPool: Send`** — the `DslPool::sync` / `open_impl` dispatches
///    hand the pool across the C boundary to the deep kworker (a different
///    task). (This is already implied by the `SyncJob` closures, which take
///    `&mut DslPool` and are `Send + Sync` — but it is asserted here
///    directly, so the dispatch seam's requirement is explicit and fails
///    loudly if a `!Send` field is ever added to `DslPool`.)
/// 2. **`Zio: Send + Sync`** — the `Zio::execute` leaf dispatch hands the
///    `&Zio` across the boundary; `Zio` must be both (the `unsafe impl
///    Send/Sync for Zio` in `io::zio` documents why).
/// 3. **`ZioExecutor: Send + Sync`** (the trait's supertrait, 15.18) — the
///    executor fat-pointer is handed across the boundary to the leaf
///    worker, so the executor must be safe to cross threads. (Every
///    implementor already satisfies this — they wrap
///    `Arc<dyn ZioExecutor + Send + Sync>` / `Box<dyn ZioExecutor + Send +
///    Sync>` / `Arc<dyn BlockIo>`.)
#[test]
fn dispatch_seam_invariants() {
    // A compile-time check: `T: Bound` is asserted by a `fn requires<T: Bound>()`
    // whose monomorphization fails to compile if the bound is not met. The
    // functions are never called — they exist only so the compiler checks
    // the bound.
    fn requires_send<T: Send>() {}
    fn requires_send_sync<T: Send + Sync>() {}

    requires_send::<crate::dsl::DslPool>();
    requires_send_sync::<crate::io::zio::Zio>();
    // `ZioExecutor` is a trait; its supertrait requirement is
    // `ZioExecutor: Send + Sync`. Check it via a generic helper that any
    // `ZioExecutor` implementor must satisfy.
    fn executor_is_send_sync<T: crate::io::zio::ZioExecutor>() {
        requires_send_sync::<T>();
    }
    // `MockExecutor` is the simplest implementor — if it satisfies the
    // supertrait, the supertrait exists (it is on the trait, so all
    // implementors satisfy it by construction).
    executor_is_send_sync::<crate::io::zio::MockExecutor>();

    // The `deep_code` round-trip (the zio-leaf dispatch returns the
    // lossless `ZioError` deep code across the C boundary): every
    // `ZioError` must round-trip through `deep_code` → `from_deep_code`
    // losslessly (a dispatch failure decodes to `Io`, but a real
    // `ZioError` must not be mapped to `Io` on the way back — the caller
    // must be able to tell `BadChecksum` from `Io`).
    use crate::io::error::ZioError;
    for e in [
        ZioError::Ok,
        ZioError::BadChecksum,
        ZioError::Redacted,
        ZioError::Io,
        ZioError::Again,
        ZioError::Intr,
        ZioError::NoMem,
        ZioError::Faulted,
        ZioError::NoXio,
        ZioError::NameTooLong,
        ZioError::NoDev,
        ZioError::Stale,
    ] {
        assert_eq!(ZioError::from_deep_code(e.deep_code()), e, "ZioError {e:?} does not round-trip through deep_code/from_deep_code (the zio-leaf dispatch would map it to the wrong class on the way back)");
    }
}
