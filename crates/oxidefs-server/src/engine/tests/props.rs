// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests: property set / get / inherit + mountpoint display.

use super::*;
use super::common::*;

/// K4 D06 — property set/get (C `zfs set` / `zfs get`): a stored property
/// set locally persists across a pool reopen, `get` resolves stored
/// (and derived) properties, and `set` refuses derived / unknown /
/// wrong-typed properties with the C gates.
#[test]
pub(super) fn property_set_get_roundtrip() {
    let root = temp_root("eng_k4_props");
    let root = root.path();
    {
        let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
        pool.create_dataset("data", TXG).expect("create data");

        // Set two stored properties (C `zfs set`), one of each kind.
        pool.set_property(
            "tank/data",
            "compression",
            DslPropValue::Str("lz4".into()),
            TXG,
        )
        .expect("set compression");
        pool.set_property("tank/data", "recordsize", DslPropValue::Int(4096), TXG)
            .expect("set recordsize");

        // Derived (read-only) and unknown properties are refused (C
        // `zfs set`), as is a wrong-typed value and a missing dataset.
        assert_eq!(
            pool.set_property("tank/data", "used", DslPropValue::Int(1), TXG)
                .unwrap_err(),
            Error::InvalidArgument,
        );
        assert_eq!(
            pool.set_property("tank/data", "bogus", DslPropValue::Str("x".into()), TXG)
                .unwrap_err(),
            Error::NotFound,
        );
        assert_eq!(
            pool.set_property("tank/data", "compression", DslPropValue::Int(1), TXG)
                .unwrap_err(),
            Error::InvalidArgument,
        );
        assert_eq!(
            pool.set_property(
                "tank/nodst",
                "compression",
                DslPropValue::Str("lz4".into()),
                TXG
            )
            .unwrap_err(),
            Error::DatasetNotFound,
        );
    }
    // Reopen: the stored properties survived, and derived properties
    // resolve (C `zfs get`).
    let pool = Pool::open(root, "tank", TXG).expect("reopen");
    let rows = pool
        .get_properties(
            "tank/data",
            &[
                "compression".to_string(),
                "recordsize".to_string(),
                "type".to_string(),
            ],
        )
        .expect("get props");
    let row = |name: &str| rows.iter().find(|r| r.prop == name).expect("row present");
    assert_eq!(row("compression").value, "lz4");
    assert_eq!(row("compression").source, "local");
    assert_eq!(row("recordsize").value, "4096");
    assert_eq!(row("type").value, "filesystem");
    // A derived property's source is `-` (C `ZPROP_SRC_NONE`).
    assert_eq!(row("type").source, "-");

    // `all` expands to every non-hidden, FS-valid known property in the
    // registry (C-enum) order (C `zfs get all`; the D7 oracle golden
    // is exactly 81 rows on a filesystem — the hidden `origin` /
    // `receive_resume_token` and the VOL/SNAP `volsize` /
    // `volblocksize` are excluded).
    let all = pool
        .get_properties("tank/data", &["all".to_string()])
        .expect("get all");
    let fs_valid = KNOWN_PROPS
        .iter()
        .filter(|d| !d.hidden && (d.types & PROP_TYPE_FS) != 0)
        .count();
    assert_eq!(all.len(), fs_valid);
    assert_eq!(fs_valid, 81, "the D7 golden: 81 rows on a filesystem");
    // The registry order (C `ZFS_PROP_*` enum) is the row order.
    let names: Vec<&str> = all.iter().map(|r| r.prop.as_str()).collect();
    assert_eq!(names[0], "type");
    assert_eq!(names[1], "creation");
    assert!(names.contains(&"referenced"));
    assert!(names.contains(&"usedbysnapshots"));
    assert!(!names.contains(&"origin"), "hidden props are excluded");
    assert!(
        !names.contains(&"volsize"),
        "type-invalid props are excluded"
    );

    // An unknown property in the list is refused, as is a missing
    // dataset (C `zfs get`).
    assert_eq!(
        pool.get_properties("tank/data", &["bogus".to_string()])
            .unwrap_err(),
        Error::NotFound,
    );
    assert_eq!(
        pool.get_properties("tank/nodst", &["compression".to_string()])
            .unwrap_err(),
        Error::DatasetNotFound,
    );
}

