//! Leaf-block operations (C `module/zfs/zap_leaf.c`).
//!
//! A fat-zap leaf is one objset block (blocksize `2^bs`), laid out:
//!
//! ```text
//! [ ZapLeafHeader (48 B) ] [ hash table: 2 * (1 << (bs-5)) bytes ] [ chunks: NUMCHUNKS * 24 B ]
//! ```
//!
//! `NUMCHUNKS = ((1<<bs) - 2*(1<<(bs-5))) / 24 - 2`. The block's 24-byte
//! chunks are allocated from a free-list; an *entry* chunk points at two
//! *array* chains (the name and the value, each a run of 21-byte payloads),
//! and the 16-bit hash table chains same-hash entries together.
//!
//! This module is the in-memory port of the C `zap_leaf_t` / `zap_leaf_phys_t`
//! pair: parse a block into a [`Leaf`], mutate it (entry create / update /
//! remove, chunk & array alloc/free, `rehash`, `transfer`, `split`), and
//! serialize back. The on-disk bytes stay byte-for-byte against the C
//! reference (the ABI obligation) — the `ldv`/`stv` byte-streaming and the
//! big-endian array encoding are the parts OpenZFS reads, so they are ported
//! faithfully and pinned by oracle tests.
//!
//! Deferred (MVP): Unicode NFC matching (`MT_NORMALIZE`) — names compare
//! byte-exact; the leaf flag `ZLF_ENTRIES_CDSORTED` is tied to `normflags`
//! exactly as C does.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};

use crate::zap::abi::*;

/// One located entry (the C `zap_entry_handle_t` for our MVP's u64 values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryLoc {
    /// The entry's hash.
    pub hash: u64,
    /// The collision differentiator.
    pub cd: u32,
    /// The entry chunk id.
    pub chunk: u16,
    /// The hash bucket index the entry hangs off.
    pub bucket: u16,
    /// `CHAIN_END` if the entry is the head of its bucket, else the id of the
    /// entry whose `le_next` points at it (needed for O(1) unlink on remove).
    pub prev: u16,
    /// The name's integer count (incl. the NUL for string keys).
    pub name_numints: u64,
    /// The value's integer size (1/2/4/8).
    pub value_intlen: u8,
    /// The value's integer count.
    pub value_numints: u64,
}

/// A parsed fat-zap leaf block (the in-memory `zap_leaf_t` + `zap_leaf_phys_t`).
pub struct Leaf {
    /// The leaf header.
    pub header: ZapLeafHeader,
    /// The hash table (C `l_hash`, `ZAP_LEAF_HASH_NUMENTRIES` entries).
    pub hash: Vec<u16>,
    /// The chunks (C `l_chunk`, `ZAP_LEAF_NUMCHUNKS` entries).
    pub chunks: Vec<Chunk>,
    /// The block size in bits (C `l_bs`).
    bs: u32,
}

impl Leaf {
    /// The block size (bytes).
    #[must_use]
    pub fn block_size(&self) -> u64 {
        1u64 << self.bs
    }

    /// The number of chunks in this leaf (C `ZAP_LEAF_NUMCHUNKS`).
    #[must_use]
    pub fn num_chunks(&self) -> u32 {
        leaf_numchunks(self.bs)
    }

    // ── construction / serialization ──────────────────────────────────

    /// A fresh, empty leaf (C `zap_leaf_init`).
    ///
    /// `sort` sets `ZLF_ENTRIES_CDSORTED` (C ties it to `normflags != 0`).
    pub fn new(bs: u32, sort: bool) -> Self {
        let numentries = leaf_hash_numentries(bs) as usize;
        let numchunks = leaf_numchunks(bs) as usize;
        let mut chunks = Vec::with_capacity(numchunks);
        for i in 0..numchunks {
            chunks.push(Chunk::Free(ChunkFree {
                lf_type: ZAP_CHUNK_FREE,
                lf_pad: [0u8; 21],
                lf_next: if i + 1 < numchunks {
                    (i + 1) as u16
                } else {
                    CHAIN_END
                },
            }));
        }
        Self {
            header: ZapLeafHeader::init(leaf_numchunks(bs), sort),
            hash: vec![CHAIN_END; numentries],
            chunks,
            bs,
        }
    }

    /// Parse a `bs`-bit leaf block from disk (C `zap_leaf_byteswap` + read).
    ///
    /// # Panics
    ///
    /// If `block` is shorter than the leaf layout for `bs`.
    pub fn from_block(block: &[u8], bs: u32) -> Self {
        let numentries = leaf_hash_numentries(bs) as usize;
        let numchunks = leaf_numchunks(bs) as usize;
        let hash_off = 48;
        let chunk_off = hash_off + 2 * numentries;
        let need = chunk_off + 24 * numchunks;
        assert!(block.len() >= need, "leaf block too small for bs={bs}");
        let header = ZapLeafHeader::from_bytes(&block[..48]);
        let mut hash = Vec::with_capacity(numentries);
        for i in 0..numentries {
            let o = hash_off + i * 2;
            hash.push(u16::from_le_bytes([block[o], block[o + 1]]));
        }
        let mut chunks = Vec::with_capacity(numchunks);
        for i in 0..numchunks {
            let o = chunk_off + i * 24;
            chunks.push(Chunk::from_bytes(&block[o..o + 24]));
        }
        Self {
            header,
            hash,
            chunks,
            bs,
        }
    }

