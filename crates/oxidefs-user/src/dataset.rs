//! Dataset enumeration via `ZFS_IOC_DATASET_LIST_NEXT` and `ZFS_IOC_OBJSET_STATS`.
//!
//! Also holds the display helpers for `zfs list`: the per-dataset value
//! accessors (which read the kernel's *nested* `{value, source}` property
//! nvlists) plus the pure width/alignment renderer that reproduces the exact
//! `zfs list` table layout.

use oxidefs_core::cabi::DmuObjsetStats;
use oxidefs_core::format::zfs_nicenum_bytes;
use oxidefs_nvpair::Nvlist;

/// Dataset information retrieved from the kernel.
pub struct DatasetInfo {
    /// Full dataset name (e.g. `tank/data` or `tank/data@snap1`).
    pub name: String,
    /// Fast objset statistics from `zc_objset_stats`.
    pub objset_stats: DmuObjsetStats,
    /// Property nvlist. Each property is a nested nvlist of the form
    /// `{value = <typed>, source = <string>}` (matching `zprop`).
    pub props: Option<Nvlist>,
}

impl DatasetInfo {
    /// Reads the `value` field of a nested property nvlist
    /// (`{value = <u64>, source = <string>}`). Falls back to a flat u64 if the
    /// property is not nested.
    fn prop_u64(&self, name: &str) -> Option<u64> {
        let props = self.props.as_ref()?;
        if let Some(v) = props.get_nvlist(name).and_then(|n| n.get_u64("value")) {
            return Some(v);
        }
        props.get_u64(name)
    }

    /// Reads the `value` field of a nested string property.
    fn prop_str(&self, name: &str) -> Option<&str> {
        let props = self.props.as_ref()?;
        if let Some(v) = props.get_nvlist(name).and_then(|n| n.get_string("value")) {
            return Some(v);
        }
        props.get_string(name)
    }

    /// Returns the dataset type as a string (`filesystem`, `volume`, `snapshot`).
    ///
    /// Mirrors C `zfs_dataset_type()`: snapshots report `snapshot`; otherwise
    /// the DMU objset type (`DMU_OST_ZVOL` == 3 -> `volume`, else `filesystem`).
    pub fn type_str(&self) -> &'static str {
        if self.is_snapshot() {
            return "snapshot";
        }
        match self.objset_stats.dds_type {
            3 => "volume",
            _ => "filesystem",
        }
    }

    /// Returns `true` if this dataset is a snapshot.
    pub fn is_snapshot(&self) -> bool {
        self.objset_stats.dds_is_snapshot != 0
    }

    /// Returns the `used` property (bytes).
    pub fn used(&self) -> u64 {
        self.prop_u64("used").unwrap_or(0)
    }

    /// Returns the `available` property (bytes).
    pub fn available(&self) -> u64 {
        self.prop_u64("available").unwrap_or(0)
    }

    /// Returns the `referenced` property (bytes).
    pub fn referenced(&self) -> u64 {
        self.prop_u64("referenced").unwrap_or(0)
    }

    /// Returns the `usedsnap` property (bytes): the snapshots' share of the
    /// head's used space (C `usedbysnapshots`; `usedsnap` is the zprop
    /// alias). Snapshots themselves show `-` in `zfs list` (not 0).
    pub fn usedsnap(&self) -> u64 {
        self.prop_u64("usedsnap")
            .or_else(|| self.prop_u64("usedbysnapshots"))
            .unwrap_or(0)
    }

    /// Returns the `usedrefreserv` property (bytes): the space reserved for
    /// this head's clones (C `usedbyrefreservation`; `usedrefreserv` is the
    /// zprop alias). Snapshots themselves show `-` in `zfs list` (not 0).
    pub fn usedrefreserv(&self) -> u64 {
        self.prop_u64("usedrefreserv")
            .or_else(|| self.prop_u64("usedbyrefreservation"))
            .unwrap_or(0)
    }

    /// The pool `altroot` inherited into this dataset's props, if present.
    pub fn altroot(&self) -> Option<String> {
        self.prop_str("altroot").map(|s| s.to_string())
    }

    /// Returns the `mountpoint` for `zfs list`.
    ///
    /// The kernel does not return a `mountpoint` property in the
    /// `OBJSET_STATS` nvlist, so it is computed: for a filesystem it is
    /// `<altroot>/<dataset-name>` (falling back to `/<dataset-name>`); volumes
    /// and snapshots have no mountpoint (`None`, rendered as `-`). An explicit
    /// (nested) `mountpoint` property, if present, wins.
    pub fn mountpoint(&self, default_altroot: Option<&str>) -> Option<String> {
        if self.is_snapshot() || self.type_str() == "volume" {
            return None;
        }
        if let Some(mp) = self.prop_str("mountpoint") {
            return Some(mp.to_string());
        }
        let name = self
            .name
            .split_once('@')
            .map(|(d, _)| d)
            .unwrap_or(&self.name);
        let altroot_opt = self.altroot();
        let altroot = altroot_opt.as_deref().or(default_altroot).unwrap_or("/");
        if altroot == "/" || altroot.is_empty() {
            Some(format!("/{name}"))
        } else {
            Some(format!("{altroot}/{name}"))
        }
    }

    /// Returns the `origin` snapshot (clones), or `None`.
    pub fn origin(&self) -> Option<String> {
        self.prop_str("origin").map(|s| s.to_string())
    }
}