/// P1.3 — the parent/pool inheritance chain (C `zfs get` on a child of a
/// local-set parent → `inherited from <ancestor>` / inherited value):
/// a child with no local record resolves the parent's local value with
/// source `inherited` and the parent's name as origin; a further child
/// whose parent itself only inherited still walks to the *first* local-set
/// ancestor (the true origin); `inherit` clears the local value so the
/// child reverts to the inherited one.
#[test]
pub(super) fn property_inheritance_chain_resolves_origin() {
    let root = temp_root("eng_p13_chain");
    let root = root.path();
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
    pool.create_dataset("data", TXG).expect("create data");
    pool.create_dataset("data/deep", TXG)
        .expect("create data/deep");
    pool.set_property(
        "tank/data",
        "compression",
        DslPropValue::Str("lz4".into()),
        TXG,
    )
    .expect("set compression on parent");

    // The parent: local (C source `local`, no origin).
    let parent = pool
        .get_properties("tank/data", &["compression".to_string()])
        .expect("get parent");
    assert_eq!(parent[0].value, "lz4");
    assert_eq!(parent[0].source, "local");
    assert_eq!(parent[0].origin, None);

    // The child: no local record → resolves the parent's local value with
    // source `inherited` and origin `tank/data` (C `INHERITED` →
    // `inherited from tank/data`).
    let child = pool
        .get_properties("tank/data/deep", &["compression".to_string()])
        .expect("get child");
    assert_eq!(child[0].value, "lz4");
    assert_eq!(child[0].source, "inherited");
    assert_eq!(child[0].origin.as_deref(), Some("tank/data"));

    // `inherit` on the child: it had no local record (already inherited),
    // so it is a no-op and still resolves `inherited`.
    pool.inherit_property("tank/data/deep", "compression", false, TXG)
        .expect("inherit (no-op)");
    let still = pool
        .get_properties("tank/data/deep", &["compression".to_string()])
        .expect("get child after inherit");
    assert_eq!(still[0].source, "inherited");

    // A non-inheritable property (e.g. `quota`) never walks past self:
    // a child with no local record resolves `default`, never the
    // parent's (C `!inheritable` breaks the chain at the target level).
    pool.set_property("tank/data", "quota", DslPropValue::Int(1 << 20), TXG)
        .expect("set quota on parent");
    let qchild = pool
        .get_properties("tank/data/deep", &["quota".to_string()])
        .expect("get child quota");
    assert_eq!(qchild[0].source, "default");
    assert_eq!(qchild[0].origin, None);
}