    /// Serialize the leaf back to a `2^bs`-byte block (header + hash + chunks).
    #[must_use]
    pub fn to_block(&self) -> Vec<u8> {
        let blocksize = self.block_size() as usize;
        let mut out = Vec::with_capacity(blocksize);
        out.extend_from_slice(&self.header.to_bytes());
        for h in &self.hash {
            out.extend_from_slice(&h.to_le_bytes());
        }
        for c in &self.chunks {
            out.extend_from_slice(&c.to_bytes());
        }
        out
    }

    // ── geometry ──────────────────────────────────────────────────────

    /// The leaf's hash bucket for `h` (C `LEAF_HASH`).
    ///
    /// `(NUMENTRIES - 1) & (h >> (64 - HASH_SHIFT - prefix_len))`.
    #[must_use]
    pub fn leaf_hash(&self, h: u64) -> usize {
        let numentries = self.hash.len() as u64;
        let shift = 64u64 - (self.bs - 5) as u64 - self.header.lh_prefix_len as u64;
        (numentries - 1) as usize & (h >> shift) as usize
    }

    // ── chunk allocator (C `zap_leaf_chunk_alloc` / `_free`) ──────────

    /// Allocate a free chunk (C `zap_leaf_chunk_alloc`).
    ///
    /// # Panics
    ///
    /// If the leaf is out of free chunks.
    pub fn chunk_alloc(&mut self) -> u16 {
        assert!(self.header.lh_nfree > 0, "leaf out of free chunks");
        let chunk = self.header.lh_freelist;
        assert!(
            (chunk as u32) < self.num_chunks(),
            "freelist chunk out of range"
        );
        let next = self.chunks[chunk as usize]
            .as_free()
            .expect("freelist chunk not free")
            .lf_next;
        self.header.lh_freelist = next;
        self.header.lh_nfree -= 1;
        chunk
    }

    /// Free a chunk to the head of the free list (C `zap_leaf_chunk_free`).
    pub fn chunk_free(&mut self, chunk: u16) {
        assert!(
            (chunk as u32) < self.num_chunks(),
            "freed chunk out of range"
        );
        let next = self.header.lh_freelist;
        let fr = ChunkFree {
            lf_type: ZAP_CHUNK_FREE,
            lf_pad: [0u8; 21],
            lf_next: next,
        };
        self.chunks[chunk as usize] = Chunk::Free(fr);
        self.header.lh_freelist = chunk;
        self.header.lh_nfree += 1;
    }

    // ── array chunks (C `zap_leaf_array_*`) ───────────────────────────

    /// Create an array chain holding `numints` integers of `intlen` bytes,
    /// reading them (native order) from `buf` and encoding them **big-endian**
    /// on disk (C `zap_leaf_array_create`).
    pub fn array_create(&mut self, buf: &[u8], intlen: u8, numints: u64) -> u16 {
        let intlen = intlen as usize;
        let total = intlen * numints as usize;
        assert!(
            total <= ZAP_MAXVALUELEN as usize,
            "array exceeds ZAP_MAXVALUELEN"
        );
        // Read every integer (native order).
        let mut ints: Vec<u64> = Vec::with_capacity(numints as usize);
        let mut off = 0;
        while off < total {
            let slice = &buf[off..off + intlen];
            ints.push(ldv(slice, intlen));
            off += intlen;
        }
        // Encode the integers big-endian into a flat byte stream.
        let mut stream: Vec<u8> = Vec::with_capacity(total);
        for v in &ints {
            for k in (0..intlen).rev() {
                stream.push((v >> (k * 8)) as u8);
            }
        }
        // Lay the stream across 21-byte chunks.
        let nchunks = (total + ZAP_LEAF_ARRAY_BYTES - 1) / ZAP_LEAF_ARRAY_BYTES;
        let mut ids: Vec<u16> = Vec::with_capacity(nchunks);
        for _ in 0..nchunks {
            ids.push(self.chunk_alloc());
        }
        for (i, &c) in ids.iter().enumerate() {
            let start = i * ZAP_LEAF_ARRAY_BYTES;
            let end = (start + ZAP_LEAF_ARRAY_BYTES).min(total);
            let mut a = ChunkArray {
                la_type: ZAP_CHUNK_ARRAY,
                la_array: [0u8; 21],
                la_next: CHAIN_END,
            };
            for (j, b) in stream[start..end].iter().enumerate() {
                a.la_array[j] = *b;
            }
            if i + 1 < ids.len() {
                a.la_next = ids[i + 1];
            }
            self.chunks[c as usize] = Chunk::Array(a);
        }
        ids[0]
    }