// ─────────────────────────────────────────────────────────────────────
// `zfs list` table rendering
// ─────────────────────────────────────────────────────────────────────

/// A single `zfs list` column descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListColumn {
    /// Header text (already upper-cased; e.g. `AVAIL`, `REFER`).
    pub header: &'static str,
    /// Right-justify the column (used / available / referenced).
    pub right_justify: bool,
}

/// Parses a `-o property[,...]` specification into an ordered column list.
///
/// Accepts the property names `zfs list -o` supports: `name`, `type`, `used`,
/// `available`/`avail`, `referenced`/`refer`, `mountpoint`, `origin`. Returns
/// `Err(bad_prop)` when an unknown property name is encountered (the CLI maps
/// that to `bad property list: invalid property '<bad_prop>'` + exit code 2).
pub fn parse_list_columns(spec: &str) -> Result<Vec<ListColumn>, String> {
    let mut cols = Vec::new();
    for part in spec.split(',') {
        let c = part.trim();
        if c.is_empty() {
            continue;
        }
        let (header, right_justify) = match c {
            "name" => ("NAME", false),
            "type" => ("TYPE", false),
            "used" => ("USED", true),
            "available" | "avail" => ("AVAIL", true),
            "referenced" | "refer" => ("REFER", true),
            // C zprop aliases: `usedsnap` → `usedbysnapshots`,
            // `usedrefreserv` → `usedbyrefreservation`.
            "usedsnap" | "usedbysnapshots" => ("USEDSNAP", true),
            "usedrefreserv" | "usedbyrefreservation" => ("USEDREFRESERV", true),
            "mountpoint" => ("MOUNTPOINT", false),
            "origin" => ("ORIGIN", false),
            other => return Err(other.to_string()),
        };
        cols.push(ListColumn {
            header,
            right_justify,
        });
    }
    Ok(cols)
}

/// Default `zfs list` columns: `name,used,available,referenced,mountpoint`.
pub fn default_list_columns() -> Vec<ListColumn> {
    vec![
        ListColumn {
            header: "NAME",
            right_justify: false,
        },
        ListColumn {
            header: "USED",
            right_justify: true,
        },
        ListColumn {
            header: "AVAIL",
            right_justify: true,
        },
        ListColumn {
            header: "REFER",
            right_justify: true,
        },
        ListColumn {
            header: "MOUNTPOINT",
            right_justify: false,
        },
    ]
}

/// Builds the value for each requested column of a dataset (in column order).
///
/// `altroot` is the pool `altroot` to use for computing `mountpoint` (the
/// dataset's own inherited `altroot` takes precedence if present).
///
/// Size columns use the `ZFS_NICENUM_BYTES` variant (`zfs list` rendering,
/// e.g. `0` → `"0B"`), not the bare `zfs_nicenum`.
pub fn dataset_list_row(
    ds: &DatasetInfo,
    columns: &[ListColumn],
    altroot: Option<&str>,
) -> Vec<String> {
    columns
        .iter()
        .map(|col| match col.header {
            "NAME" => ds.name.clone(),
            "TYPE" => ds.type_str().to_string(),
            "USED" => zfs_nicenum_bytes(ds.used()),
            // C `zfs list` renders a snapshot's `AVAIL` as `-` (a snapshot
            // reports no pool availability); `USEDSNAP` / `USEDREFRESERV`
            // likewise show `-` on a snapshot row (live C pinned).
            "AVAIL" => {
                if ds.is_snapshot() {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(ds.available())
                }
            }
            "REFER" => zfs_nicenum_bytes(ds.referenced()),
            "USEDSNAP" => {
                if ds.is_snapshot() {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(ds.usedsnap())
                }
            }
            "USEDREFRESERV" => {
                if ds.is_snapshot() {
                    "-".to_string()
                } else {
                    zfs_nicenum_bytes(ds.usedrefreserv())
                }
            }
            "MOUNTPOINT" => ds.mountpoint(altroot).unwrap_or_else(|| "-".to_string()),
            "ORIGIN" => ds.origin().unwrap_or_else(|| "-".to_string()),
            _ => "-".to_string(),
        })
        .collect()
}

