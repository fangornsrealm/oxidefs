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
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if the leaf is out of free chunks, or
    /// [`Error::Corrupt`] if the freelist head is corrupt (a missing or
    /// non-free chunk) — reported rather than panicked (a panic in kernel
    /// context is an oops).
    pub fn chunk_alloc(&mut self) -> OxideResult<u16> {
        if self.header.lh_nfree == 0 {
            log::error!("zap: leaf out of free chunks");
            return Err(Error::NoSpaceLeft);
        }
        let chunk = self.header.lh_freelist;
        let Some(f) = self.chunks.get(chunk as usize).and_then(Chunk::as_free) else {
            log::error!(
                "zap: freelist head chunk {chunk} is missing or not a free chunk (corrupt leaf)"
            );
            return Err(Error::Corrupt);
        };
        let next = f.lf_next;
        self.header.lh_freelist = next;
        self.header.lh_nfree -= 1;
        Ok(chunk)
    }

    /// Free a chunk to the head of the free list (C `zap_leaf_chunk_free`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the chunk index is out of range (a corrupt
    /// caller-supplied index) — reported rather than panicked.
    pub fn chunk_free(&mut self, chunk: u16) -> OxideResult<()> {
        if (chunk as u32) >= self.num_chunks() {
            log::error!("zap: freeing chunk {chunk} out of range (corrupt leaf)");
            return Err(Error::Corrupt);
        }
        let next = self.header.lh_freelist;
        let fr = ChunkFree {
            lf_type: ZAP_CHUNK_FREE,
            lf_pad: [0u8; 21],
            lf_next: next,
        };
        self.chunks[chunk as usize] = Chunk::Free(fr);
        self.header.lh_freelist = chunk;
        self.header.lh_nfree += 1;
        Ok(())
    }

    // ── array chunks (C `zap_leaf_array_*`) ───────────────────────────

    /// Create an array chain holding `numints` integers of `intlen` bytes,
    /// reading them (native order) from `buf` and encoding them **big-endian**
    /// on disk (C `zap_leaf_array_create`).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for an inconsistent shape (an `intlen`
    /// other than 1/2/4/8, a `buf` shorter than the array, or an array over
    /// `ZAP_MAXVALUELEN`) — reported rather than panicked (a panic in kernel
    /// context is an oops).
    pub fn array_create(&mut self, buf: &[u8], intlen: u8, numints: u64) -> OxideResult<u16> {
        let intlen = intlen as usize;
        if !matches!(intlen, 1 | 2 | 4 | 8) {
            return Err(Error::InvalidArgument);
        }
        let total = intlen * numints as usize;
        if total > ZAP_MAXVALUELEN as usize {
            return Err(Error::InvalidArgument);
        }
        if buf.len() < total {
            return Err(Error::InvalidArgument);
        }
        // Read every integer (native order).
        let mut ints: Vec<u64> = Vec::with_capacity(numints as usize);
        let mut off = 0;
        while off < total {
            let Some(v) = ldv(&buf[off..off + intlen], intlen) else {
                return Err(Error::InvalidArgument);
            };
            ints.push(v);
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
            ids.push(self.chunk_alloc()?);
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
        Ok(ids[0])
    }

    /// Copy an array chain from this leaf to `nl` (C `zap_leaf_array_copy`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the source chain is corrupt (a missing or
    /// non-array chunk, or a cycle), or [`Error::NoSpaceLeft`] if `nl` is out
    /// of free chunks — reported rather than panicked or looped on.
    pub fn array_copy(&self, chunk: u16, nl: &mut Leaf) -> OxideResult<u16> {
        let mut src: Vec<[u8; 21]> = Vec::new();
        // A legitimate chain never revisits a chunk; a revisit is a cycle
        // (corrupt `la_next` data) — detect it instead of looping forever.
        let mut visited = vec![false; self.chunks.len()];
        let mut c = chunk;
        loop {
            let Some(a) = self.chunks.get(c as usize).and_then(Chunk::as_array) else {
                log::error!("zap: array chain chunk {c} is missing or not an array (corrupt leaf)");
                return Err(Error::Corrupt);
            };
            if visited[c as usize] {
                log::error!("zap: array chain revisited chunk {c} — a cycle (corrupt leaf)");
                return Err(Error::Corrupt);
            }
            visited[c as usize] = true;
            src.push(a.la_array);
            if a.la_next == CHAIN_END {
                break;
            }
            c = a.la_next;
        }
        let mut new_ids: Vec<u16> = Vec::with_capacity(src.len());
        for _ in 0..src.len() {
            new_ids.push(nl.chunk_alloc()?);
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
        Ok(new_ids[0])
    }

    /// Free an array chain, appending its chunks to the free-list tail to keep
    /// the freelist ordered (C `zap_leaf_array_free`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the chain is corrupt (a missing or non-array
    /// chunk, or a cycle) — reported rather than panicked or looped on.
    pub fn array_free(&mut self, chunk: u16) -> OxideResult<()> {
        let oldfree = self.header.lh_freelist;
        // A legitimate chain never revisits a chunk; a revisit is a cycle
        // (corrupt `la_next` data) — detect it instead of looping forever.
        let mut visited = vec![false; self.chunks.len()];
        let mut c = chunk;
        let mut first = true;
        loop {
            let Some(a) = self.chunks.get(c as usize).and_then(Chunk::as_array) else {
                log::error!("zap: array chain chunk {c} is missing or not an array (corrupt leaf)");
                return Err(Error::Corrupt);
            };
            if visited[c as usize] {
                log::error!("zap: array chain revisited chunk {c} — a cycle (corrupt leaf)");
                return Err(Error::Corrupt);
            }
            visited[c as usize] = true;
            let next = a.la_next;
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
        Ok(())
    }

    /// Read `numints` integers of `intlen` bytes (encoded big-endian on disk)
    /// from an array chain, returning them as a native byte buffer
    /// (C `zap_leaf_array_read`).
    ///
    /// # Errors
    ///
    /// Corrupt leaf data is reported as [`Error::Corrupt`] and logged — an
    /// `intlen` other than 1/2/4/8 (C only ever creates one of those), a
    /// chain chunk that is missing or not an array, or a chain that
    /// revisits a chunk (a cycle) — never a panic (a kernel oops) or an
    /// infinite loop (a lockup).
    pub fn array_read(&self, chunk: u16, intlen: u8, numints: u64) -> OxideResult<Vec<u8>> {
        let intlen = intlen as usize;
        if !matches!(intlen, 1 | 2 | 4 | 8) {
            log::error!(
                "zap: leaf array read with corrupt intlen {intlen} (only 1/2/4/8 are valid)"
            );
            return Err(Error::Corrupt);
        }
        let mut out = Vec::with_capacity(intlen * numints as usize);
        let mut byten = 0usize;
        let mut value = 0u64;
        let mut c = chunk;
        let mut remaining = numints as usize;
        // A legitimate chain never revisits a chunk; a revisit is a cycle
        // (corrupt `la_next` data). Detect it on first revisit rather than
        // looping — a re-read cycle could otherwise serve a long value out
        // of the repeated chunk (silent corruption), and an undetected
        // cycle hangs in kernel context.
        let mut visited = vec![false; self.chunks.len()];
        while remaining > 0 {
            let Some(a) = self.chunks.get(c as usize).and_then(Chunk::as_array) else {
                log::error!(
                    "zap: leaf array chain chunk {c} is missing or not an array (corrupt leaf)"
                );
                return Err(Error::Corrupt);
            };
            if visited[c as usize] {
                log::error!("zap: leaf array chain revisited chunk {c} — a cycle (corrupt leaf)");
                return Err(Error::Corrupt);
            }
            visited[c as usize] = true;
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
        Ok(out)
    }

    /// The stored value as a single `u64` (the MVP's value shape: intlen 8,
    /// one integer).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the value array chain is corrupt (a broken
    /// chain or a chunk that is not an array) — never a panic.
    pub fn array_read_u64(&self, chunk: u16) -> OxideResult<u64> {
        let bytes = self.array_read(chunk, 8, 1)?;
        Ok(u64::from_le_bytes(
            bytes.as_slice().try_into().map_err(|_| Error::Corrupt)?,
        ))
    }

    /// True if the array chain (read back as native bytes) equals `key`
    /// (C `zap_leaf_array_match`, the exact-match fast path).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the array chain is corrupt — never a panic.
    pub fn array_match(
        &self,
        key: &[u8],
        intlen: u8,
        chunk: u16,
        numints: u64,
    ) -> OxideResult<bool> {
        let stored = self.array_read(chunk, intlen, numints)?;
        Ok(stored == key)
    }

    // ── cd assignment (C `zap_entry_create`, the unsorted path) ───────

    /// The lowest collision differentiator in `h`'s chain not yet used
    /// (C `zap_entry_create`'s `ZAP_NEED_CD` search, the unsorted form that is
    /// correct regardless of chain order).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the hash chain is corrupt (a pointer to a
    /// missing or non-entry chunk, or a cycle) — reported rather than
    /// panicked (a kernel oops) or looped on (a lockup).
    pub fn find_unused_cd(&self, h: u64) -> OxideResult<u32> {
        let bucket = self.leaf_hash(h);
        let mut cd = 0u32;
        loop {
            let mut in_use = false;
            // A legitimate chain never revisits a chunk; a revisit is a
            // cycle (corrupt `le_next` data) — detect it instead of looping
            // forever. Fresh per walk: re-walking the same chain for the next
            // cd candidate is legitimate.
            let mut visited = vec![false; self.chunks.len()];
            let mut c = self.hash[bucket];
            while c != CHAIN_END {
                let Some(e) = self.chunks.get(c as usize).and_then(Chunk::as_entry) else {
                    log::error!(
                        "zap: hash chain chunk {c} is missing or not an entry (corrupt leaf)"
                    );
                    return Err(Error::Corrupt);
                };
                if visited[c as usize] {
                    log::error!("zap: hash chain revisited chunk {c} — a cycle (corrupt leaf)");
                    return Err(Error::Corrupt);
                }
                visited[c as usize] = true;
                if e.le_hash == h && e.le_cd == cd {
                    in_use = true;
                    break;
                }
                c = e.le_next;
            }
            if !in_use {
                return Ok(cd);
            }
            cd += 1;
            if cd == ZAP_NEED_CD {
                return Ok(ZAP_NEED_CD); // collision-differentiator exhaustion
            }
        }
    }

    // ── entry ops (C `zap_leaf_lookup` / `zap_entry_*`) ───────────────

    /// Find the entry for hash `h` whose stored name satisfies `matcher`
    /// (C `zap_leaf_lookup` with a custom compare — the `zap_match`
    /// `MT_NORMALIZE` path): `matcher` receives the entry's stored name
    /// bytes (a NUL-terminated string for string keys, or the native u64 key
    /// bytes) and answers whether it is the sought name (e.g. normalized
    /// equality). Corrupt-leaf semantics are the [`Self::lookup`] ones:
    /// out-of-bounds / cyclic / non-entry chains and unreadable name arrays
    /// are logged and treated as a miss, never a panic or a lockup.
    #[must_use]
    pub fn lookup_match(
        &self,
        h: u64,
        intlen: u8,
        matcher: &dyn Fn(&[u8]) -> bool,
    ) -> Option<EntryLoc> {
        self.lookup_match_impl(h, intlen, matcher)
    }

    /// Find the entry for hash `h` whose name matches `key` (C
    /// `zap_leaf_lookup`). `key` is the stored form (a NUL-terminated string,
    /// or the native u64 key bytes); `intlen` is the key's integer size.
    ///
    /// A corrupt leaf (bit-flip, torn write) can carry a chain pointer that
    /// is out of bounds, points at a non-entry chunk, or revisits a chunk
    /// (a cycle): each is reported to the log and treated as a miss
    /// (`None`) — never a panic (in kernel context a panic is a kernel oops)
    /// or an infinite loop (a lockup).
    #[must_use]
    pub fn lookup(&self, h: u64, key: &[u8], intlen: u8) -> Option<EntryLoc> {
        self.lookup_match_impl(h, intlen, &|s| s == key)
    }

    /// The shared hash-chain walk of [`Self::lookup`] / [`Self::lookup_match`]:
    /// the first entry in `h`'s chain whose stored name satisfies
    /// `match_name` (a corrupt leaf is a logged miss).
    fn lookup_match_impl<F: Fn(&[u8]) -> bool + ?Sized>(
        &self,
        h: u64,
        intlen: u8,
        match_name: &F,
    ) -> Option<EntryLoc> {
        let bucket = self.leaf_hash(h);
        let mut c = self.hash[bucket];
        let mut prev = CHAIN_END;
        // A legitimate chain never revisits a chunk; a revisit is a cycle
        // (corrupt `le_next` data) — detect it instead of looping forever.
        let mut visited = vec![false; self.chunks.len()];
        while c != CHAIN_END {
            let Some(chunk) = self.chunks.get(c as usize) else {
                log::error!(
                    "zap: leaf hash chain points at chunk {c} out of bounds (corrupt leaf)"
                );
                return None;
            };
            if visited[c as usize] {
                log::error!("zap: leaf hash chain revisited chunk {c} — a cycle (corrupt leaf)");
                return None;
            }
            visited[c as usize] = true;
            let Some(e) = chunk.as_entry() else {
                log::error!("zap: leaf hash chain chunk {c} is not an entry (corrupt leaf)");
                return None;
            };
            if e.le_hash == h {
                // A corrupt name array (an invalid on-disk `intlen`, a broken
                // chain) is reported to the log and treated as a miss —
                // never a panic (in kernel context a panic is a kernel oops).
                let stored =
                    match self.array_read(e.le_name_chunk, intlen, e.le_name_numints as u64) {
                        Ok(s) => s,
                        Err(err) => {
                            log::error!(
                                "zap: leaf entry {c} name compare failed: {err} (corrupt leaf)"
                            );
                            return None;
                        }
                    };
                if match_name(&stored) {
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
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the value array chain is corrupt — never a
    /// panic.
    pub fn entry_value(&self, loc: &EntryLoc) -> OxideResult<u64> {
        let Some(le) = self
            .chunks
            .get(loc.chunk as usize)
            .and_then(Chunk::as_entry)
        else {
            log::error!(
                "zap: entry chunk {} is missing or not an entry (corrupt leaf)",
                loc.chunk
            );
            return Err(Error::Corrupt);
        };
        self.array_read_u64(le.le_value_chunk)
    }

    /// The stored value of a located entry as its full byte sequence (C
    /// `zap_entry_read`, the multi-integer form): the entry's
    /// `value_intlen × value_numints` bytes, in native order.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the value shape is corrupt (an `intlen` other
    /// than 1/2/4/8, or a broken array chain) — never a panic.
    pub fn entry_value_bytes(&self, loc: &EntryLoc) -> OxideResult<Vec<u8>> {
        let Some(le) = self
            .chunks
            .get(loc.chunk as usize)
            .and_then(Chunk::as_entry)
        else {
            log::error!(
                "zap: entry chunk {} is missing or not an entry (corrupt leaf)",
                loc.chunk
            );
            return Err(Error::Corrupt);
        };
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
    /// - [`Error::InvalidArgument`] — the value shape is inconsistent;
    /// - [`Error::Corrupt`] — the located entry or its old value chain is
    ///   corrupt (a missing or non-entry chunk, a cycle).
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
        let Some(le) = self
            .chunks
            .get(loc.chunk as usize)
            .and_then(Chunk::as_entry)
        else {
            log::error!(
                "zap: entry chunk {} is missing or not an entry (corrupt leaf)",
                loc.chunk
            );
            return Err(Error::Corrupt);
        };
        let le = *le;
        let old_chunks = leaf_array_nchunks(le.le_value_intlen as u64 * le.le_value_numints as u64);
        let new_chunks = leaf_array_nchunks(value_len);
        if new_chunks > old_chunks && (self.header.lh_nfree as u64) < new_chunks - old_chunks {
            return Err(Error::NoSpaceLeft);
        }
        self.array_free(le.le_value_chunk)?;
        let vc = self.array_create(value, value_intlen, value_numints)?;
        let mut new_le = le;
        new_le.le_value_chunk = vc;
        new_le.le_value_numints = value_numints as u16;
        new_le.le_value_intlen = value_intlen;
        self.chunks[loc.chunk as usize] = Chunk::Entry(new_le);
        Ok(())
    }

    /// Remove a located entry, freeing its value, name, and entry chunk
    /// (C `zap_entry_remove`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the located entry, its prev chunk, or one of its
    /// arrays is corrupt (a missing or non-entry chunk, a cycle) — reported
    /// rather than panicked or looped on.
    pub fn entry_remove(&mut self, loc: &EntryLoc) -> OxideResult<()> {
        // Copy the entry out (it is `Copy`) so we don't hold a borrow into
        // `self.chunks` while we mutate the table below.
        let Some(le) = self
            .chunks
            .get(loc.chunk as usize)
            .and_then(Chunk::as_entry)
        else {
            log::error!(
                "zap: entry chunk {} is missing or not an entry (corrupt leaf)",
                loc.chunk
            );
            return Err(Error::Corrupt);
        };
        let le = *le;
        let next = le.le_next;
        if loc.prev == CHAIN_END {
            if loc.bucket as usize >= self.hash.len() {
                log::error!(
                    "zap: entry bucket {} is out of range (corrupt leaf)",
                    loc.bucket
                );
                return Err(Error::Corrupt);
            }
            self.hash[loc.bucket as usize] = next;
        } else {
            let Some(pe) = self.chunks.get(loc.prev as usize).and_then(Chunk::as_entry) else {
                log::error!(
                    "zap: prev chain chunk {} is missing or not an entry (corrupt leaf)",
                    loc.prev
                );
                return Err(Error::Corrupt);
            };
            let mut pe = *pe;
            pe.le_next = next;
            self.chunks[loc.prev as usize] = Chunk::Entry(pe);
        }
        // Free in the opposite order to allocation to reduce fragmentation.
        self.array_free(le.le_value_chunk)?;
        self.array_free(le.le_name_chunk)?;
        self.chunk_free(loc.chunk)?;
        self.header.lh_nentries -= 1;
        Ok(())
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
            cd = self.find_unused_cd(h)?;
            if cd == ZAP_NEED_CD {
                return Err(Error::NoSpaceLeft);
            }
        }
        if self.header.lh_nfree < numchunks as u16 {
            return Err(Error::NoSpaceLeft);
        }

        let chunk = self.chunk_alloc()?;
        let name_chunk = self.array_create(name, intlen, name_numints)?;
        let value_chunk = self.array_create(value, value_intlen, value_numints)?;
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
        self.rehash_entry(&le, chunk)?;
        self.header.lh_nentries += 1;

        let bucket = self.leaf_hash(h) as u16;
        // Recover the previous-in-chain slot (C returns the exact `chunkp`).
        // The chain was just mutated by `rehash_entry`, so this is expected
        // to succeed; report corruption rather than panic if it does not.
        let mut c = self.hash[bucket as usize];
        let mut prev = CHAIN_END;
        let mut found = false;
        let mut visited = vec![false; self.chunks.len()];
        while c != CHAIN_END {
            let Some(e) = self.chunks.get(c as usize).and_then(Chunk::as_entry) else {
                log::error!("zap: chain chunk {c} is missing or not an entry (corrupt leaf)");
                return Err(Error::Corrupt);
            };
            if visited[c as usize] {
                log::error!("zap: chain revisited chunk {c} — a cycle (corrupt leaf)");
                return Err(Error::Corrupt);
            }
            visited[c as usize] = true;
            if c == chunk {
                found = true;
                break;
            }
            prev = c;
            c = e.le_next;
        }
        if !found {
            log::error!(
                "zap: newly created entry chunk {chunk} not found in its chain (corrupt leaf)"
            );
            return Err(Error::Corrupt);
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
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the hash chain is corrupt (a missing or
    /// non-entry chunk, or a cycle) — reported rather than panicked or
    /// looped on.
    pub fn rehash_entry(&mut self, le: &ChunkEntry, entry: u16) -> OxideResult<()> {
        if (entry as u32) >= self.num_chunks() {
            log::error!("zap: entry chunk {entry} out of range (corrupt leaf)");
            return Err(Error::Corrupt);
        }
        let bucket = self.leaf_hash(le.le_hash);
        let mut pos = self.hash[bucket];
        let mut prev: u16 = CHAIN_END;
        // A legitimate chain never revisits a chunk; a revisit is a cycle
        // (corrupt `le_next` data) — detect it instead of looping forever.
        let mut visited = vec![false; self.chunks.len()];
        while pos != CHAIN_END {
            let Some(e) = self.chunks.get(pos as usize).and_then(Chunk::as_entry) else {
                log::error!(
                    "zap: hash chain chunk {pos} is missing or not an entry (corrupt leaf)"
                );
                return Err(Error::Corrupt);
            };
            if visited[pos as usize] {
                log::error!("zap: hash chain revisited chunk {pos} — a cycle (corrupt leaf)");
                return Err(Error::Corrupt);
            }
            visited[pos as usize] = true;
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
            let Some(pe) = self.chunks.get(prev as usize).and_then(Chunk::as_entry) else {
                log::error!(
                    "zap: prev chain chunk {prev} is missing or not an entry (corrupt leaf)"
                );
                return Err(Error::Corrupt);
            };
            let mut pe = *pe;
            pe.le_next = entry;
            self.chunks[prev as usize] = Chunk::Entry(pe);
        }
        self.chunks[entry as usize] = Chunk::Entry(new_le);
        Ok(())
    }

    /// Copy an entry (and its name / value arrays) from this leaf to `nl`,
    /// freeing it from this one (C `zap_leaf_transfer_entry`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if the entry or one of its arrays is corrupt, or
    /// [`Error::NoSpaceLeft`] if `nl` is out of free chunks — reported rather
    /// than panicked or looped on.
    pub fn transfer_entry(&mut self, entry: u16, nl: &mut Leaf) -> OxideResult<()> {
        let Some(le) = self.chunks.get(entry as usize).and_then(Chunk::as_entry) else {
            log::error!("zap: entry chunk {entry} is missing or not an entry (corrupt leaf)");
            return Err(Error::Corrupt);
        };
        let le = *le;
        let nchunk = nl.chunk_alloc()?;
        let mut nle = le;
        nle.le_name_chunk = self.array_copy(le.le_name_chunk, nl)?;
        nle.le_value_chunk = self.array_copy(le.le_value_chunk, nl)?;
        nl.chunks[nchunk as usize] = Chunk::Entry(nle);
        nl.rehash_entry(&nle, nchunk)?;

        // Free from the old leaf, in the opposite order to reduce fragmentation.
        self.array_free(le.le_value_chunk)?;
        self.array_free(le.le_name_chunk)?;
        self.chunk_free(entry)?;
        self.header.lh_nentries -= 1;
        nl.header.lh_nentries += 1;
        Ok(())
    }

    /// Split this leaf into `nl` (which must be a fresh leaf): extend the
    /// prefix by one bit, move the entries whose new bit is set to `nl`, and
    /// rehash the rest (C `zap_leaf_split`).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if an entry or hash chain is corrupt — reported
    /// rather than panicked or looped on.
    pub fn split(&mut self, nl: &mut Leaf, sort: bool) -> OxideResult<()> {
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
            let Some(le) = self.chunks.get(i as usize).and_then(Chunk::as_entry) else {
                log::error!("zap: entry chunk {i} is missing or not an entry (corrupt leaf)");
                return Err(Error::Corrupt);
            };
            let le = *le;
            if le.le_hash & (1u64 << bit) != 0 {
                self.transfer_entry(i, nl)?;
            } else {
                self.rehash_entry(&le, i)?;
            }
        }
        Ok(())
    }

    /// Iterate every entry in this leaf (for the cursor).
    ///
    /// Yields `(hash, cd, name_bytes, value)`; a corrupt entry (an invalid
    /// on-disk `intlen`, a broken array chain) yields `Err(Error::Corrupt)`
    /// rather than panicking.
    pub fn iter_entries<'l>(
        &'l self,
    ) -> impl Iterator<Item = OxideResult<(u64, u32, Vec<u8>, u64)>> + 'l {
        (0..self.num_chunks() as u16).filter_map(move |i| {
            let c = &self.chunks[i as usize];
            let e = c.as_entry()?;
            Some(
                self.array_read(e.le_name_chunk, 1, e.le_name_numints as u64)
                    .and_then(|name| {
                        self.array_read_u64(e.le_value_chunk)
                            .map(|value| (e.le_hash, e.le_cd, name, value))
                    }),
            )
        })
    }

    /// The number of live entries (C `lh_nentries`).
    #[must_use]
    pub fn nentries(&self) -> u16 {
        self.header.lh_nentries
    }
}

/// Read a native `intlen`-byte integer from `buf` (C `ldv`).
///
/// Total, as C's is: its `default:` treats every length other than 1/2/4 as
/// an 8-byte read, so an invalid `intlen` cannot panic (a panic in kernel
/// context is an oops). `None` if `buf` is shorter than the integer — C
/// would read past the buffer there; we must not.
#[must_use]
fn ldv(buf: &[u8], intlen: usize) -> Option<u64> {
    let width = match intlen {
        1 | 2 | 4 => intlen,
        _ => 8, // C `default:`
    };
    let b = buf.get(..width)?;
    Some(match width {
        1 => b[0] as u64,
        2 => u16::from_le_bytes([b[0], b[1]]) as u64,
        4 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as u64,
        _ => u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
    })
}

/// Write a `u64` to `out` as a native `intlen`-byte integer (C `stv`).
///
/// Total, as C's is: its `default:` writes 8 bytes for every length other
/// than 1/2/4, so an invalid `intlen` cannot panic (a panic in kernel
/// context is an oops); bytes beyond `out` are left untouched.
fn stv(value: u64, intlen: usize, out: &mut [u8]) {
    let width = match intlen {
        1 | 2 | 4 => intlen,
        _ => 8, // C `default:`
    };
    match width {
        1 => {
            if let Some(b) = out.get_mut(0) {
                *b = value as u8;
            }
        }
        2 => {
            if let Some(s) = out.get_mut(..2) {
                s.copy_from_slice(&(value as u16).to_le_bytes());
            }
        }
        4 => {
            if let Some(s) = out.get_mut(..4) {
                s.copy_from_slice(&(value as u32).to_le_bytes());
            }
        }
        _ => {
            if let Some(s) = out.get_mut(..8) {
                s.copy_from_slice(&value.to_le_bytes());
            }
        }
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
            assert_eq!(l2.entry_value(&loc).unwrap(), *val, "value for {name}");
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
        assert_eq!(l.entry_value(&loc).unwrap(), 999);
        oracle.insert("alpha".to_string(), 999);
        for (name, val) in &oracle {
            let nb = name_bytes(name);
            let loc = l.lookup(hash_name(name), &nb, 1).unwrap();
            assert_eq!(l.entry_value(&loc).unwrap(), *val);
        }
    }

    #[test]
    fn remove_frees_and_unlinks() {
        let (mut l, mut oracle) = populated_leaf();
        let before = l.header.lh_nfree;
        let nb = name_bytes("alpha");
        let loc = l.lookup(hash_name("alpha"), &nb, 1).unwrap();
        l.entry_remove(&loc).unwrap();
        oracle.remove("alpha");
        assert_eq!(l.nentries(), oracle.len() as u16);
        // The entry's chunk (1) + name (1) + value (1) = 3 chunks freed.
        assert_eq!(l.header.lh_nfree, before + 3);
        assert!(l.lookup(hash_name("alpha"), &nb, 1).is_none());
        // The rest are still intact.
        for (name, val) in &oracle {
            let nb = name_bytes(name);
            let loc = l.lookup(hash_name(name), &nb, 1).unwrap();
            assert_eq!(l.entry_value(&loc).unwrap(), *val);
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
        assert_eq!(l.entry_value(&la).unwrap(), 1);
        assert_eq!(l.entry_value(&lb).unwrap(), 2);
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
        l.split(&mut nl, false).unwrap();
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
        assert_eq!(l.entry_value(&loc).unwrap(), 7);
        // Round-trip preserves the long name.
        let block = l.to_block();
        let l2 = Leaf::from_block(&block, BS);
        let loc2 = l2.lookup(h, &nb, 1).expect("long name survives round-trip");
        assert_eq!(l2.entry_value(&loc2).unwrap(), 7);
    }

    /// `lookup_match` finds an entry by a non-exact predicate where the
    /// exact `lookup` misses (the `zap_match` `MT_NORMALIZE` path): the
    /// stored precomposed name is matched via its normalized equality with
    /// the decomposed query.
    #[test]
    fn lookup_match_finds_where_exact_lookup_misses() {
        use crate::zap::micro::cstr_prefix;
        use crate::zap::norm::{zap_normalize, NFC};
        let mut l = Leaf::new(BS, false);
        let stored = with_nul(b"caf\xc3\xa9"); // "café" + NUL
        let norm = zap_normalize(NFC as u64, b"cafe\xcc\x81").unwrap();
        let h = crate::zap::hash::zap_hash_str(&norm, SALT, 0);
        l.entry_create(
            h,
            &stored,
            1,
            stored.len() as u64,
            &7u64.to_le_bytes(),
            8,
            1,
            ZAP_NEED_CD,
        )
        .unwrap();
        // The exact compare misses: the stored bytes are not the query bytes.
        assert!(l.lookup(h, &with_nul(b"cafe\xcc\x81"), 1).is_none());
        // The normalized predicate hits.
        let matcher = |s: &[u8]| {
            zap_normalize(NFC as u64, s)
                .map(|n| cstr_prefix(&n) == cstr_prefix(&norm))
                .unwrap_or(false)
        };
        let loc = l.lookup_match(h, 1, &matcher).expect("normalized match");
        assert_eq!(l.entry_value(&loc).unwrap(), 7);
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
        assert_eq!(l.entry_value_bytes(&loc).unwrap(), value);
        // The on-disk shape survives a block round-trip.
        let block = l.to_block();
        let mut l2 = Leaf::from_block(&block, BS);
        let loc2 = l2.lookup(h, &nb, 1).expect("entry survives round-trip");
        assert_eq!(loc2.value_intlen, 4, "le_value_intlen on disk");
        assert_eq!(loc2.value_numints, 3, "le_value_numints on disk");
        assert_eq!(l2.entry_value_bytes(&loc2).unwrap(), value);
        // A resize down to a single u64 (intlen 8) also round-trips.
        let v8 = 0x1122_3344_5566_7788u64.to_le_bytes();
        l2.entry_update(&loc2, &v8, 8, 1).unwrap();
        let loc3 = l2.lookup(h, &nb, 1).unwrap();
        assert_eq!(loc3.value_intlen, 8);
        assert_eq!(loc3.value_numints, 1);
        assert_eq!(l2.entry_value_bytes(&loc3).unwrap(), v8);
        assert_eq!(l2.entry_value(&loc3).unwrap(), 0x1122_3344_5566_7788);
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
        let c = l.array_create(&v.to_le_bytes(), 8, 1).unwrap();
        assert_eq!(l.array_read(c, 8, 1).unwrap(), v.to_le_bytes());
        // intlen 1, several ints
        let bytes: Vec<u8> = (0..30u8).collect();
        let c2 = l.array_create(&bytes, 1, bytes.len() as u64).unwrap();
        assert_eq!(l.array_read(c2, 1, bytes.len() as u64).unwrap(), bytes);
        // intlen 2
        let words: Vec<u16> = vec![0xAABB, 0xCCDD, 0xEEFF];
        let flat: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let c3 = l.array_create(&flat, 2, words.len() as u64).unwrap();
        assert_eq!(l.array_read(c3, 2, words.len() as u64).unwrap(), flat);
    }

    /// A corrupt on-disk `intlen` (only 1/2/4/8 are legal — C only ever
    /// creates one of those) must be reported as `Error::Corrupt` and
    /// logged, never a panic (a panic in kernel context is an oops).
    #[test]
    fn corrupt_value_intlen_is_corrupt_not_panic() {
        let mut l = Leaf::new(BS, false);
        let name = "c";
        let nb = name_bytes(name);
        let loc = l
            .entry_create(
                hash_name(name),
                &nb,
                1,
                nb.len() as u64,
                &[7u8; 8],
                8,
                1,
                ZAP_NEED_CD,
            )
            .unwrap();
        // Corrupt the entry's stored value integer length.
        if let Chunk::Entry(e) = &mut l.chunks[loc.chunk as usize] {
            e.le_value_intlen = 3; // illegal: only 1/2/4/8 exist
        }
        // Every read path reports corruption — none panic.
        assert_eq!(
            l.entry_value_bytes(&loc),
            Err(Error::Corrupt),
            "the corrupt stored intlen is a corruption error"
        );
        assert!(
            matches!(l.array_read(loc.chunk, 3, 1), Err(Error::Corrupt)),
            "an illegal intlen argument is a corruption error"
        );
        // And a short buffer on the write path is an argument error, not a
        // panic (C would read past the buffer there).
        assert_eq!(
            l.array_create(&[1u8; 2], 8, 1),
            Err(Error::InvalidArgument),
            "a short buffer is rejected, not read past"
        );
    }

    /// A corrupt array chain (a chunk pointing at itself, or an out-of-range
    /// head) must terminate as `Error::Corrupt` — never an infinite loop (a
    /// hang in kernel context is a lockup) or a panic (an oops).
    #[test]
    fn corrupt_array_chain_is_corrupt_not_hang() {
        let mut l = Leaf::new(BS, false);
        let name = "cyc";
        let nb = name_bytes(name);
        // The value needs several array chunks (each holds 21 bytes), so
        // the reader must follow the head's `la_next` — where the cycle
        // is.
        let loc = l
            .entry_create(
                hash_name(name),
                &nb,
                1,
                nb.len() as u64,
                &[7u8; 64],
                8,
                8,
                ZAP_NEED_CD,
            )
            .unwrap();
        let e = *l.chunks[loc.chunk as usize].as_entry().unwrap();
        // Corrupt the head of the value's array chain to point at itself
        // (a cycle).
        let head = e.le_value_chunk;
        if let Chunk::Array(a) = &mut l.chunks[head as usize] {
            a.la_next = head; // head cycles on itself
        }
        assert_eq!(
            l.array_read(e.le_value_chunk, 8, 8),
            Err(Error::Corrupt),
            "a cyclic chain is corrupt, not an infinite loop"
        );
        // A chain head beyond the leaf's chunk table.
        assert_eq!(
            l.array_read(u16::MAX, 8, 1),
            Err(Error::Corrupt),
            "an out-of-range chain chunk is corrupt, not a panic"
        );
    }

    /// A corrupt freelist head (the count says a chunk is free, the chunk
    /// says it is not) must be reported, never panicked (a panic in kernel
    /// context is an oops).
    #[test]
    fn corrupt_freelist_head_is_error_not_panic() {
        let mut l = Leaf::new(BS, false);
        assert!(l.header.lh_nfree > 0, "a fresh leaf has free chunks");
        let head = l.header.lh_freelist;
        assert!(
            (head as u32) < l.num_chunks(),
            "a fresh leaf's freelist head is in range"
        );
        // Overwrite the freelist head with an array chunk.
        l.chunks[head as usize] = Chunk::Array(ChunkArray {
            la_type: ZAP_CHUNK_ARRAY,
            la_array: [0u8; 21],
            la_next: CHAIN_END,
        });
        assert_eq!(
            l.chunk_alloc(),
            Err(Error::Corrupt),
            "a freelist head that is not a free chunk is corrupt"
        );
    }

    /// A hash-chain cycle (`le_next` pointing back at an ancestor) must be
    /// reported — a miss for `lookup`, `Error::Corrupt` for cd assignment —
    /// never an infinite loop (a hang in kernel context is a lockup).
    #[test]
    fn corrupt_hash_chain_cycle_is_miss_not_hang() {
        let mut l = Leaf::new(BS, false);
        let name = "hc";
        let nb = name_bytes(name);
        let h = hash_name(name);
        let loc = l
            .entry_create(h, &nb, 1, nb.len() as u64, &[1u8; 8], 8, 1, ZAP_NEED_CD)
            .unwrap();
        // Corrupt the sole entry: a self-cycle, plus a wrong hash so the
        // reader must follow `le_next` into the cycle.
        if let Chunk::Entry(e) = &mut l.chunks[loc.chunk as usize] {
            e.le_next = loc.chunk;
            e.le_hash = 0xDEAD_BEEF;
        }
        assert!(
            l.lookup(h, &nb, 1).is_none(),
            "a hash-chain cycle must be a miss, not a hang"
        );
        assert_eq!(
            l.find_unused_cd(h),
            Err(Error::Corrupt),
            "a hash-chain cycle is corrupt for cd assignment, not a hang"
        );
    }
}