    /// Copy an array chain from this leaf to `nl` (C `zap_leaf_array_copy`).
    pub fn array_copy(&self, chunk: u16, nl: &mut Leaf) -> u16 {
        let mut src: Vec<[u8; 21]> = Vec::new();
        let mut c = chunk;
        loop {
            let a = self.chunks[c as usize]
                .as_array()
                .expect("array chunk not array");
            src.push(a.la_array);
            if a.la_next == CHAIN_END {
                break;
            }
            c = a.la_next;
        }
        let mut new_ids: Vec<u16> = Vec::with_capacity(src.len());
        for _ in 0..src.len() {
            new_ids.push(nl.chunk_alloc());
        }
        for (i, &nc) in new_ids.iter().enumerate() {
            let mut na = ChunkArray {
                la_type: ZAP_CHUNK_ARRAY,
                la_array: src[i],
                la_next: CHAIN_END,
            };
            if i + 1 < new_ids.len() {
                na.la_next = new_ids[i + 1];
            }
            nl.chunks[nc as usize] = Chunk::Array(na);
        }
        new_ids[0]
    }

    /// Free an array chain, appending its chunks to the free-list tail to keep
    /// the freelist ordered (C `zap_leaf_array_free`).
    pub fn array_free(&mut self, chunk: u16) {
        let oldfree = self.header.lh_freelist;
        let mut c = chunk;
        let mut first = true;
        loop {
            let next = self.chunks[c as usize]
                .as_array()
                .expect("array chunk not array")
                .la_next;
            let at_tail = next == CHAIN_END;
            let fr = ChunkFree {
                lf_type: ZAP_CHUNK_FREE,
                lf_pad: [0u8; 21],
                lf_next: if at_tail { oldfree } else { next },
            };
            self.chunks[c as usize] = Chunk::Free(fr);
            self.header.lh_nfree += 1;
            if first {
                self.header.lh_freelist = c;
                first = false;
            }
            if at_tail {
                break;
            }
            c = next;
        }
    }

