//! Dataset enumeration via `ZFS_IOC_DATASET_LIST_NEXT` and `ZFS_IOC_OBJSET_STATS`.

use oxidefs_core::cabi::DmuObjsetStats;
use oxidefs_nvpair::Nvlist;

/// Dataset information retrieved from the kernel.
pub struct DatasetInfo {
    /// Full dataset name (e.g. `tank/data` or `tank/data@snap1`).
    pub name: String,
    /// Fast objset statistics from `zc_objset_stats`.
    pub objset_stats: DmuObjsetStats,
    /// Property nvlist (contains `used`, `available`, `referenced`,
    /// `mountpoint`, `type`, `creation`, `compressratio`, etc.).
    pub props: Option<Nvlist>,
}

impl DatasetInfo {
    /// Returns the dataset type as a string (`filesystem`, `volume`, `snapshot`).
    pub fn type_str(&self) -> &str {
        if let Some(ref props) = self.props {
            if let Some(val) = props.get("type") {
                if let Some(s) = val.as_str() {
                    return s;
                }
            }
        }
        // Fall back to objset_stats.
        match self.objset_stats.dds_type {
            0 => "filesystem", // DMU_OST_META
            1 => "filesystem", // DMU_OST_ZFS
            2 => "volume",     // DMU_OST_ZVOL
            _ => "unknown",
        }
    }

    /// Returns the `used` property (bytes).
    pub fn used(&self) -> u64 {
        if let Some(ref props) = self.props {
            if let Some(val) = props.get("used") {
                return val.as_u64().unwrap_or(0);
            }
        }
        0
    }

    /// Returns the `available` property (bytes).
    pub fn available(&self) -> u64 {
        if let Some(ref props) = self.props {
            if let Some(val) = props.get("available") {
                return val.as_u64().unwrap_or(0);
            }
        }
        0
    }

    /// Returns the `referenced` property (bytes).
    pub fn referenced(&self) -> u64 {
        if let Some(ref props) = self.props {
            if let Some(val) = props.get("referenced") {
                return val.as_u64().unwrap_or(0);
            }
        }
        0
    }

    /// Returns the `mountpoint` property.
    pub fn mountpoint(&self) -> Option<String> {
        if let Some(ref props) = self.props {
            if let Some(val) = props.get("mountpoint") {
                if let Some(s) = val.as_str() {
                    return Some(s.to_string());
                }
            }
        }
        None
    }

    /// Returns `true` if this is a snapshot.
    pub fn is_snapshot(&self) -> bool {
        self.objset_stats.dds_is_snapshot != 0
            || self.type_str() == "snapshot"
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dataset_info_type_from_objset_stats() {
        let mut ds = DatasetInfo {
            name: "tank".to_string(),
            objset_stats: DmuObjsetStats {
                dds_num_clones: 0,
                dds_creation_txg: 1,
                dds_guid: 12345,
                dds_type: 1, // DMU_OST_ZFS
                dds_is_snapshot: 0,
                dds_inconsistent: 0,
                dds_redacted: 0,
                dds_origin: [0 as i8; 256],
                dds_flags: 0,
            },
            props: None,
        };
        assert_eq!(ds.type_str(), "filesystem");
        assert!(!ds.is_snapshot());
        assert_eq!(ds.used(), 0);
        assert_eq!(ds.available(), 0);
        assert_eq!(ds.referenced(), 0);
        assert!(ds.mountpoint().is_none());

        // Test volume type.
        ds.objset_stats.dds_type = 2; // DMU_OST_ZVOL
        assert_eq!(ds.type_str(), "volume");

        // Test snapshot from is_snapshot flag.
        ds.objset_stats.dds_type = 1;
        ds.objset_stats.dds_is_snapshot = 1;
        assert!(ds.is_snapshot());
    }
}