/// User properties (C `zfs set` / `zfs get` on a `com.x:y` colon name):
/// a valid user property is stored `local` and resolves through `get`;
/// an unset one is C's `-`/`-` row; one set on the pool root reads
/// `inherited from <pool>` for a child (C walks the `spa` level); it
/// persists across a reopen; `inherit` drops the local value; and
/// `zfs get all` includes the chain-visible user props after the
/// registry rows (C-probed).
#[test]
pub(super) fn user_prop_set_get_inherit() {
    let root = temp_root("eng_userprops");
    let root = root.path();
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
    pool.create_dataset("data", TXG).expect("create data");

    // Set a valid user property (C `zfs set com.sun:test=hello`).
    pool.set_property(
        "tank/data",
        "com.sun:test",
        DslPropValue::Str("hello".into()),
        TXG,
    )
    .expect("set user prop");
    // A wrong-typed value is refused for a user property (C `must be a
    // string`).
    assert_eq!(
        pool.set_property("tank/data", "com.sun:x", DslPropValue::Int(1), TXG)
            .unwrap_err(),
        Error::InvalidArgument,
    );
    // A no-colon / bad-char name is `invalid property` (C `zfs set`).
    assert_eq!(
        pool.set_property(
            "tank/data",
            "com.sun.test",
            DslPropValue::Str("x".into()),
            TXG
        )
        .unwrap_err(),
        Error::NotFound,
    );

    let got = pool
        .get_properties("tank/data", &["com.sun:test".to_string()])
        .expect("get user prop");
    assert_eq!(got[0].value, "hello");
    assert_eq!(got[0].source, "local");
    assert_eq!(got[0].origin, None);

    // An unset user property is C's `-`/`-` row.
    let unset = pool
        .get_properties("tank/data", &["com.sun:unset".to_string()])
        .expect("get unset user prop");
    assert_eq!(unset[0].value, "-");
    assert_eq!(unset[0].source, "-");

    // A user property set on the pool root resolves `inherited from
    // <pool>` for the child (C walks the `spa` level — C-probed);
    // `inherit` on the root clears it and the child reverts to `-`/`-`.
    pool.set_property("tank", "com.sun:chain", DslPropValue::Str("42".into()), TXG)
        .expect("set user prop on the pool root");
    let inherited = pool
        .get_properties("tank/data", &["com.sun:chain".to_string()])
        .expect("get inherited user prop");
    assert_eq!(inherited[0].value, "42");
    assert_eq!(inherited[0].source, "inherited");
    assert_eq!(inherited[0].origin.as_deref(), Some("tank"));
    pool.inherit_property("tank", "com.sun:chain", false, TXG)
        .expect("inherit clears the pool-root user prop");
    let unchained = pool
        .get_properties("tank/data", &["com.sun:chain".to_string()])
        .expect("get user prop after pool-root inherit");
    assert_eq!(unchained[0].value, "-");
    assert_eq!(unchained[0].source, "-");

    // `zfs get all` includes the chain-visible user properties (C-probed)
    // — appended after the registry rows.
    let all = pool
        .get_properties("tank/data", &["all".to_string()])
        .expect("get all");
    let row = all
        .iter()
        .find(|r| r.prop == "com.sun:test")
        .expect("get all lists the user prop");
    assert_eq!(row.value, "hello");
    assert_eq!(row.source, "local");
    assert_eq!(row.origin, None);
    assert_eq!(all.last().expect("rows").prop, "com.sun:test");

    // `inherit` drops the local user-property value (C `zfs inherit
    // com.sun:test`); the row reverts to `-`/`-`.
    pool.inherit_property("tank/data", "com.sun:test", false, TXG)
        .expect("inherit user prop (no-op rc 0)");
    let cleared = pool
        .get_properties("tank/data", &["com.sun:test".to_string()])
        .expect("get after inherit");
    assert_eq!(cleared[0].value, "-");
    assert_eq!(cleared[0].source, "-");

    // Reopen: a re-set user property persists (no serialization change).
    pool.set_property(
        "tank/data",
        "com.sun:test",
        DslPropValue::Str("again".into()),
        TXG,
    )
    .expect("re-set user prop");
    drop(pool);
    let pool = Pool::open(root, "tank", TXG).expect("reopen");
    let kept = pool
        .get_properties("tank/data", &["com.sun:test".to_string()])
        .expect("get persisted user prop");
    assert_eq!(kept[0].value, "again");
    assert_eq!(kept[0].source, "local");
}

/// A head's snapshot reads the head's user property `inherited from
/// <head>` (C-probed) — the OLD-layout snapshot chains to its head via
/// `dd_parent_obj` (C `dd_parent_obj` = the head's dnode).
#[test]
pub(super) fn snapshot_reads_head_user_prop_inherited() {
    let root = temp_root("eng_snapprops");
    let root = root.path();
    let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
    pool.create_dataset("data", TXG).expect("create data");
    pool.set_property(
        "tank/data",
        "com.sun:test",
        DslPropValue::Str("hello".into()),
        TXG,
    )
    .expect("set user prop");
    pool.snapshot("tank/data", "mysnap", TXG).expect("snapshot");
    let row = pool
        .get_properties("tank/data@mysnap", &["com.sun:test".to_string()])
        .expect("get via snap");
    assert_eq!(row[0].value, "hello");
    assert_eq!(row[0].source, "inherited");
    assert_eq!(row[0].origin.as_deref(), Some("tank/data"));
    // And `zfs get all` on the snapshot lists it, after the registry rows.
    let all = pool
        .get_properties("tank/data@mysnap", &["all".to_string()])
        .expect("get all via snap");
    let user = all
        .iter()
        .find(|r| r.prop == "com.sun:test")
        .expect("get all via snap lists the user prop");
    assert_eq!(user.value, "hello");
    assert_eq!(user.source, "inherited");
    assert_eq!(all.last().expect("rows").prop, "com.sun:test");
}