/// Renders a `zfs list` table from pre-computed per-row cell strings.
///
/// Layout rules (verified against live `zfs list` + the C `zprop`/`zfs_main`
/// code):
/// - separator is a uniform **two spaces**;
/// - right-justified columns (numeric) get width `max(header, max_data, 5)`;
/// - left-justified columns get width `max(header, max_data)`;
/// - the **last** left-justified column is printed unpadded;
/// - every row (including the last) ends with a newline.
pub fn render_dataset_list(rows: &[Vec<String>], columns: &[ListColumn]) -> String {
    if columns.is_empty() {
        return String::new();
    }
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(ci, col)| {
            let header_len = col.header.len();
            let max_data = rows
                .iter()
                .map(|r| r.get(ci).map(|s| s.len()).unwrap_or(0))
                .max()
                .unwrap_or(0);
            if col.right_justify {
                core::cmp::max(core::cmp::max(header_len, max_data), 5)
            } else {
                core::cmp::max(header_len, max_data)
            }
        })
        .collect();

    let header: Vec<&str> = columns.iter().map(|c| c.header).collect();
    let mut out = String::new();
    out.push_str(&render_cells(&header, columns, &widths));
    out.push('\n');
    for row in rows.iter() {
        let cells: Vec<&str> = row.iter().map(|s| s.as_str()).collect();
        out.push_str(&render_cells(&cells, columns, &widths));
        out.push('\n');
    }
    out
}