    /// Read `numints` integers of `intlen` bytes (encoded big-endian on disk)
    /// from an array chain, returning them as a native byte buffer
    /// (C `zap_leaf_array_read`).
    #[must_use]
    pub fn array_read(&self, chunk: u16, intlen: u8, numints: u64) -> Vec<u8> {
        let intlen = intlen as usize;
        let mut out = Vec::with_capacity(intlen * numints as usize);
        let mut byten = 0usize;
        let mut value = 0u64;
        let mut c = chunk;
        let mut remaining = numints as usize;
        while remaining > 0 {
            let a = self.chunks[c as usize]
                .as_array()
                .expect("array chunk not array");
            for &b in a.la_array.iter() {
                value = (value << 8) | b as u64;
                byten += 1;
                if byten == intlen {
                    let mut tmp = [0u8; 8];
                    stv(value, intlen, &mut tmp);
                    out.extend_from_slice(&tmp[..intlen]);
                    byten = 0;
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
            c = a.la_next;
        }
        out
    }

    /// The stored value as a single `u64` (the MVP's value shape: intlen 8,
    /// one integer).
    #[must_use]
    pub fn array_read_u64(&self, chunk: u16) -> u64 {
        let bytes = self.array_read(chunk, 8, 1);
        u64::from_le_bytes(bytes.try_into().expect("exactly 8 bytes"))
    }

    /// True if the array chain (read back as native bytes) equals `key`
    /// (C `zap_leaf_array_match`, the exact-match fast path).
    #[must_use]
    pub fn array_match(&self, key: &[u8], intlen: u8, chunk: u16, numints: u64) -> bool {
        let stored = self.array_read(chunk, intlen, numints);
        stored == key
    }

    // ── cd assignment (C `zap_entry_create`, the unsorted path) ───────

    /// The lowest collision differentiator in `h`'s chain not yet used
    /// (C `zap_entry_create`'s `ZAP_NEED_CD` search, the unsorted form that is
    /// correct regardless of chain order).
    #[must_use]
    pub fn find_unused_cd(&self, h: u64) -> u32 {
        let bucket = self.leaf_hash(h);
        let mut cd = 0u32;
        loop {
            let mut in_use = false;
            let mut c = self.hash[bucket];
            while c != CHAIN_END {
                let e = self.chunks[c as usize]
                    .as_entry()
                    .expect("hash chain chunk not entry");
                if e.le_hash == h && e.le_cd == cd {
                    in_use = true;
                    break;
                }
                c = e.le_next;
            }
            if !in_use {
                return cd;
            }
            cd += 1;
            if cd == ZAP_NEED_CD {
                return ZAP_NEED_CD; // collision-differentiator exhaustion
            }
        }
    }

    // ── entry ops (C `zap_leaf_lookup` / `zap_entry_*`) ───────────────

    /// Find the entry for hash `h` whose name matches `key` (C
    /// `zap_leaf_lookup`). `key` is the stored form (a NUL-terminated string,
    /// or the native u64 key bytes); `intlen` is the key's integer size.
    #[must_use]
    pub fn lookup(&self, h: u64, key: &[u8], intlen: u8) -> Option<EntryLoc> {
        let bucket = self.leaf_hash(h);
        let mut c = self.hash[bucket];
        let mut prev = CHAIN_END;
        while c != CHAIN_END {
            let e = self.chunks[c as usize]
                .as_entry()
                .unwrap_or_else(|| {
                    eprintln!(
                        "[K9DBG] Leaf::lookup PANIC h={h:#x} bucket={bucket} chain_pos c={c} chunk.ty={} key.len={} intlen={} header={{bt={:#x} magic={:#x} nfree={} nentries={} prefix={:#x} plen={} fl={}}}",
                        self.chunks[c as usize].ty(),
                        key.len(),
                        intlen,
                        self.header.lh_block_type,
                        self.header.lh_magic,
                        self.header.lh_nfree,
                        self.header.lh_nentries,
                        self.header.lh_prefix,
                        self.header.lh_prefix_len,
                        self.header.lh_freelist
                    );
                    panic!("hash chain chunk not entry")
                });
            if e.le_hash == h
                && self.array_match(key, intlen, e.le_name_chunk, e.le_name_numints as u64)
            {
                return Some(EntryLoc {
                    hash: h,
                    cd: e.le_cd,
                    chunk: c,
                    bucket: bucket as u16,
                    prev,
                    name_numints: e.le_name_numints as u64,
                    value_intlen: e.le_value_intlen,
                    value_numints: e.le_value_numints as u64,
                });
            }
            prev = c;
            c = e.le_next;
        }
        None
    }

    /// The value of a located entry as a single `u64` (C `zap_entry_read`,
    /// the u64-value form) — the entry's value must be exactly 8 bytes.
    ///
    /// Reads the value array chained from the entry's `le_value_chunk`
    /// (the entry chunk itself is a `ZAP_CHUNK_ENTRY`, not an array).
    #[must_use]
    pub fn entry_value(&self, loc: &EntryLoc) -> u64 {
        let le = self.chunks[loc.chunk as usize]
            .as_entry()
            .expect("entry chunk not entry");
        self.array_read_u64(le.le_value_chunk)
    }

    /// The stored value of a located entry as its full byte sequence (C
    /// `zap_entry_read`, the multi-integer form): the entry's
    /// `value_intlen × value_numints` bytes, in native order.
    #[must_use]
    pub fn entry_value_bytes(&self, loc: &EntryLoc) -> Vec<u8> {
        let le = self.chunks[loc.chunk as usize]
            .as_entry()
            .expect("entry chunk not entry");
        self.array_read(
            le.le_value_chunk,
            le.le_value_intlen,
            le.le_value_numints as u64,
        )
    }

    /// Overwrite the value of a located entry (C `zap_entry_update`):
    /// `value` is stored as `value_numints` integers of `value_intlen` bytes
    /// (1/2/4/8), so a resize up may consume more array chunks than the old
    /// value held.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the new value needs more array chunks than
    ///   the old one and the leaf has no free chunks to spare;
    /// - [`Error::InvalidArgument`] — the value shape is inconsistent.
    pub fn entry_update(
        &mut self,
        loc: &EntryLoc,
        value: &[u8],
        value_intlen: u8,
        value_numints: u64,
    ) -> OxideResult<()> {
        let value_len = value.len() as u64;
        if value_len != value_intlen as u64 * value_numints
            || !matches!(value_intlen, 1 | 2 | 4 | 8)
        {
            return Err(Error::InvalidArgument);
        }
        let le = *self.chunks[loc.chunk as usize]
            .as_entry()
            .expect("entry chunk not entry");
        let old_chunks = leaf_array_nchunks(le.le_value_intlen as u64 * le.le_value_numints as u64);
        let new_chunks = leaf_array_nchunks(value_len);
        if new_chunks > old_chunks && (self.header.lh_nfree as u64) < new_chunks - old_chunks {
            return Err(Error::NoSpaceLeft);
        }
        self.array_free(le.le_value_chunk);
        let vc = self.array_create(value, value_intlen, value_numints);
        let mut new_le = le;
        new_le.le_value_chunk = vc;
        new_le.le_value_numints = value_numints as u16;
        new_le.le_value_intlen = value_intlen;
        self.chunks[loc.chunk as usize] = Chunk::Entry(new_le);
        Ok(())
    }

    /// Remove a located entry, freeing its value, name, and entry chunk
    /// (C `zap_entry_remove`).
    pub fn entry_remove(&mut self, loc: &EntryLoc) {
        // Copy the entry out (it is `Copy`) so we don't hold a borrow into
        // `self.chunks` while we mutate the table below.
        let le = *self.chunks[loc.chunk as usize]
            .as_entry()
            .expect("entry chunk not entry");
        let next = le.le_next;
        if loc.prev == CHAIN_END {
            self.hash[loc.bucket as usize] = next;
        } else {
            let mut pe = *self.chunks[loc.prev as usize]
                .as_entry()
                .expect("prev chunk not entry");
            pe.le_next = next;
            self.chunks[loc.prev as usize] = Chunk::Entry(pe);
        }
        // Free in the opposite order to allocation to reduce fragmentation.
        self.array_free(le.le_value_chunk);
        self.array_free(le.le_name_chunk);
        self.chunk_free(loc.chunk);
        self.header.lh_nentries -= 1;
    }

    /// Create a new entry for hash `h`, name `name` (`name_numints` integers
    /// of `intlen` bytes), and a `value` of `value_numints` integers of
    /// `value_intlen` bytes (C `zap_entry_create`).
    ///
    /// `cd` is the collision differentiator, or [`ZAP_NEED_CD`] to assign the
    /// lowest unused one.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the leaf is too small / out of free chunks
    ///   (the C `E2BIG` / `EAGAIN`);
    /// - [`Error::InvalidArgument`] — the entry is structurally too large, or
    ///   the value shape is inconsistent.
    pub fn entry_create(
        &mut self,
        h: u64,
        name: &[u8],
        intlen: u8,
        name_numints: u64,
        value: &[u8],
        value_intlen: u8,
        value_numints: u64,
        cd: u32,
    ) -> OxideResult<EntryLoc> {
        let value_len = value.len() as u64;
        if value_len != value_intlen as u64 * value_numints
            || !matches!(value_intlen, 1 | 2 | 4 | 8)
        {
            return Err(Error::InvalidArgument);
        }
        let numchunks =
            1 + leaf_array_nchunks(intlen as u64 * name_numints) + leaf_array_nchunks(value_len);
        if numchunks > self.num_chunks() as u64 {
            return Err(Error::InvalidArgument);
        }
        let mut cd = cd;
        if cd == ZAP_NEED_CD {
            cd = self.find_unused_cd(h);
            if cd == ZAP_NEED_CD {
                return Err(Error::NoSpaceLeft);
            }
        }
        if self.header.lh_nfree < numchunks as u16 {
            return Err(Error::NoSpaceLeft);
        }

        let chunk = self.chunk_alloc();
        let name_chunk = self.array_create(name, intlen, name_numints);
        let value_chunk = self.array_create(value, value_intlen, value_numints);
        let le = ChunkEntry {
            le_type: ZAP_CHUNK_ENTRY,
            le_value_intlen: value_intlen,
            le_next: CHAIN_END,
            le_name_chunk: name_chunk,
            le_name_numints: name_numints as u16,
            le_value_chunk: value_chunk,
            le_value_numints: value_numints as u16,
            le_cd: cd,
            le_hash: h,
        };
        self.rehash_entry(&le, chunk);
        self.header.lh_nentries += 1;

        let bucket = self.leaf_hash(h) as u16;
        // Recover the previous-in-chain slot (C returns the exact `chunkp`).
        let mut c = self.hash[bucket as usize];
        let mut prev = CHAIN_END;
        while c != CHAIN_END {
            let e = self.chunks[c as usize]
                .as_entry()
                .expect("hash chain chunk not entry");
            if c == chunk {
                break;
            }
            prev = c;
            c = e.le_next;
        }
        Ok(EntryLoc {
            hash: h,
            cd,
            chunk,
            bucket,
            prev,
            name_numints,
            value_intlen,
            value_numints,
        })
    }

    // ── chaining / transfer / split (C `zap_leaf_rehash_entry` /
    //    `zap_leaf_transfer_entry` / `zap_leaf_split`) ─────────────────

    /// Link `entry` (already at `chunks[entry]`) into its hash chain, keeping
    /// the chain sorted by `cd` (C `zap_leaf_rehash_entry`).
    pub fn rehash_entry(&mut self, le: &ChunkEntry, entry: u16) {
        let bucket = self.leaf_hash(le.le_hash);
        let mut pos = self.hash[bucket];
        let mut prev: u16 = CHAIN_END;
        while pos != CHAIN_END {
            let e = self.chunks[pos as usize]
                .as_entry()
                .expect("hash chain chunk not entry");
            if e.le_cd > le.le_cd {
                break;
            }
            prev = pos;
            pos = e.le_next;
        }
        let mut new_le = *le;
        new_le.le_next = pos;
        if prev == CHAIN_END {
            self.hash[bucket] = entry;
        } else {
            let mut pe = *self.chunks[prev as usize]
                .as_entry()
                .expect("prev chunk not entry");
            pe.le_next = entry;
            self.chunks[prev as usize] = Chunk::Entry(pe);
        }
        self.chunks[entry as usize] = Chunk::Entry(new_le);
    }

    /// Copy an entry (and its name / value arrays) from this leaf to `nl`,
    /// freeing it from this one (C `zap_leaf_transfer_entry`).
    pub fn transfer_entry(&mut self, entry: u16, nl: &mut Leaf) {
        let le = *self.chunks[entry as usize]
            .as_entry()
            .expect("entry chunk not entry");
        let nchunk = nl.chunk_alloc();
        let mut nle = le;
        nle.le_name_chunk = self.array_copy(le.le_name_chunk, nl);
        nle.le_value_chunk = self.array_copy(le.le_value_chunk, nl);
        nl.chunks[nchunk as usize] = Chunk::Entry(nle);
        nl.rehash_entry(&nle, nchunk);

        // Free from the old leaf, in the opposite order to reduce fragmentation.
        self.array_free(le.le_value_chunk);
        self.array_free(le.le_name_chunk);
        self.chunk_free(entry);
        self.header.lh_nentries -= 1;
        nl.header.lh_nentries += 1;
    }

    /// Split this leaf into `nl` (which must be a fresh leaf): extend the
    /// prefix by one bit, move the entries whose new bit is set to `nl`, and
    /// rehash the rest (C `zap_leaf_split`).
    pub fn split(&mut self, nl: &mut Leaf, sort: bool) {
        let bit = 64 - 1 - self.header.lh_prefix_len as u32;
        self.header.lh_prefix <<= 1;
        self.header.lh_prefix_len += 1;
        nl.header.lh_prefix = self.header.lh_prefix | 1;
        nl.header.lh_prefix_len = self.header.lh_prefix_len;

        // Break the existing hash chains; reinsert below.
        for h in self.hash.iter_mut() {
            *h = CHAIN_END;
        }
        if sort {
            self.header.lh_flags |= ZLF_ENTRIES_CDSORTED;
        }

        // Collect the entry chunks first (transfer / rehash mutate the leaf).
        let entries: Vec<u16> = (0..self.num_chunks() as u16)
            .filter(|&i| self.chunks[i as usize].ty() == ZAP_CHUNK_ENTRY)
            .collect();
        for &i in &entries {
            let le = *self.chunks[i as usize]
                .as_entry()
                .expect("entry chunk not entry");
            if le.le_hash & (1u64 << bit) != 0 {
                self.transfer_entry(i, nl);
            } else {
                self.rehash_entry(&le, i);
            }
        }
    }

    /// Iterate every entry in this leaf (for the cursor).
    ///
    /// Yields `(hash, cd, name_bytes, value)`.
    pub fn iter_entries<'l>(&'l self) -> impl Iterator<Item = (u64, u32, Vec<u8>, u64)> + 'l {
        (0..self.num_chunks() as u16).filter_map(move |i| {
            let c = &self.chunks[i as usize];
            let e = c.as_entry()?;
            let name = self.array_read(e.le_name_chunk, 1, e.le_name_numints as u64);
            let value = self.array_read_u64(e.le_value_chunk);
            Some((e.le_hash, e.le_cd, name, value))
        })
    }

