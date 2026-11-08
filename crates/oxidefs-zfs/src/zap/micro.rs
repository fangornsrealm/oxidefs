//! Micro-zap operations (C `module/zfs/zap_micro.c`).
//!
//! A micro ZAP is a single block: a [`MzapHeader`] followed by inline 64-byte
//! [`MzapEntPhys`] entries. Micro tables are tiny (7 entries at 512 B), so this
//! MVP keeps **no persistent b-tree index** (C keeps a `zfs_btree`) — it scans
//! the linear entry array instead, and derives the per-entry hash on the fly
//! (micro always has `flags == 0`, so the hash uses the default 28 bits).
//!
//! Ported: `mzap_create_impl` (the header), `mze_find`, `mze_find_unused_cd`,
//! `mze_canfit_fzap_leaf`, `mzap_addent` (the linear free-slot scan), and the
//! micro `add` / `update` / `remove` / `count` paths. `mzap_upgrade` lives in
//! [`super::core`], which re-drives every entry through the fat path.

use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};

use crate::zap::abi::*;
use crate::zap::hash::zap_hash_str;
use crate::zap::norm::zap_normalize;

/// The C-string prefix of `name`: the bytes up to (not including) the first
/// NUL, or the whole slice if it has none.
///
/// C micro keys are NUL-terminated strings — `mzap` stores them with
/// `strlcpy` and `mze_find` → `zap_match` compares them with `strcmp` — so a
/// key like `b"1\0\0\0\0\0\0\0"` is the same key as `b"1"` in C.
#[must_use]
pub(crate) fn cstr_prefix(name: &[u8]) -> &[u8] {
    let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    &name[..end]
}

/// A parsed micro ZAP (the header + its inline entries), plus a derived hash
/// index for collision-differentiator and can-fit queries.
pub struct Micro {
    /// The micro header block.
    pub header: MzapHeader,
    /// The inline entries (blocksize/64 − 1 of them).
    pub entries: Vec<MzapEntPhys>,
    /// Derived (not persisted): the hash of each entry, or 0 for a free slot.
    hashes: Vec<u64>,
}

impl Micro {
    /// Parse a micro block (`blocksize` bytes) into a header + entries.
    ///
    /// The entry count is `blocksize / MZAP_ENT_LEN - 1` (C
    /// `mzap_open`: `db->db_size / MZAP_ENT_LEN - 1`).
    pub fn parse(block: &[u8], blocksize: u64) -> Self {
        let header = MzapHeader::from_bytes(&block[..64]);
        let n = (blocksize / MZAP_ENT_LEN) as usize - 1;
        let mut entries = Vec::with_capacity(n);
        let mut hashes = Vec::with_capacity(n);
        for i in 0..n {
            let off = 64 + i * 64;
            let e = MzapEntPhys::from_bytes(&block[off..off + 64]);
            let h = if e.is_used() {
                Self::entry_hash(header.mz_normflags, header.mz_salt, e.name())
            } else {
                0
            };
            hashes.push(h);
            entries.push(e);
        }
        Self {
            header,
            entries,
            hashes,
        }
    }

    /// The hash of a stored `name` under `normflags` (C `mzap_addent` /
    /// `zap_name_init_str`): the **normalized** name's hash when the table
    /// normalizes (names that normalize to the same form share a hash chain,
    /// which is what makes normalization-insensitive lookups work), else the
    /// name's own. A stored name that cannot be normalized hashes as 0 and
    /// can never match (C: `zap_name_alloc_str` fails → no match).
    #[must_use]
    pub(crate) fn entry_hash(normflags: u64, salt: u64, name: &[u8]) -> u64 {
        if normflags == 0 {
            return zap_hash_str(name, salt, 0);
        }
        match zap_normalize(normflags, name) {
            Ok(norm) => zap_hash_str(&norm, salt, 0),
            Err(_) => 0,
        }
    }