/// L4 pin — `altroot` (C `zpool create -R <root>`): the engine pool
/// registry round-trips the value (create → open → [`AnyPool::altroot`]),
/// `zfs list`'s MOUNTPOINT expands under it, and a pool without `altroot`
/// renders the default `/pool/…` (the byte-verified path, zero regression).
#[test]
pub(super) fn pool_altroot_roundtrip_and_mountpoint_expansion() {
    let root = temp_root("eng_altroot");
    let root = root.path();

    Pool::create_altroot(root, "tank", VDEV_SIZE, TXG, Some("/oxalt"))
        .expect("engine pool 'tank' with altroot");
    {
        let pool = Pool::open(root, "tank", TXG).expect("open 'tank'");
        assert_eq!(
            pool.altroot.as_deref(),
            Some("/oxalt"),
            "the registry round-trips altroot"
        );
        let rows = dataset_rows(&pool);
        let root_row = rows.iter().find(|r| r.name == "tank").expect("root row");
        assert_eq!(
            root_row.mountpoint, "/oxalt/tank",
            "the root MOUNTPOINT expands under the altroot"
        );
        let any = AnyPool::Engine(pool);
        assert_eq!(
            any.altroot(),
            Some("/oxalt"),
            "AnyPool::altroot sees the registry value"
        );
    }

    // No altroot: the default layout (the byte-verified path).
    Pool::create(root, "plain", VDEV_SIZE, TXG).expect("engine pool 'plain'");
    let any = AnyPool::open(root, "plain").expect("AnyPool 'plain'");
    assert_eq!(any.altroot(), None, "unset altroot is None");
    let rows = any.dataset_rows(false);
    let root_row = rows.iter().find(|r| r.name == "plain").expect("root row");
    assert_eq!(
        root_row.mountpoint, "/plain",
        "unset altroot keeps the default /pool layout"
    );
}

/// D5 — the C `zfs get mountpoint` display formula
/// ([`get_mountpoint`], C `dsl_get_mountpoint`): `default` expands the
/// value against the dataset's full name, `inherited` against the name
/// after its origin, and `local` / `none` / `legacy` render verbatim — a
/// `"/"` value collapsing to the relpath alone, every expansion under
/// the pool's `altroot` (C `spa_altroot`).
#[test]
pub(super) fn get_mountpoint_formula() {
    // `default`: `value + "/" + full_name` (the `"/"` collapsing).
    assert_eq!(
        get_mountpoint("spapool", "/", "default", None, None),
        "/spapool"
    );
    assert_eq!(
        get_mountpoint("spapool/data", "/", "default", None, None),
        "/spapool/data"
    );

    // `local`: the stored value verbatim (C `zfs set mountpoint=/foo`).
    assert_eq!(
        get_mountpoint("spapool/data", "/foo", "local", None, None),
        "/foo"
    );
    // `none` / `legacy` verbatim (C `zfs set mountpoint=none` / `=legacy`).
    assert_eq!(
        get_mountpoint("spapool/data", "none", "local", None, None),
        "none"
    );
    assert_eq!(
        get_mountpoint("spapool/data", "legacy", "local", None, None),
        "legacy"
    );

    // `inherited`: `value + "/" + (name after origin)` — C `zfs get`
    // shows `/bar/data` for a `/bar` set on the pool root and inherited
    // by `spapool/data`.
    assert_eq!(
        get_mountpoint("spapool/data", "/bar", "inherited", Some("spapool"), None),
        "/bar/data"
    );
    // Origin == the dataset's own name: the relpath is empty (verbatim).
    assert_eq!(
        get_mountpoint("spapool", "/baz", "inherited", Some("spapool"), None),
        "/baz"
    );

    // `altroot`: every expansion is prefixed by the altroot (C
    // `zpool create -R /oxalt` → `/oxalt/spapool`, `/oxalt/foo`).
    assert_eq!(
        get_mountpoint("spapool", "/", "default", None, Some("/oxalt")),
        "/oxalt/spapool"
    );
    assert_eq!(
        get_mountpoint("spapool/data", "/", "default", None, Some("/oxalt")),
        "/oxalt/spapool/data"
    );
    assert_eq!(
        get_mountpoint("spapool/data", "/foo", "local", None, Some("/oxalt")),
        "/oxalt/foo"
    );
    assert_eq!(
        get_mountpoint(
            "spapool/data",
            "/bar",
            "inherited",
            Some("spapool"),
            Some("/oxalt")
        ),
        "/oxalt/bar/data"
    );
    // `altroot "/"` collapses to `""` (no double slash).
    assert_eq!(
        get_mountpoint("spapool", "/", "default", None, Some("/")),
        "/spapool"
    );
    // `none` / `legacy` never expand, altroot or not.
    assert_eq!(
        get_mountpoint("spapool/data", "none", "local", None, Some("/oxalt")),
        "none"
    );
}