    /// The number of live entries (C `lh_nentries`).
    #[must_use]
    pub fn nentries(&self) -> u16 {
        self.header.lh_nentries
    }
}

/// Read a native `intlen`-byte integer from `buf` (C `ldv`).
fn ldv(buf: &[u8], intlen: usize) -> u64 {
    match intlen {
        1 => buf[0] as u64,
        2 => u16::from_le_bytes([buf[0], buf[1]]) as u64,
        4 => u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as u64,
        8 => u64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]),
        _ => panic!("bad int len {intlen}"),
    }
}

/// Write a `u64` to `out` as a native `intlen`-byte integer (C `stv`).
fn stv(value: u64, intlen: usize, out: &mut [u8]) {
    match intlen {
        1 => out[0] = value as u8,
        2 => out[..2].copy_from_slice(&(value as u16).to_le_bytes()),
        4 => out[..4].copy_from_slice(&(value as u32).to_le_bytes()),
        8 => out[..8].copy_from_slice(&value.to_le_bytes()),
        _ => panic!("bad int len {intlen}"),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests (PLAN §6: the leaf oracle)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const BS: u32 = 9; // 512-byte leaf
    const SALT: u64 = 0x1234567890;

    fn name_bytes(name: &str) -> Vec<u8> {
        let mut v = name.as_bytes().to_vec();
        v.push(0);
        v
    }

    fn hash_name(name: &str) -> u64 {
        crate::zap::hash::zap_hash_str(name.as_bytes(), SALT, 0)
    }

    /// NUL-terminate a byte name (the stored key form, matching `name_bytes`).
    fn with_nul(name: &[u8]) -> Vec<u8> {
        let mut v = name.to_vec();
        v.push(0);
        v
    }

    /// A fresh leaf with a few entries, round-tripped through a block.
    fn populated_leaf() -> (Leaf, HashMap<String, u64>) {
        let mut l = Leaf::new(BS, false);
        let mut oracle: HashMap<String, u64> = HashMap::new();
        for (i, (name, val)) in [("alpha", 10u64), ("beta", 20), ("gamma", 30), ("delta", 40)]
            .into_iter()
            .enumerate()
        {
            let _ = i;
            let nb = name_bytes(name);
            let h = hash_name(name);
            l.entry_create(
                h,
                &nb,
                1,
                nb.len() as u64,
                &val.to_le_bytes(),
                8,
                1,
                ZAP_NEED_CD,
            )
            .unwrap();
            oracle.insert(name.to_string(), val);
        }
        (l, oracle)
    }

    #[test]
    fn geometry_is_consistent_at_512() {
        let l = Leaf::new(BS, false);
        assert_eq!(l.num_chunks(), leaf_numchunks(BS));
        assert_eq!(l.hash.len(), leaf_hash_numentries(BS) as usize);
        assert_eq!(l.chunks.len(), leaf_numchunks(BS) as usize);
        assert_eq!(l.nentries(), 0);
        assert_eq!(l.header.lh_nfree, l.num_chunks() as u16);
        assert_eq!(l.to_block().len(), (1 << BS) as usize);
    }

    #[test]
    fn serialize_roundtrip_preserves_entries() {
        let (l, oracle) = populated_leaf();
        let block = l.to_block();
        let l2 = Leaf::from_block(&block, BS);
        assert_eq!(l2.nentries(), oracle.len() as u16);
        for (name, val) in &oracle {
            let nb = name_bytes(name);
            let loc = l2.lookup(hash_name(name), &nb, 1).expect("entry present");
            assert_eq!(l2.entry_value(&loc), *val, "value for {name}");
        }
    }

    #[test]
    fn lookup_missing_is_none() {
        let (l, _) = populated_leaf();
        let nb = name_bytes("nope");
        assert!(l.lookup(hash_name("nope"), &nb, 1).is_none());
    }

    #[test]
    fn update_changes_the_value() {
        let (mut l, mut oracle) = populated_leaf();
        let nb = name_bytes("alpha");
        let loc = l.lookup(hash_name("alpha"), &nb, 1).unwrap();
        l.entry_update(&loc, &999u64.to_le_bytes(), 8, 1).unwrap();
        assert_eq!(l.entry_value(&loc), 999);
        oracle.insert("alpha".to_string(), 999);
        for (name, val) in &oracle {
            let nb = name_bytes(name);
            let loc = l.lookup(hash_name(name), &nb, 1).unwrap();
            assert_eq!(l.entry_value(&loc), *val);
        }
    }

    #[test]
    fn remove_frees_and_unlinks() {
        let (mut l, mut oracle) = populated_leaf();
        let before = l.header.lh_nfree;
        let nb = name_bytes("alpha");
        let loc = l.lookup(hash_name("alpha"), &nb, 1).unwrap();
        l.entry_remove(&loc);
        oracle.remove("alpha");
        assert_eq!(l.nentries(), oracle.len() as u16);
        // The entry's chunk (1) + name (1) + value (1) = 3 chunks freed.
        assert_eq!(l.header.lh_nfree, before + 3);
        assert!(l.lookup(hash_name("alpha"), &nb, 1).is_none());
        // The rest are still intact.
        for (name, val) in &oracle {
            let nb = name_bytes(name);
            let loc = l.lookup(hash_name(name), &nb, 1).unwrap();
            assert_eq!(l.entry_value(&loc), *val);
        }
    }

    /// Two names verified to collide under `SALT` (both mask to
    /// `0x119dd19000000000`). Sequential short names are structurally
    /// collision-free under this salt, so a fixed pair is used; the collision
    /// is asserted below so a hash change fails loudly.
    const COL_A: &[u8] = b"pHZR8Hf[";
    const COL_B: &[u8] = b"0hPZLP;]";

    #[test]
    fn collisions_get_distinct_cd_and_both_resolve() {
        assert_eq!(
            crate::zap::hash::zap_hash_str(COL_A, SALT, 0),
            crate::zap::hash::zap_hash_str(COL_B, SALT, 0),
            "the test pair must collide"
        );
        let mut l = Leaf::new(BS, false);
        for (name, value) in [(COL_A, 1u64), (COL_B, 2)] {
            let nb = with_nul(name);
            let h = crate::zap::hash::zap_hash_str(name, SALT, 0);
            let loc = l
                .entry_create(
                    h,
                    &nb,
                    1,
                    nb.len() as u64,
                    &value.to_le_bytes(),
                    8,
                    1,
                    ZAP_NEED_CD,
                )
                .unwrap();
            assert!(loc.cd < ZAP_NEED_CD);
        }
        let ha = crate::zap::hash::zap_hash_str(COL_A, SALT, 0);
        let hb = crate::zap::hash::zap_hash_str(COL_B, SALT, 0);
        let la = l.lookup(ha, &with_nul(COL_A), 1).unwrap();
        let lb = l.lookup(hb, &with_nul(COL_B), 1).unwrap();
        assert_ne!(la.cd, lb.cd, "colliding entries must differ in cd");
        assert_eq!(l.entry_value(&la), 1);
        assert_eq!(l.entry_value(&lb), 2);
    }

    #[test]
    fn split_moves_half_and_rehashes() {
        // Fill a leaf to capacity, then split; every entry must survive and be
        // findable in exactly one of the two leaves.
        let mut l = Leaf::new(BS, false);
        let mut oracle: HashMap<String, u64> = HashMap::new();
        let mut added = 0u64;
        let mut i = 0u64;
        while added < 6 {
            let name = format!("k{i}");
            let nb = name_bytes(&name);
            let h = hash_name(&name);
            match l.entry_create(
                h,
                &nb,
                1,
                nb.len() as u64,
                &i.to_le_bytes(),
                8,
                1,
                ZAP_NEED_CD,
            ) {
                Ok(_) => {
                    oracle.insert(name, i);
                    added += 1;
                }
                Err(_) => break, // full
            }
            i += 1;
        }
        assert!(added >= 3, "should be able to add several entries");

        let mut nl = Leaf::new(BS, false);
        l.split(&mut nl, false);
        assert_eq!(l.header.lh_prefix_len, 1);
        assert_eq!(nl.header.lh_prefix_len, 1);
        assert_eq!(nl.header.lh_prefix, l.header.lh_prefix | 1);
        assert_eq!(
            l.nentries() as u64 + nl.nentries() as u64,
            oracle.len() as u64
        );

        for (name, _val) in &oracle {
            let nb = name_bytes(name);
            let h = hash_name(name);
            let found = l.lookup(h, &nb, 1).is_some() || nl.lookup(h, &nb, 1).is_some();
            assert!(found, "entry {name} lost after split");
        }
    }

    #[test]
    fn long_names_span_multiple_array_chunks() {
        let mut l = Leaf::new(BS, false);
        let name = "a".repeat(53); // 54 bytes incl NUL → 3 array chunks
        let nb = name_bytes(&name);
        let h = hash_name(&name);
        let loc = l
            .entry_create(
                h,
                &nb,
                1,
                nb.len() as u64,
                &7u64.to_le_bytes(),
                8,
                1,
                ZAP_NEED_CD,
            )
            .expect("53-byte name must fit a 512-byte leaf");
        assert_eq!(l.entry_value(&loc), 7);
        // Round-trip preserves the long name.
        let block = l.to_block();
        let l2 = Leaf::from_block(&block, BS);
        let loc2 = l2.lookup(h, &nb, 1).expect("long name survives round-trip");
        assert_eq!(l2.entry_value(&loc2), 7);
    }

    #[test]
    fn entry_with_multinteger_value_roundtrips() {
        // A 12-byte value is stored as three 4-byte integers on disk (the
        // golden U10 shape), and an update may resize it back to one u64.
        let mut l = Leaf::new(BS, false);
        let nb = name_bytes("prop");
        let h = hash_name("prop");
        let value: Vec<u8> = (0..12u8).collect();
        let loc = l
            .entry_create(h, &nb, 1, nb.len() as u64, &value, 4, 3, ZAP_NEED_CD)
            .unwrap();
        assert_eq!(loc.value_intlen, 4);
        assert_eq!(loc.value_numints, 3);
        assert_eq!(l.entry_value_bytes(&loc), value);
        // The on-disk shape survives a block round-trip.
        let block = l.to_block();
        let mut l2 = Leaf::from_block(&block, BS);
        let loc2 = l2.lookup(h, &nb, 1).expect("entry survives round-trip");
        assert_eq!(loc2.value_intlen, 4, "le_value_intlen on disk");
        assert_eq!(loc2.value_numints, 3, "le_value_numints on disk");
        assert_eq!(l2.entry_value_bytes(&loc2), value);
        // A resize down to a single u64 (intlen 8) also round-trips.
        let v8 = 0x1122_3344_5566_7788u64.to_le_bytes();
        l2.entry_update(&loc2, &v8, 8, 1).unwrap();
        let loc3 = l2.lookup(h, &nb, 1).unwrap();
        assert_eq!(loc3.value_intlen, 8);
        assert_eq!(loc3.value_numints, 1);
        assert_eq!(l2.entry_value_bytes(&loc3), v8);
        assert_eq!(l2.entry_value(&loc3), 0x1122_3344_5566_7788);
        // A bad value shape is rejected.
        let mut l3 = Leaf::new(BS, false);
        assert_eq!(
            l3.entry_create(h, &nb, 1, nb.len() as u64, &[0u8; 3], 4, 1, ZAP_NEED_CD),
            Err(Error::InvalidArgument),
            "3 bytes is not a multiple of its intlen"
        );
    }

    #[test]
    fn array_create_read_are_inverses_for_various_intlens() {
        let mut l = Leaf::new(BS, false);
        // intlen 8, one int
        let v: u64 = 0x0102_0304_0506_0708;
        let c = l.array_create(&v.to_le_bytes(), 8, 1);
        assert_eq!(l.array_read(c, 8, 1), v.to_le_bytes());
        // intlen 1, several ints
        let bytes: Vec<u8> = (0..30u8).collect();
        let c2 = l.array_create(&bytes, 1, bytes.len() as u64);
        assert_eq!(l.array_read(c2, 1, bytes.len() as u64), bytes);
        // intlen 2
        let words: Vec<u16> = vec![0xAABB, 0xCCDD, 0xEEFF];
        let flat: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let c3 = l.array_create(&flat, 2, words.len() as u64);
        assert_eq!(l.array_read(c3, 2, words.len() as u64), flat);
    }
}