/// Renders one row (header or data) of the `zfs list` table from pre-computed
/// cell strings, the column descriptors, and the per-column widths.
fn render_cells(values: &[&str], columns: &[ListColumn], widths: &[usize]) -> String {
    let ncols = columns.len();
    let mut line = String::new();
    for (ci, col) in columns.iter().enumerate() {
        if ci > 0 {
            line.push_str("  ");
        }
        let val = values.get(ci).copied().unwrap_or("-");
        let is_last = ci == ncols - 1;
        if is_last && !col.right_justify {
            line.push_str(val);
        } else if col.right_justify {
            line.push_str(&format!("{:>w$}", val, w = widths[ci]));
        } else {
            line.push_str(&format!("{:<w$}", val, w = widths[ci]));
        }
    }
    line
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn props_nested(used: u64, available: u64, referenced: u64) -> Nvlist {
        let mut p = Nvlist::new();
        let mut u = Nvlist::new();
        u.set_u64("value", used);
        u.set_string("source", "tank");
        p.set_nvlist("used", u);
        let mut a = Nvlist::new();
        a.set_u64("value", available);
        a.set_string("source", "tank");
        p.set_nvlist("available", a);
        let mut r = Nvlist::new();
        r.set_u64("value", referenced);
        r.set_string("source", "local");
        p.set_nvlist("referenced", r);
        p
    }

    fn ds(name: &str, dds_type: u32, is_snap: u8, props: Option<Nvlist>) -> DatasetInfo {
        DatasetInfo {
            name: name.to_string(),
            objset_stats: DmuObjsetStats {
                dds_num_clones: 0,
                dds_creation_txg: 1,
                dds_guid: 1,
                dds_type,
                dds_is_snapshot: is_snap,
                dds_inconsistent: 0,
                dds_redacted: 0,
                dds_origin: [0 as i8; 256],
                dds_flags: 0,
            },
            props,
        }
    }

    #[test]
    fn test_nested_props() {
        let d = ds("tank", 2, 0, Some(props_nested(211968, 1878836224, 24576)));
        assert_eq!(d.used(), 211968);
        assert_eq!(d.available(), 1878836224);
        assert_eq!(d.referenced(), 24576);
    }

    #[test]
    fn test_type_str() {
        assert_eq!(ds("tank", 2, 0, None).type_str(), "filesystem");
        assert_eq!(ds("tank/vol", 3, 0, None).type_str(), "volume");
        assert_eq!(ds("tank@snap", 2, 1, None).type_str(), "snapshot");
    }

    #[test]
    fn test_mountpoint() {
        // altroot /zfs -> /zfs/tank
        let d = ds("tank", 2, 0, None);
        assert_eq!(d.mountpoint(Some("/zfs")), Some("/zfs/tank".into()));
        // snapshot -> none
        let s = ds("tank@snap", 2, 1, None);
        assert_eq!(s.mountpoint(Some("/zfs")), None);
        // volume -> none
        let v = ds("tank/vol", 3, 0, None);
        assert_eq!(v.mountpoint(Some("/zfs")), None);
        // no altroot -> /name
        let d2 = ds("tank", 2, 0, None);
        assert_eq!(d2.mountpoint(None), Some("/tank".into()));
    }

    #[test]
    fn test_parse_columns() {
        let c = parse_list_columns("name,used,avail,refer,mountpoint").unwrap();
        assert_eq!(c.len(), 5);
        assert_eq!(c[1].header, "USED");
        assert!(c[1].right_justify);
        assert_eq!(c[2].header, "AVAIL");
        assert_eq!(c[3].header, "REFER");
        assert_eq!(c[4].header, "MOUNTPOINT");
        assert!(!c[4].right_justify);

        // `available` and `referenced` are accepted aliases.
        assert_eq!(parse_list_columns("available").unwrap()[0].header, "AVAIL");
        assert_eq!(parse_list_columns("referenced").unwrap()[0].header, "REFER");

        // Invalid property -> error carrying the offending name.
        assert_eq!(parse_list_columns("bogus").unwrap_err(), "bogus");
        assert_eq!(parse_list_columns("name,mount").unwrap_err(), "mount");
    }

    #[test]
    fn test_render_widths() {
        // Mirrors the live `zfs list` (5 columns) for the `tank` pool.
        let cols = default_list_columns();
        let rows = vec![
            dataset_list_row(
                &ds("tank", 2, 0, Some(props_nested(211968, 1878836224, 24576))),
                &cols,
                Some("/zfs"),
            ),
            dataset_list_row(
                &ds(
                    "tank/data",
                    2,
                    0,
                    Some(props_nested(49152, 1878836224, 24576)),
                ),
                &cols,
                Some("/zfs"),
            ),
            dataset_list_row(
                &ds(
                    "tank/data/deep",
                    2,
                    0,
                    Some(props_nested(24576, 1878836224, 24576)),
                ),
                &cols,
                Some("/zfs"),
            ),
        ];
        let out = render_dataset_list(&rows, &cols);
        assert_eq!(
            out,
            "NAME             USED  AVAIL  REFER  MOUNTPOINT\n\
             tank             207K  1.75G    24K  /zfs/tank\n\
             tank/data         48K  1.75G    24K  /zfs/tank/data\n\
             tank/data/deep    24K  1.75G    24K  /zfs/tank/data/deep\n"
        );
    }

    #[test]
    fn test_render_last_left_unpadded() {
        let cols = vec![
            ListColumn {
                header: "NAME",
                right_justify: false,
            },
            ListColumn {
                header: "MOUNTPOINT",
                right_justify: false,
            },
        ];
        let rows = vec![
            vec!["tank".into(), "/zfs/tank".into()],
            vec!["tank/data".into(), "/zfs/tank/data".into()],
        ];
        let out = render_dataset_list(&rows, &cols);
        assert_eq!(
            out,
            "NAME       MOUNTPOINT\n\
             tank       /zfs/tank\n\
             tank/data  /zfs/tank/data\n"
        );
    }

    #[test]
    fn test_render_single_right_column() {
        // `-o name,used`: last column is right-justified -> padded to width 5.
        let cols = vec![
            ListColumn {
                header: "NAME",
                right_justify: false,
            },
            ListColumn {
                header: "USED",
                right_justify: true,
            },
        ];
        let rows = vec![
            vec!["tank".into(), "207K".into()],
            vec!["tank/data".into(), "48K".into()],
        ];
        let out = render_dataset_list(&rows, &cols);
        assert_eq!(
            out,
            "NAME        USED\n\
             tank        207K\n\
             tank/data    48K\n"
        );
    }
}
