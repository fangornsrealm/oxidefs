// SPDX-License-Identifier: MIT OR Apache-2.0
//! Snapshot / clone data-plane descriptors (K5 I2 — the shared-objset model).
//!
//! A snapshot's and a clone's data objects do **not** live in their own
//! vdev file: they are `sync_clone`d point-in-time copies that live on the
//! **holder** — the origin head's real vdev file (the head's identity
//! objects, the snapshot's SCD objects and the clone's CM objects all share
//! one superblock, one block allocator and one txg slot counter). A small
//! text descriptor file at `<root>/fs/<name>.vdev` records which objects
//! are the dataset's (the `(zoid, data-object)` map), which head file it
//! lives in (the holder), and the COW birth gate (the origin snapshot's
//! `ds_creation_txg`) — so `zpl_mount` of the snapshot / clone name opens
//! the holder with the map wired, and a destroy can release exactly the
//! dataset's objects (birth-gated) and the holder file once unreferenced.
//!
//! The descriptor is deliberately **not** a vdev: a real vdev's block 0 is
//! the DMU superblock (magic `OXDMU412`), so a magic-line prefix probe
//! distinguishes the two without ever loading a 64 MiB file.

use super::*;

/// The descriptor's first line — the magic marker `read_sidecar` probes for
/// (a real vdev's block 0 is the DMU superblock and never matches).
const SIDECAR_MAGIC: &str = "OFS-DATASET-DESCRIPTOR v1";

/// The kind of dataset a descriptor describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SidecarKind {
    /// A snapshot (its objects are the SCD `sync_clone`s of the head's own).
    Snapshot,
    /// A clone (its objects are the CM `sync_clone`s of the snapshot's).
    Clone,
}

/// A dataset descriptor: the kind, the dataset's full name, the holder head
/// its data objects live in, the COW birth gate, and the
/// `(zoid, data-object id)` map.
#[derive(Debug, Clone)]
pub(super) struct Sidecar {
    /// The dataset's kind (snapshot or clone).
    pub kind: SidecarKind,
    /// The dataset's full name (`pool/head@tag` or `pool/target`).
    pub dataset: String,
    /// The holder head's full name (the real vdev file the dataset's data
    /// objects live in).
    pub origin_head: String,
    /// The COW birth gate (the origin snapshot's `ds_creation_txg` — the
    /// holder counter's slot): a block born at or before this is shared.
    pub gate: u64,
    /// The dataset's `(zoid, data-object id)` map.
    pub map: Vec<(u64, u64)>,
}

/// Read the dataset descriptor at `path`, if the file holds one: the first
/// ~48 bytes are probed for [`SIDECAR_MAGIC`] (a real vdev fails the probe
/// and returns `Ok(None)` — a 64 MiB file is never loaded for that), and a
/// matching file is parsed in full.
///
/// # Errors
///
/// - [`Error::Corrupt`] — a descriptor that does not parse;
/// - [`Error::Io`] — a read failure.
pub(super) fn read_sidecar(path: &Path) -> OxideResult<Option<Sidecar>> {
    use std::io::Read as _;
    let mut file = fs::File::open(path).map_err(map_io)?;
    let mut prefix = [0u8; 48];
    let n = file.read(&mut prefix).map_err(map_io)?;
    if !String::from_utf8_lossy(&prefix[..n]).starts_with(SIDECAR_MAGIC) {
        return Ok(None);
    }
    let text = fs::read_to_string(path).map_err(|_| Error::Corrupt)?;
    parse_sidecar(&text)
}

/// Parse a descriptor's text form (the magic line, the `key=value` header
/// lines, and the `zoid obj` map lines). Dataset names contain neither
/// whitespace nor `=`, so the line grammar is unambiguous.
///
/// # Errors
///
/// [`Error::Corrupt`] on any malformed line.
fn parse_sidecar(text: &str) -> OxideResult<Option<Sidecar>> {
    let mut kind = None;
    let mut dataset = String::new();
    let mut origin_head = String::new();
    let mut gate: u64 = 0;
    let mut map: Vec<(u64, u64)> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            if line != SIDECAR_MAGIC {
                return Err(Error::Corrupt);
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key {
                "kind" => {
                    kind = match value {
                        "snapshot" => Some(SidecarKind::Snapshot),
                        "clone" => Some(SidecarKind::Clone),
                        _ => return Err(Error::Corrupt),
                    }
                }
                "dataset" => dataset = value.to_string(),
                "origin" => origin_head = value.to_string(),
                "gate" => gate = value.parse().map_err(|_| Error::Corrupt)?,
                _ => return Err(Error::Corrupt),
            }
            continue;
        }
        let (z, o) = line.split_once(' ').ok_or(Error::Corrupt)?;
        let zoid = z.parse::<u64>().map_err(|_| Error::Corrupt)?;
        let obj = o.parse::<u64>().map_err(|_| Error::Corrupt)?;
        map.push((zoid, obj));
    }
    Ok(Some(Sidecar {
        kind: kind.ok_or(Error::Corrupt)?,
        dataset,
        origin_head,
        gate,
        map,
    }))
}