    /// Serialize back to a `blocksize`-byte block (header + entries, zero-padded).
    pub fn serialize(&self, blocksize: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(blocksize as usize);
        out.extend_from_slice(&self.header.to_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.to_bytes());
        }
        // Pad to the block size (free slots are already zero).
        while (out.len() as u64) < blocksize {
            out.push(0);
        }
        out
    }

    /// The number of used entries (C `zap->zap_m.zap_num_entries`).
    #[must_use]
    pub fn count(&self) -> u64 {
        self.entries.iter().filter(|e| e.is_used()).count() as u64
    }

    /// Find the entry with `name` (C `mze_find` → `zap_match`): the
    /// definitive test is **C-string** equality (C compares with `strcmp`,
    /// i.e. up to the first NUL), so a caller key with embedded NULs like
    /// `b"1\0\0\0\0\0\0\0"` matches the stored `"1"`.
    ///
    /// On a normalizing table (`mz_normflags != 0`) the comparison is
    /// made on the **normalized** forms (C `zap_match`'s `MT_NORMALIZE`
    /// path): the stored name is normalized and compared to the query's
    /// normalized form; a stored name that cannot be normalized never
    /// matches.
    #[must_use]
    pub fn find(&self, name: &[u8]) -> Option<usize> {
        let nf = self.header.mz_normflags;
        if nf != 0 {
            let Ok(norm_key) = zap_normalize(nf, name) else {
                return None;
            };
            return self.entries.iter().position(|e| {
                if !e.is_used() {
                    return false;
                }
                match zap_normalize(nf, e.name()) {
                    Ok(norm) => cstr_prefix(&norm) == cstr_prefix(&norm_key),
                    Err(_) => false,
                }
            });
        }
        let key = cstr_prefix(name);
        self.entries
            .iter()
            .position(|e| e.is_used() && e.name() == key)
    }

    /// The lowest collision differentiator in `name`'s hash chain that is not
    /// yet used (C `mze_find_unused_cd`).
    #[must_use]
    pub fn find_unused_cd(&self, hash: u64) -> u32 {
        let mut cd = 0u32;
        loop {
            let in_use = self
                .entries
                .iter()
                .zip(self.hashes.iter())
                .any(|(e, h)| e.is_used() && *h == hash && e.mze_cd == cd);
            if !in_use {
                return cd;
            }
            cd += 1;
            if cd == ZAP_NEED_CD {
                return ZAP_NEED_CD; // collision-differentiator exhaustion
            }
        }
    }

    /// True if a new entry for `hash` would still fit a *fat* leaf (C
    /// `mze_canfit_fzap_leaf`): the number of same-hash entries (plus the new
    /// one) times the max per-entry chunk budget must be under the default
    /// leaf's chunk count.
    #[must_use]
    pub fn canfit_fat_leaf(&self, hash: u64) -> bool {
        let mzap_ents = self
            .entries
            .iter()
            .zip(self.hashes.iter())
            .filter(|(e, h)| e.is_used() && **h == hash)
            .count() as u64
            + 1; // include the new entry
                 // C MZAP_ENT_CHUNKS = 1 + NCHUNKS(MZAP_NAME_LEN) + NCHUNKS(8).
        let mzap_ent_chunks = 1 + leaf_array_nchunks(MZAP_NAME_LEN) + leaf_array_nchunks(8);
        leaf_numchunks(FZAP_DEFAULT_BLOCK_SHIFT) as u64 > mzap_ents * mzap_ent_chunks
    }

    /// Grow the table to a larger `new_blocksize` (C `zap_lockdir`'s
    /// `dmu_object_set_blocksize(db->db_size + SPA_MINBLOCKSIZE)` + the
    /// re-count of `zap_num_chunks`): the existing inline entries are
    /// preserved in place and the extra 512-byte increments become free
    /// slots. The caller raises the dnode's block size (crash-consistent
    /// order) and serializes at `new_blocksize`.
    ///
    /// `new_blocksize` must be at least the parsed size and a multiple of
    /// [`MZAP_ENT_LEN`] (the slot count is `new_blocksize / MZAP_ENT_LEN - 1`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `new_blocksize` would shrink the table
    ///   (fewer slots than already allocated).
    pub fn grow(&mut self, new_blocksize: u64) -> OxideResult<()> {
        let new_n = (new_blocksize / MZAP_ENT_LEN) as usize - 1;
        if new_n < self.entries.len() {
            return Err(Error::InvalidArgument);
        }
        for _ in self.entries.len()..new_n {
            self.entries.push(MzapEntPhys::empty());
            self.hashes.push(0);
        }
        Ok(())
    }

    /// Insert `name` → `value`, allocating a fresh collision differentiator
    /// (C `mzap_addent`). The name must already fit (`< MZAP_NAME_LEN`).
    ///
    /// The original name is stored (C: `strlcpy(mze->mze_name,
    /// zn->zn_key_orig, ...)`); on a normalizing table the entry's hash is
    /// the normalized name's (C: `mze_insert(zap, i, zn->zn_hash)`), so
    /// names that normalize to the same form land in the same chain.
    ///
    /// # Errors
    ///
    /// - [`Error::AlreadyExists`] — `name` is already present (on a
    ///   normalizing table: an entry with the same normalized form);
    /// - [`Error::NoSpaceLeft`] — no free inline slot (the caller should
    ///   have upgraded to fat first);
    /// - [`Error::NotSupported`] — a normalizing table's name cannot be
    ///   normalized (C: `zap_name_alloc_str` → `ENOTSUP`).
    pub fn add(&mut self, name: &[u8], value: u64) -> OxideResult<()> {
        if self.header.mz_normflags != 0 {
            zap_normalize(self.header.mz_normflags, name).map_err(|_| Error::NotSupported)?;
        }
        if self.find(name).is_some() {
            return Err(Error::AlreadyExists);
        }
        let slot = self
            .entries
            .iter()
            .position(|e| !e.is_used())
            .ok_or(Error::NoSpaceLeft)?;
        let hash = Self::entry_hash(self.header.mz_normflags, self.header.mz_salt, name);
        let cd = self.find_unused_cd(hash);
        let mut e = MzapEntPhys::empty();
        e.mze_value = value;
        e.mze_cd = cd;
        // C stores the key with strlcpy: only the C-string prefix (up to the
        // first NUL) is meaningful; the rest of the 50-byte slot is NUL.
        let key = cstr_prefix(name);
        let len = key.len().min(49); // room for the NUL terminator
        e.mze_name[..len].copy_from_slice(&key[..len]);
        e.mze_name[len] = 0;
        self.hashes[slot] = hash;
        self.entries[slot] = e;
        Ok(())
    }

    /// Overwrite the value of an existing `name`, adding it if absent (C micro
    /// `zap_update` funnels both through `mzap_addent` / an in-place set).
    pub fn set(&mut self, name: &[u8], value: u64) -> OxideResult<()> {
        if let Some(i) = self.find(name) {
            self.entries[i].mze_value = value;
            Ok(())
        } else {
            self.add(name, value)
        }
    }

    /// Remove `name`, or [`Error::NotFound`] if absent (C micro `zap_remove`).
    pub fn remove(&mut self, name: &[u8]) -> OxideResult<()> {
        let i = self.find(name).ok_or(Error::NotFound)?;
        self.entries[i] = MzapEntPhys::empty();
        self.hashes[i] = 0;
        Ok(())
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::zap::norm::NFC;

    const BS: u64 = 512;
    const SALT: u64 = 0x1234567890;

    fn new_micro() -> Micro {
        let header = MzapHeader::micro(SALT, 0);
        let mut block = vec![0u8; BS as usize];
        block[..64].copy_from_slice(&header.to_bytes());
        Micro::parse(&block, BS)
    }

    fn new_norm_micro(nf: u64) -> Micro {
        let header = MzapHeader::micro(SALT, nf);
        let mut block = vec![0u8; BS as usize];
        block[..64].copy_from_slice(&header.to_bytes());
        Micro::parse(&block, BS)
    }

    #[test]
    fn parse_reports_seven_slots_at_512() {
        let m = new_micro();
        assert_eq!(m.entries.len(), 7);
        assert_eq!(m.count(), 0);
    }

    #[test]
    fn add_lookup_remove_roundtrip() {
        let mut m = new_micro();
        m.add(b"alpha", 1).unwrap();
        m.add(b"beta", 2).unwrap();
        assert_eq!(m.entries[m.find(b"alpha").unwrap()].mze_value, 1);
        assert_eq!(m.entries[m.find(b"beta").unwrap()].mze_value, 2);
        assert_eq!(m.count(), 2);
        m.remove(b"alpha").unwrap();
        assert!(m.find(b"alpha").is_none());
        assert_eq!(m.remove(b"alpha"), Err(Error::NotFound), "double remove");
    }

    #[test]
    fn add_existing_is_eexist() {
        let mut m = new_micro();
        m.add(b"k", 1).unwrap();
        assert_eq!(m.add(b"k", 2), Err(Error::AlreadyExists));
    }

    #[test]
    fn full_micro_reports_no_space() {
        let mut m = new_micro();
        for i in 0..7 {
            let n = format!("k{i}");
            m.add(n.as_bytes(), i as u64).unwrap();
        }
        assert_eq!(m.add(b"overflow", 99), Err(Error::NoSpaceLeft));
    }

    /// Two names verified to collide under `SALT` (both mask to
    /// `0x119dd19000000000`). Sequential short names are structurally
    /// collision-free under this salt (the reflected-CRC table is injective
    /// over ≤ 4-byte names), so a fixed pair is used; the collision itself is
    /// asserted below so a hash change fails loudly instead of the premise
    /// silently breaking.
    const COL_NAME_A: &[u8] = b"pHZR8Hf[";
    const COL_NAME_B: &[u8] = b"0hPZLP;]";

    #[test]
    fn collisions_get_distinct_cd() {
        assert_eq!(
            zap_hash_str(COL_NAME_A, SALT, 0),
            zap_hash_str(COL_NAME_B, SALT, 0),
            "the test pair must collide"
        );
        let mut m = new_micro();
        m.add(COL_NAME_A, 1).unwrap();
        m.add(COL_NAME_B, 2).unwrap();
        let i1 = m.find(COL_NAME_A).unwrap();
        let i2 = m.find(COL_NAME_B).unwrap();
        assert_ne!(
            m.entries[i1].mze_cd, m.entries[i2].mze_cd,
            "same-hash entries must carry distinct cd"
        );
    }

    #[test]
    fn serialize_roundtrip_preserves_entries() {
        let mut m = new_micro();
        m.add(b"one", 10).unwrap();
        m.add(b"two", 20).unwrap();
        let block = m.serialize(BS);
        assert_eq!(block.len(), BS as usize);
        let m2 = Micro::parse(&block, BS);
        assert_eq!(m2.count(), 2);
        assert_eq!(m2.entries[m2.find(b"one").unwrap()].mze_value, 10);
        assert_eq!(m2.entries[m2.find(b"two").unwrap()].mze_value, 20);
    }

    #[test]
    fn canfit_is_true_for_few_collisions() {
        let m = new_micro();
        assert!(m.canfit_fat_leaf(0xdeadbeef));
    }

    /// A normalizing (NFC) micro table: the **original** name is stored, the
    /// **normalized** name is hashed, and both the stored and the query side
    /// are compared in normalized form (C `mzap_addent` + `zap_match`
    /// `MT_NORMALIZE`).
    #[test]
    fn normalized_micro_hashes_and_matches_normalized_forms() {
        let mut m = new_norm_micro(NFC as u64);
        let pre = b"caf\xc3\xa9"; // café, NFC (precomposed)
        let decomp = b"cafe\xcc\x81"; // e + combining acute (NFD)

        m.add(pre, 1).unwrap();
        assert_eq!(m.find(decomp), Some(0), "the decomposed form matches");
        assert_eq!(m.find(pre), Some(0));
        assert!(
            m.find(b"cafe").is_none(),
            "an unrelated name does not match"
        );
        assert_eq!(
            m.add(decomp, 2),
            Err(Error::AlreadyExists),
            "a normalization collision is AlreadyExists (Design A)"
        );

        // Re-parse (a fresh read of the block): the derived hash is the
        // normalized name's, free slots hash 0, and the original name is
        // stored verbatim.
        let mut m2 = Micro::parse(&m.serialize(BS), BS);
        assert_eq!(m2.hashes[0], zap_hash_str(pre, SALT, 0));
        assert_eq!(m2.hashes[1], 0, "free slots hash zero");
        assert_eq!(m2.entries[0].name(), pre, "the original name is stored");

        m2.remove(pre).unwrap();
        assert_eq!(m2.remove(decomp), Err(Error::NotFound));
    }

    /// `normflags == 0` stays byte-exact: the decomposed and precomposed
    /// forms are distinct keys.
    #[test]
    fn plain_micro_is_byte_exact() {
        let mut m = new_micro();
        m.add(b"cafe\xcc\x81", 1).unwrap();
        assert!(m.find(b"caf\xc3\xa9").is_none());
        assert_eq!(m.add(b"caf\xc3\xa9", 2), Ok(()), "both forms coexist");
        assert_eq!(m.count(), 2);
    }
}
