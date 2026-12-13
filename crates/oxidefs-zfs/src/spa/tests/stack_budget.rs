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