/// Write a dataset descriptor atomically (sibling temp file + `rename`, as
/// the pool registry).
///
/// # Errors
///
/// [`Error::Io`] on a file-system error.
pub(super) fn write_sidecar(path: &Path, sc: &Sidecar) -> OxideResult<()> {
    let mut text = String::from(SIDECAR_MAGIC);
    text.push('\n');
    text.push_str(match sc.kind {
        SidecarKind::Snapshot => "kind=snapshot\n",
        SidecarKind::Clone => "kind=clone\n",
    });
    text.push_str(&format!("dataset={}\n", sc.dataset));
    text.push_str(&format!("origin={}\n", sc.origin_head));
    text.push_str(&format!("gate={}\n", sc.gate));
    for (zoid, obj) in &sc.map {
        text.push_str(&format!("{zoid} {obj}\n"));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(map_io)?;
    }
    write_atomic(path, text.as_bytes()).map_err(map_io)
}

/// The live dataset descriptors that live on the holder `origin_head` under
/// `root` (a recursive scan of `<root>/fs/`, each file probed for the magic
/// prefix). A corrupted descriptor is skipped (the dataset it describes is
/// already broken; its objects are best-effort-orphaned).
///
/// # Errors
///
/// [`Error::Io`] on a read failure of a probe.
pub(super) fn origin_sidecars(root: &Path, origin_head: &str) -> OxideResult<Vec<Sidecar>> {
    let mut out: Vec<Sidecar> = Vec::new();
    let mut stack = vec![root.join("fs")];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(Some(sc)) = read_sidecar(&path) {
                if sc.origin_head == origin_head {
                    out.push(sc);
                }
            }
        }
    }
    Ok(out)
}

/// Remove `path`, tolerating its absence (the best-effort half of the
/// destroy / rollback cleanups — a successful record-level destroy must not
/// be reported failed for a missing file).
pub(super) fn remove_file_quiet(path: &Path) {
    if let Err(e) = fs::remove_file(path) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("ofs: warning: could not remove {}: {e:?}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The descriptor's round-trip (parse(write(x)) == x) and the real-vdev
    /// probe (`Ok(None)` — a DMU-superblock file is not a descriptor).
    #[test]
    fn sidecar_roundtrip_and_vdev_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tank@data.s1.vdev");
        let sc = Sidecar {
            kind: SidecarKind::Snapshot,
            dataset: "tank/data@s1".to_string(),
            origin_head: "tank/data".to_string(),
            gate: 42,
            map: vec![(5, 6), (7, 8)],
        };
        write_sidecar(&path, &sc).unwrap();
        let back = read_sidecar(&path).unwrap().expect("a descriptor");
        assert_eq!(back.kind, SidecarKind::Snapshot);
        assert_eq!(back.dataset, "tank/data@s1");
        assert_eq!(back.origin_head, "tank/data");
        assert_eq!(back.gate, 42);
        assert_eq!(back.map, vec![(5, 6), (7, 8)]);

        // A "vdev" (the DMU superblock magic, then junk) is not a descriptor.
        let vdev = dir.path().join("real.vdev");
        let mut buf = b"OXDMU412".to_vec();
        buf.extend_from_slice(&[0u8, 1, 2, 3]);
        fs::write(&vdev, buf).unwrap();
        assert!(read_sidecar(&vdev).unwrap().is_none());

        // A corrupted descriptor is `Corrupt` (the magic matched, the body
        // does not parse).
        let bad = dir.path().join("bad.vdev");
        fs::write(&bad, format!("{SIDECAR_MAGIC}\nk=unknown\n")).unwrap();
        assert_eq!(read_sidecar(&bad).unwrap_err(), Error::Corrupt);
    }

    /// `origin_sidecars` finds exactly the descriptors on the named holder,
    /// across the nested `<root>/fs/` tree.
    #[test]
    fn origin_sidecars_filters_by_holder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let a = Sidecar {
            kind: SidecarKind::Snapshot,
            dataset: "tank/data@s1".to_string(),
            origin_head: "tank/data".to_string(),
            gate: 2,
            map: vec![(5, 6)],
        };
        let b = Sidecar {
            kind: SidecarKind::Clone,
            dataset: "tank/data/child/cl1".to_string(),
            origin_head: "tank/data/child".to_string(),
            gate: 3,
            map: vec![(9, 10)],
        };
        write_sidecar(&zpl_vdev_path(root, "tank/data@s1"), &a).unwrap();
        write_sidecar(&zpl_vdev_path(root, "tank/data/child/cl1"), &b).unwrap();
        let on_data = origin_sidecars(root, "tank/data").unwrap();
        assert_eq!(on_data.len(), 1);
        assert_eq!(on_data[0].dataset, "tank/data@s1");
        assert!(origin_sidecars(root, "tank/data/child").unwrap().len() == 1);
        assert!(origin_sidecars(root, "tank/nobody").unwrap().is_empty());
    }
}