// -- G-1: the compressing-dataset mutating-verb round-trip --------------

/// G-1 — end-to-end: `set compression=<codec>` → write a file → `Pool::open`
/// reopen → read the file back byte-exact → the mutating verbs (snapshot,
/// clone, destroy) all run on the compressed dataset (the P3.1 gate's
/// allow-half, now covering every implemented codec). C's parity: the
/// benchmark's `snapshot_s1` op on the `compression={zle,lzjb,gzip-*}`
/// cells previously FAILed at this exact point ("cannot snapshot:
/// operation not supported"); it now must PASS.
#[test]
pub(super) fn g1_compression_codecs_allow_mutating_verbs_after_reopen() {
    let payload: Vec<u8> = (0..4096 * 8).map(|i| (i % 251) as u8).collect();
    for name in ["lz4", "zle", "lzjb", "gzip-1", "gzip-6", "zstd"] {
        let root = temp_root(&format!("eng_g1_{name}"));
        let root = root.path();

        // Create + set the compression (C `zfs set compression=<name>`).
        {
            let mut pool = Pool::create(root, "tank", VDEV_SIZE, TXG).expect("create pool");
            pool.create_dataset("data", TXG).expect("create data");
            pool.set_property(
                "tank/data",
                "compression",
                DslPropValue::Str(name.into()),
                TXG,
            )
            .expect("set compression");
        }

        // Write ZPL data under the compression property.
        {
            let mut zfs = zpl_create(root, "tank/data", VDEV_SIZE, TXG).expect("zpl format");
            let f = zfs
                .create(ZFS_ROOT_OBJECT, b"f", TXG, FIXED_NOW, 0, 0, 0o644)
                .expect("create file");
            zfs.write(f, 0, &payload, TXG, FIXED_NOW).expect("write");
            zfs.fsync(f, TXG).expect("fsync");
            zfs.sync(TXG).expect("sync (ZIL-clean)");
        }

        // Reopen (the production open seam evaluates the gate over the
        // stored props) — the read-back must be byte-exact, and every
        // mutating verb must run (the gate's allow-half).
        let mut pool = Pool::open(root, "tank", TXG).expect("reopen");
        {
            let mut zfs = zpl_mount(root, "tank/data", TXG).expect("zpl remount");
            let f = zfs.lookup(ZFS_ROOT_OBJECT, b"f", TXG).expect("lookup file");
            let back = zfs.read(f, 0, payload.len() as u64, TXG).expect("read back");
            assert_eq!(back, payload, "compression={name}: the read-back is byte-exact");
        }
        pool.snapshot("data", "s1", TXG)
            .unwrap_or_else(|e| panic!("compression={name}: the snapshot must run: {e:?}"));
        pool.clone("tank/data@s1", "tank/dataclone", TXG)
            .unwrap_or_else(|e| panic!("compression={name}: the clone must run: {e:?}"));
        pool.destroy_dataset("tank/dataclone", TXG, false, false)
            .unwrap_or_else(|e| panic!("compression={name}: the destroy must run: {e:?}"));
    }
}
