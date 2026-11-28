//! # `sa` — the engine (the C `sa_os_t` / `sa_handle_t`)
//!
//! The in-memory SA engine over the DMU: the attribute table + layouts + the
//! index tabs (`SaOs`), and one object's bonus/spill buffers + their index
//! tabs (`SaHandle`). Drives the existing `Objset` bonus/spill and the `Zap`
//! registry/layout/master ZAPs, all within one pool.
//!
//! ## Ownership
//!
//! `SaOs` owns the pool (`sb: Option<DmuSuperblock>`). Every I/O op takes the
//! pool out, opens an `Objset` / `Zap` (both take the pool by value and
//! `close()` returns it), does the work, and restores the pool. The in-memory
//! SA state (attr table + layouts + idx tabs) lives in `SaOs`; the per-object
//! buffers live in the owned `SaHandle` (so many handles coexist and
//! `lookup` / `size` are pure `&self`).
//!
//! ## Read path
//!
//! [`SaOs::handle_get`] reads the bonus (and, if the dnode carries a spill
//! block, the spill block eagerly — §1.3 item 2), applies `sa_byteswap` if the
//! header is not in host order, and builds the index tab via `sa_attr_iter` +
//! `sa_build_idx_tab`. [`SaOs::lookup`] / [`SaOs::size`] are then pure copies
//! from the TOC (bonus first, then spill).
//!
//! ## Write path
//!
//! [`SaOs::update`] / [`SaOs::remove`] rebuild the object's SA state (the C
//! `sa_modify_attrs` → `sa_build_layouts`): compute the layout + sizes, split
//! the data into bonus / spill, `set_bonus` the in-bonus portion (bounded to
//! `dn_bonuslen`, minus the 128-byte spill slot when spilling), `write_spill`
//! the overflow, `sa_find_layout` (find or add the layout in the layout ZAP),
//! set the header, and rebuild the index tabs. `sa_attr_register_sync` runs
//! first when `need_attr_registration`.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the tables, no `RefCell`, `Send + Sync` (the
//! index tabs are owned / shared by value).

use alloc::collections::BTreeMap;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};

use crate::dmu::dnode::{dnode_flags, ot, zio_err, SPILL_BLKID};
use crate::dmu::objset::Objset;
use crate::dmu::phys::DN_OLD_MAX_BONUSLEN;
use crate::dmu::space::DmuSuperblock;
use crate::io::zio::ZioExecutor;
use crate::zap::core::{Zap, ZapIo};

use super::abi::{
    p2roundup, sa_bswap_data, sa_bswap_hdr, sa_hdr_magic, sa_hdr_size_bytes, sa_hdrsize_for_var,
    sa_layout_info_hash, sa_layout_num, sa_length, sa_lot_parse, sa_lot_serialize, sa_set_hdr,
    sa_set_length, SaAttrReg, SaBswapType, SA_HDR_FIXED_SIZE, SA_LEGACY_ATTRS,
    SA_LEGACY_ZPL_LAYOUT, SA_MAGIC, SA_SPILL_MAX, SA_SPILL_MIN, SA_SPILL_SLOT, SA_ZPL_ATTRS,
    SA_ZPL_LAYOUT,
};

/// The master ZAP's `SA_REGISTRY` key (C `SA_ATTR_REGISTRATION`).
const SA_REGISTRY: &[u8] = b"REGISTRY";
/// The master ZAP's `SA_LAYOUTS` key (C `SA_ATTR_LAYOUTS`).
const SA_LAYOUTS: &[u8] = b"LAYOUTS";

/// One entry in the attribute table, indexed by attr number (C
/// `sa_attr_table[]`, `sa_impl.h`).
#[derive(Debug, Clone)]
pub struct SaAttrTableEntry {
    /// The attribute's name (C `sa_name`).
    pub name: &'static str,
    /// The fixed length in bytes (`0` = variable-length).
    pub length: u16,
    /// The byteswap type.
    pub bswap: SaBswapType,
    /// The attr number (the table index).
    pub attr: u16,
    /// Whether the attr is registered (C `sa_registered`): the legacy 16 are
    /// always registered (never re-persisted); registry attrs are registered
    /// after `sa_attr_register_sync`.
    pub registered: bool,
}

/// One layout (the C `sa_lot_t`).
#[derive(Debug, Clone)]
pub struct SaLot {
    /// The layout number (C `lot_num`).
    pub lot_num: u64,
    /// The layout's attribute numbers in order (C `lot_attrs`).
    pub attrs: Vec<u16>,
    /// The number of variable-length attrs (C `lot_var_sizes`).
    pub var_sizes: u16,
    /// The in-memory dedup hash (C `lot_hash`).
    pub hash: u64,
    /// The index tabs for this layout (C `lot_idx_tab`), refcounted.
    pub idx_tabs: Vec<SaIdxTab>,
}

/// A table-of-contents: the per-attr offset (the C `sa_idx_tab_t`).
#[derive(Debug, Clone)]
pub struct SaIdxTab {
    /// The TOC entry for each attr number (C `sa_idx_tab[attr]`).
    pub offsets: Vec<u32>,
    /// The variable-length attrs' sizes (C `sa_variable_lengths`).
    pub variable_lengths: Vec<u16>,
    /// The layout number this tab was built for (C `sa_layout->lot_num`).
    pub layout: u64,
}

/// One object's SA state (the C `sa_handle_t` data portion, owned).
#[derive(Debug, Clone)]
pub struct SaHandle {
    /// The object id.
    pub objid: u64,
    /// The dnode's bonus type (C `dn_bonustype`).
    pub bonustype: u8,
    /// The bonus bytes, byteswapped to host order (C `sa_bonus`).
    pub bonus: Vec<u8>,
    /// The spill bytes, if present (C `sa_spill`).
    pub spill: Option<Vec<u8>>,
    /// The bonus's index tab.
    pub bonus_tab: SaIdxTab,
    /// The spill's index tab, if present.
    pub spill_tab: Option<SaIdxTab>,
    /// The dnode's bonus length (C `dn_bonuslen`).
    pub bonus_len: u16,
}

/// The SA context for one objset (the C `sa_os_t`, plus the pool it owns).
pub struct SaOs {
    /// The pool (moved out and restored around every I/O op — `Zap` / `Objset`
    /// both take it by value and `close()` returns it).
    sb: Option<DmuSuperblock>,
    /// The objset id (C: implicit in `objset_t *`).
    os_id: u64,
    /// SA master object (C `sa_master_obj`) — 0 if none.
    master_obj: u64,
    /// Registry ZAP object (C `sa_reg_attr_obj`) — 0 if none.
    reg_obj: u64,
    /// Layouts ZAP object (C `sa_layout_attr_obj`) — 0 if none.
    layout_obj: u64,
    /// Number of known attrs (C `sa_num_attrs`).
    num_attrs: u16,
    /// Attribute table, indexed by attr# (C `sa_attr_table`).
    attr_table: Vec<SaAttrTableEntry>,
    /// Layouts keyed by layout number (C `sa_layout_num_tree`).
    layouts: BTreeMap<u64, SaLot>,
    /// User name → attr# (C `sa_user_table`).
    user_table: Vec<u16>,
    /// The attr table needs registration (C `sa_need_attr_registration`).
    need_attr_registration: bool,
    /// Force every attr into the spill (C `sa_force_spill`).
    force_spill: bool,
    /// `setup` ran (C `os->os_sa != NULL`) — the idempotency gate.
    state_loaded: bool,
}

impl SaOs {
    // -- lifecycle ---------------------------------------------------------

    /// Create a `SaOs` with the baseline ZFS-ostype state: the 16 legacy ZPL
    /// attrs at indices 0–15, and layouts 0 (the ZPL layout) & 1 (dummy).
    /// Supports the ZNODE path alone (no I/O).
    ///
    /// # Arguments
    ///
    /// * `sb` – the pool superblock.
    /// * `os_id` – the objset id.
    pub fn new(sb: DmuSuperblock, os_id: u64) -> Self {
        let mut attr_table = Vec::with_capacity(16);
        for (i, reg) in SA_LEGACY_ATTRS.iter().enumerate() {
            attr_table.push(SaAttrTableEntry {
                name: reg.name,
                length: reg.length,
                bswap: reg.bswap,
                attr: i as u16,
                registered: true, // the legacy 16 are a fixed, always-known set
            });
        }
        // user_table[i] = attr number (the legacy 16, in order).
        let user_table: Vec<u16> = (0..SA_LEGACY_ATTRS.len() as u16).collect();
        let mut layouts = BTreeMap::new();
        let zpl_hash = sa_layout_info_hash(&SA_LEGACY_ZPL_LAYOUT);
        layouts.insert(
            0,
            SaLot {
                lot_num: 0,
                attrs: SA_LEGACY_ZPL_LAYOUT.to_vec(),
                var_sizes: 0,
                hash: zpl_hash,
                idx_tabs: Vec::new(),
            },
        );
        let dummy_hash = sa_layout_info_hash(&[]);
        layouts.insert(
            1,
            SaLot {
                lot_num: 1,
                attrs: Vec::new(),
                var_sizes: 0,
                hash: dummy_hash,
                idx_tabs: Vec::new(),
            },
        );
        Self {
            sb: Some(sb),
            os_id,
            master_obj: 0,
            reg_obj: 0,
            layout_obj: 0,
            num_attrs: 16,
            attr_table,
            layouts,
            user_table,
            need_attr_registration: false,
            force_spill: false,
            state_loaded: true,
        }
    }

    /// Attach the SA context to the objset, reading the existing master ZAP's
    /// registry + layouts (C `sa_setup`): idempotent via a `state_loaded` gate.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in the pool;
    /// - [`Error::Corrupt`] — the master ZAP is malformed.
    pub fn setup<E: ZioExecutor>(
        &mut self,
        master_obj: u64,
        reg_attrs: &[SaAttrReg],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        if self.state_loaded && self.master_obj != 0 {
            // Idempotent: already attached.
            return Ok(());
        }
        if master_obj == 0 {
            return Err(Error::InvalidArgument);
        }
        let sb = self.sb.take().ok_or(Error::Internal)?;
        // Open the master ZAP directly (no `Objset` needed — the `Zap` owns
        // the pool for the duration of the open). On a failure the pool is
        // dropped with the failed open (a substrate limitation), so the error
        // propagates directly.
        let mut master = Zap::open(sb, self.os_id, master_obj, io)?;
        let reg_obj = match master.lookup(SA_REGISTRY, io) {
            Ok(v) => v,
            Err(Error::NotFound) => 0,
            Err(e) => {
                let sb = master.close();
                self.sb = Some(*sb);
                return Err(e);
            }
        };
        let layout_obj = match master.lookup(SA_LAYOUTS, io) {
            Ok(v) => v,
            Err(Error::NotFound) => 0,
            Err(e) => {
                let sb = master.close();
                self.sb = Some(*sb);
                return Err(e);
            }
        };
        let sb = master.close();
        // Restore the sb and set the state.
        self.sb = Some(*sb);
        self.master_obj = master_obj;
        self.reg_obj = reg_obj;
        self.layout_obj = layout_obj;
        // Register the requested attrs (numbered at 16+).
        for reg in reg_attrs {
            if self.attr_table.iter().any(|e| e.name == reg.name) {
                continue; // already known
            }
            let attr = self.num_attrs;
            self.attr_table.push(SaAttrTableEntry {
                name: reg.name,
                length: reg.length,
                bswap: reg.bswap,
                attr,
                registered: false,
            });
            self.num_attrs += 1;
            self.user_table.push(attr);
            self.need_attr_registration = true;
        }
        // Fill them in from the persisted registry (C `sa_attr_table_setup`).
        self.load_registry(io)?;
        // Load the persisted layouts (C `sa_setup`'s layout-ZAP read).
        self.load_layouts(io)?;
        self.state_loaded = true;
        Ok(())
    }

    /// Create the master / registry / layout ZAPs (if not already created),
    /// register the attrs, and merge the state. For tests that build the SA
    /// path from scratch.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in the pool;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn create<E: ZioExecutor>(
        &mut self,
        reg_attrs: &[SaAttrReg],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        if self.master_obj != 0 {
            // Already created.
            return Ok(());
        }
        let sb = self.sb.take().ok_or(Error::Internal)?;
        // Step 1: claim the three object ids.
        let mut os = Objset::open(sb, io.arc, self.os_id, io.txg, io.executor)?;
        let master_obj = os.next_object();
        let reg_obj = os.next_object();
        let layout_obj = os.next_object();
        let sb = os.close();
        // Step 2: create the master ZAP + link the registry / layout ZAPs.
        let mut master = Zap::create_claim_typed(
            *sb,
            self.os_id,
            master_obj,
            1, // salt (non-zero)
            0, // normflags
            0, // flags
            ot::SA_MASTER_NODE,
            io,
        )?;
        master.update(SA_REGISTRY, reg_obj, io)?;
        master.update(SA_LAYOUTS, layout_obj, io)?;
        let sb = master.close();
        // Step 3: create the registry ZAP + register the attrs.
        let mut registry = Zap::create_claim_typed(
            *sb,
            self.os_id,
            reg_obj,
            1,
            0,
            0,
            ot::SA_ATTR_REGISTRATION,
            io,
        )?;
        for reg in reg_attrs {
            if self.attr_table.iter().any(|e| e.name == reg.name) {
                continue;
            }
            let attr = self.num_attrs;
            self.attr_table.push(SaAttrTableEntry {
                name: reg.name,
                length: reg.length,
                bswap: reg.bswap,
                attr,
                registered: false,
            });
            self.num_attrs += 1;
            self.user_table.push(attr);
            let value =
                super::abi::attr_encode(attr as u32, reg.length as u32, reg.bswap.to_u8() as u32);
            registry.update(reg.name.as_bytes(), value, io)?;
            self.need_attr_registration = false; // registered inline
        }
        let sb = registry.close();
        // Step 4: create the layout ZAP + persist the ZPL layout (layout 1,
        // the dummy, is in-memory only — a zero-attr value is below the ZAP
        // byte-value shape minimum).
        let mut layouts =
            Zap::create_claim_typed(*sb, self.os_id, layout_obj, 1, 0, 0, ot::SA_ATTR_LAYOUTS, io)?;
        layouts.update_bytes(b"0", &sa_lot_serialize(&SA_LEGACY_ZPL_LAYOUT), io)?;
        let sb = layouts.close();
        // Restore.
        self.sb = Some(*sb);
        self.master_obj = master_obj;
        self.reg_obj = reg_obj;
        self.layout_obj = layout_obj;
        self.state_loaded = true;
        Ok(())
    }

    /// Create the C ZPL SA state (spine #3 I1, C `sa_os_create` + the ZPL
    /// `sa_setup`, `module/zfs/zfs_sa.c`): the master / registry / layout
    /// ZAPs with the C dnode types, the full 22-attribute uppercase `ZPL_*`
    /// registry, and the 15-attribute ZPL layout persisted as layout **2** —
    /// byte-identical to the I0 golden's SA objects (`tests/parity/golden/
    /// i0_golden_data.dddd.txt`, objs 32 / 35 / 36).
    ///
    /// A separate path from the generic [`Self::create`] (the arbitrary-attr
    /// baseline the `sa` unit suite pins: the 16 lowercase legacy + caller
    /// attrs, the legacy layout at number 0): this replaces the baseline
    /// with the C ZPL state (the attr table becomes the 22 `SA_ZPL_ATTRS` at
    /// 0–21, all registered). In memory the layouts are the legacy (0 — the
    /// ZNODE read path resolves non-SA bonuses to lot 0) + the dummy (1) +
    /// the ZPL layout (2); the persisted layout ZAP carries only layout 2
    /// (C's dummy is in-memory only — a zero-attr value is below the ZAP
    /// byte-value shape minimum, and C never persists it).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in the pool;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn create_zpl<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<()> {
        if self.master_obj != 0 {
            // Already created.
            return Ok(());
        }
        // Establish the C ZPL baseline (replacing the generic legacy one).
        self.attr_table = SA_ZPL_ATTRS
            .iter()
            .enumerate()
            .map(|(i, reg)| SaAttrTableEntry {
                name: reg.name,
                length: reg.length,
                bswap: reg.bswap,
                attr: i as u16,
                registered: true,
            })
            .collect();
        self.num_attrs = SA_ZPL_ATTRS.len() as u16;
        self.user_table = (0..self.num_attrs).collect();
        // The ZPL layout at number 2 (C `sa_layout_add`'s first persisted
        // layout; 0 is `SA_NO_LAYOUT`, 1 the dummy). Its hash is the dedup
        // key a later `find_or_add_layout` matches on.
        let var_sizes = SA_ZPL_LAYOUT
            .iter()
            .filter(|a| SA_ZPL_ATTRS[**a as usize].length == 0)
            .count() as u16;
        self.layouts.insert(
            2,
            SaLot {
                lot_num: 2,
                attrs: SA_ZPL_LAYOUT.to_vec(),
                var_sizes,
                hash: sa_layout_info_hash(&SA_ZPL_LAYOUT),
                idx_tabs: Vec::new(),
            },
        );
        let sb = self.sb.take().ok_or(Error::Internal)?;
        // Step 1: claim the three object ids.
        let mut os = Objset::open(sb, io.arc, self.os_id, io.txg, io.executor)?;
        let master_obj = os.next_object();
        let reg_obj = os.next_object();
        let layout_obj = os.next_object();
        let sb = os.close();
        // Step 2: create the master ZAP + link the registry / layout ZAPs.
        let mut master = Zap::create_claim_typed(
            *sb,
            self.os_id,
            master_obj,
            1, // salt (non-zero)
            0, // normflags
            0, // flags
            ot::SA_MASTER_NODE,
            io,
        )?;
        master.update(SA_REGISTRY, reg_obj, io)?;
        master.update(SA_LAYOUTS, layout_obj, io)?;
        let sb = master.close();
        // Step 3: create the registry ZAP + register the full C ZPL table.
        let mut registry = Zap::create_claim_typed(
            *sb,
            self.os_id,
            reg_obj,
            1,
            0,
            0,
            ot::SA_ATTR_REGISTRATION,
            io,
        )?;
        for (i, reg) in SA_ZPL_ATTRS.iter().enumerate() {
            let value =
                super::abi::attr_encode(i as u32, reg.length as u32, reg.bswap.to_u8() as u32);
            registry.update(reg.name.as_bytes(), value, io)?;
        }
        let sb = registry.close();
        // Step 4: create the layout ZAP + persist the ZPL layout as layout 2
        // in its C form: a bare little-endian u16 array (C
        // `sa_add_layout_entry`'s `zap_update(…, 2, 15, attrs, …)` — an
        // explicit `intlen = 2`, which `update_bytes` cannot express and the
        // engine's count-prefix framing does not match). The byte-copy I0
        // golden's obj 36 carries the 14-attr variant (no `ZPL_PROJID`) —
        // content-based lot matching keeps the two surfaces compatible.
        let lot_bytes: Vec<u8> = SA_ZPL_LAYOUT.iter().flat_map(|a| a.to_le_bytes()).collect();
        let mut layouts =
            Zap::create_claim_typed(*sb, self.os_id, layout_obj, 1, 0, 0, ot::SA_ATTR_LAYOUTS, io)?;
        layouts.update_raw(b"2", &lot_bytes, 2, SA_ZPL_LAYOUT.len() as u64, io)?;
        let sb = layouts.close();
        // Restore.
        self.sb = Some(*sb);
        self.master_obj = master_obj;
        self.reg_obj = reg_obj;
        self.layout_obj = layout_obj;
        self.need_attr_registration = false; // all 22 registered inline
        self.state_loaded = true;
        Ok(())
    }

    /// Free the SA context (C `sa_tear_down`).
    pub fn tear_down(&mut self) {
        self.sb = None;
        self.master_obj = 0;
        self.reg_obj = 0;
        self.layout_obj = 0;
        self.attr_table.clear();
        self.layouts.clear();
        self.user_table.clear();
        self.num_attrs = 0;
        self.state_loaded = false;
    }

    /// Release the pool (the open/close hand-off, the inverse of the `Zap` /
    /// `Objset` open that every I/O op takes the pool through): take the
    /// superblock out so the caller can re-drive the pool (open the objset /
    /// the ZAPs directly — a byte-parity check, e.g.). The in-memory SA
    /// state (attr table, layouts, object ids) is retained.
    ///
    /// # Errors
    ///
    /// - [`Error::Internal`] — the pool is not held (`tear_down` ran).
    pub fn close(&mut self) -> OxideResult<DmuSuperblock> {
        self.sb.take().ok_or(Error::Internal)
    }

    /// Whether the SA context is enabled (C `sa_enabled` = `os->os_sa != NULL`).
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.state_loaded && self.sb.is_some()
    }

    /// The user name → attr# table (C `sa_user_table`).
    #[must_use]
    pub fn user_table(&self) -> &[u16] {
        &self.user_table
    }

    /// The SA master object id (0 if `create` / `setup` never ran).
    #[must_use]
    pub fn master_obj(&self) -> u64 {
        self.master_obj
    }

    /// The in-memory layouts (layout number → lot, C `sa_layout_num_tree`).
    #[must_use]
    pub fn layouts(&self) -> &BTreeMap<u64, SaLot> {
        &self.layouts
    }

    // -- read path ---------------------------------------------------------

    /// Get a handle for `objid` (C `sa_handle_get`): read the bonus (+ the
    /// spill block, eagerly, if present), byteswap to host order, and build
    /// the index tab.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::Corrupt`] — a malformed bonus / spill.
    pub fn handle_get<E: ZioExecutor>(
        &mut self,
        objid: u64,
        io: &ZapIo<E>,
    ) -> OxideResult<SaHandle> {
        let sb = self.sb.take().ok_or(Error::Internal)?;
        let mut os = Objset::open(sb, io.arc, self.os_id, io.txg, io.executor)?;
        let bonus = os.bonus(objid, io.arc, io.txg, io.executor)?;
        let dn = os.dnode(objid).ok_or(Error::NotFound)?;
        let dnp = dn.phys();
        let bonustype = dnp.dn_bonustype;
        let bonus_len = dnp.dn_bonuslen;
        let mut spill = None;
        if dnp.dn_flags & dnode_flags::SPILL_BLKPTR != 0 {
            let spill_bp = dnp.spill();
            let spill_data = io
                .arc
                .read(dn.bookmark(0, SPILL_BLKID), &spill_bp, io.txg, io.executor)
                .map_err(zio_err)?;
            spill = Some(spill_data);
        }
        let sb = os.close();
        // Build the index tabs (no I/O).
        let (bonus_tab, spill_tab) = self.build_idx_tabs(bonustype, &bonus, spill.as_deref())?;
        self.sb = Some(*sb);
        Ok(SaHandle {
            objid,
            bonustype,
            bonus,
            spill,
            bonus_tab,
            spill_tab,
            bonus_len,
        })
    }

    /// Look up `attr` in `hdl`, copying at most `out.len()` bytes (C
    /// `sa_lookup`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the attr is not present in the layout.
    pub fn lookup(&self, hdl: &SaHandle, attr: u16, out: &mut [u8]) -> OxideResult<()> {
        // Bonus first.
        if let Some((off, len)) = self.attr_info(attr, &hdl.bonus, &hdl.bonus_tab) {
            return self.copy_attr(&hdl.bonus, off, len, out);
        }
        // Then the spill.
        if let Some(spill) = &hdl.spill {
            if let Some(spill_tab) = &hdl.spill_tab {
                if let Some((off, len)) = self.attr_info(attr, spill, spill_tab) {
                    return self.copy_attr(spill, off, len, out);
                }
            }
        }
        Err(Error::NotFound)
    }

    /// Copy `len` bytes from `buf[off..]` into `out` (bounds-checked: a TOC
    /// entry pointing past the buffer end is corrupt — reported, not a panic).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — the TOC entry points outside the buffer.
    fn copy_attr(&self, buf: &[u8], off: u32, len: u16, out: &mut [u8]) -> OxideResult<()> {
        let copy = core::cmp::min(out.len(), len as usize);
        let src = buf
            .get(off as usize..off as usize + copy)
            .ok_or(Error::Corrupt)?;
        out[..copy].copy_from_slice(src);
        Ok(())
    }

    /// The length of `attr` in `hdl` (C `sa_size`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the attr is not present in the layout.
    pub fn size(&self, hdl: &SaHandle, attr: u16) -> OxideResult<u16> {
        if let Some((_off, len)) = self.attr_info(attr, &hdl.bonus, &hdl.bonus_tab) {
            return Ok(len);
        }
        if let Some(spill) = &hdl.spill {
            if let Some(spill_tab) = &hdl.spill_tab {
                if let Some((_off, len)) = self.attr_info(attr, spill, spill_tab) {
                    return Ok(len);
                }
            }
        }
        Err(Error::NotFound)
    }

    /// Byteswap the handle's bonus + spill (C `sa_byteswap`): the header
    /// (magic + layout-info + lengths) + each attr (per its registered bswap).
    pub fn sa_byteswap(&self, hdl: &mut SaHandle) {
        // Capture what the mutable borrows need before taking them.
        let bonustype = hdl.bonustype;
        let spill_tab = hdl.spill_tab.clone();
        // The bonus.
        if hdl.bonus.len() >= SA_HDR_FIXED_SIZE && sa_hdr_magic(&hdl.bonus) != SA_MAGIC {
            sa_bswap_hdr(&mut hdl.bonus);
            self.bswap_attrs(bonustype, &mut hdl.bonus, &hdl.bonus_tab);
        }
        // The spill.
        if let Some(spill) = hdl.spill.as_mut() {
            if spill.len() >= SA_HDR_FIXED_SIZE && sa_hdr_magic(spill) != SA_MAGIC {
                sa_bswap_hdr(spill);
                if let Some(tab) = &spill_tab {
                    self.bswap_attrs(bonustype, spill, tab);
                }
            }
        }
    }

    // -- write path --------------------------------------------------------

    /// Rewrite / add one attr (C `sa_update`): rebuild the object's SA state
    /// with the modified attr.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn update<E: ZioExecutor>(
        &mut self,
        hdl: &SaHandle,
        attr: u16,
        data: &[u8],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        if attr as usize >= self.num_attrs as usize {
            return Err(Error::InvalidArgument);
        }
        // Collect the current attrs (from the handle's bonus + spill), then
        // replace the updated attr (or append it).
        let mut attrs = self.collect_attrs(hdl)?;
        attrs.retain(|(a, _)| *a != attr);
        attrs.push((attr, data.to_vec()));
        self.build_layouts(hdl, attrs, hdl.bonustype == ot::SA, io)
    }

    /// Drop one attr (C `sa_remove`): rebuild the object's SA state without
    /// the removed attr.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn remove<E: ZioExecutor>(
        &mut self,
        hdl: &SaHandle,
        attr: u16,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        if attr as usize >= self.num_attrs as usize {
            return Err(Error::InvalidArgument);
        }
        // Collect the current attrs, minus the removed one.
        let attrs: Vec<(u16, Vec<u8>)> = self
            .collect_attrs(hdl)?
            .into_iter()
            .filter(|(a, _)| *a != attr)
            .collect();
        self.build_layouts(hdl, attrs, hdl.bonustype == ot::SA, io)
    }

    /// Rewrite the object's attrs in one pass (C `sa_modify_attrs` +
    /// `sa_replace_all_by_template_locked`): each `attrs` entry replaces the
    /// object's same-numbered attr (adding it if absent); every other present
    /// attr is retained. The object is rebuilt in its **current** form —
    /// legacy (ZNODE) or SA (the handle's bonus type decides, as for
    /// [`Self::update`]).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — an attr number outside the registered
    ///   table;
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn update_attrs<E: ZioExecutor>(
        &mut self,
        hdl: &SaHandle,
        attrs: &[(u16, Vec<u8>)],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        for (a, _) in attrs {
            if *a as usize >= self.num_attrs as usize {
                return Err(Error::InvalidArgument);
            }
        }
        self.build_layouts(
            hdl,
            self.merge_attrs(hdl, attrs)?,
            hdl.bonustype == ot::SA,
            io,
        )
    }

    /// Upgrade a legacy (ZNODE-bonus) object to the SA form, adding `attrs`
    /// (C `sa_add_projid`'s legacy branch: a full bulk snapshot of the
    /// legacy set plus the new dynamic attrs, then
    /// `dmu_set_bonustype(db, DMU_OT_SA, tx)` +
    /// `sa_replace_all_by_template_locked`): the object's current attrs are
    /// collected, `attrs` replaces (or adds) the same-numbered ones, the
    /// dnode's bonus type is flipped to `DMU_OT_SA` **before** the SA-form
    /// bonus is written, and the resulting (new, > 1) layout is persisted in
    /// the layout ZAP. On an already-`DMU_OT_SA` object the flip is a no-op
    /// (equivalent to [`Self::update_attrs`]).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — an attr number outside the registered
    ///   table;
    /// - [`Error::NotFound`] — no such object;
    /// - [`Error::NoSpaceLeft`] — the pool is full.
    pub fn upgrade_to_sa<E: ZioExecutor>(
        &mut self,
        hdl: &SaHandle,
        attrs: &[(u16, Vec<u8>)],
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        for (a, _) in attrs {
            if *a as usize >= self.num_attrs as usize {
                return Err(Error::InvalidArgument);
            }
        }
        self.build_layouts(hdl, self.merge_attrs(hdl, attrs)?, true, io)
    }

    /// Merge `attrs` into the handle's present attrs (C `sa_modify_attrs`
    /// snapshot + replace): each entry replaces the same-numbered present
    /// attr **in place** — keeping the object's existing attr order, so a
    /// same-set rebuild re-matches the object's existing layout (C
    /// `sa_find_layout`'s order-sensitive comparison) instead of minting a
    /// redundant one — or appends it if absent.
    ///
    /// # Errors
    ///
    /// As [`Self::attrs_present`].
    fn merge_attrs(
        &self,
        hdl: &SaHandle,
        attrs: &[(u16, Vec<u8>)],
    ) -> OxideResult<Vec<(u16, Vec<u8>)>> {
        let mut all = self.collect_attrs(hdl)?;
        for (a, d) in attrs {
            match all.iter_mut().find(|(x, _)| *x == *a) {
                Some(slot) => slot.1 = d.clone(),
                None => all.push((*a, d.clone())),
            }
        }
        Ok(all)
    }

    /// The attrs currently present in the handle's bonus + spill (the C
    /// `sa_attr_iter` enumeration) — the write path's source data.
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a TOC entry points outside the buffer.
    pub fn attrs_present(&self, hdl: &SaHandle) -> OxideResult<Vec<(u16, Vec<u8>)>> {
        self.collect_attrs(hdl)
    }

    /// The attr number of a registered attr name (C `sa_user2num`) —
    /// `None` if the name is not in the table.
    #[must_use]
    pub fn attr_num_by_name(&self, name: &str) -> Option<u16> {
        self.attr_table
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.attr)
    }

    // -- internals ---------------------------------------------------------

    /// Collect the attrs currently present in the handle's bonus + spill (the
    /// write path's source data — the C `sa_modify_attrs` snapshot). Each attr
    /// lives wholly in one region, so the union is the concatenation.
    fn collect_attrs(&self, hdl: &SaHandle) -> OxideResult<Vec<(u16, Vec<u8>)>> {
        let mut attrs = self.collect_from(hdl, &hdl.bonus, &hdl.bonus_tab)?;
        if let (Some(spill), Some(spill_tab)) = (&hdl.spill, &hdl.spill_tab) {
            attrs.extend(self.collect_from(hdl, spill, spill_tab)?);
        }
        Ok(attrs)
    }

    /// The present attrs in one buffer (per its TOC; absent attrs skipped,
    /// out-of-range TOCs reported corrupt).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a TOC entry points outside the buffer.
    fn collect_from(
        &self,
        hdl: &SaHandle,
        buf: &[u8],
        tab: &SaIdxTab,
    ) -> OxideResult<Vec<(u16, Vec<u8>)>> {
        let layout = self.layout_for(hdl.bonustype, buf);
        let mut out = Vec::new();
        for &a in &layout.attrs {
            let Some((off, len)) = self.attr_info(a, buf, tab) else {
                continue;
            };
            let src = buf
                .get(off as usize..off as usize + len as usize)
                .ok_or(Error::Corrupt)?;
            out.push((a, src.to_vec()));
        }
        Ok(out)
    }

    /// Build the index tabs for a bonus/spill pair (C `sa_find_idx_tab` +
    /// `sa_attr_iter` + `sa_build_idx_tab`). The bonus and the spill each carry
    /// their own header + layout (C builds a separate index tab per region).
    fn build_idx_tabs(
        &self,
        bonustype: u8,
        bonus: &[u8],
        spill: Option<&[u8]>,
    ) -> OxideResult<(SaIdxTab, Option<SaIdxTab>)> {
        let bonus_tab = self.build_idx_tab(self.layout_for(bonustype, bonus), bonus)?;
        let spill_tab = spill
            .map(|s| self.build_idx_tab(self.layout_for(bonustype, s), s))
            .transpose()?;
        Ok((bonus_tab, spill_tab))
    }

    /// Build one index tab for a buffer (C `sa_attr_iter` + `sa_build_idx_tab`).
    fn build_idx_tab(&self, layout: &SaLot, buf: &[u8]) -> OxideResult<SaIdxTab> {
        let num_attrs = self.num_attrs as usize;
        let mut offsets = vec![0u32; num_attrs];
        let mut variable_lengths = Vec::new();
        // Determine the data start (the SA header, if present).
        let is_sa = buf.len() >= SA_HDR_FIXED_SIZE && sa_hdr_magic(buf) == SA_MAGIC;
        let data_start = if is_sa {
            sa_hdr_size_bytes(buf) as usize
        } else {
            0
        };
        let mut off = data_start;
        let mut len_idx = 0usize;
        for &attr in &layout.attrs {
            let entry = &self.attr_table[attr as usize];
            let (len, is_var) = if entry.length == 0 {
                // Variable-length: read from sa_lengths[len_idx].
                let len = if is_sa { sa_length(buf, len_idx) } else { 0 };
                variable_lengths.push(len);
                (len, true)
            } else {
                (entry.length, false)
            };
            offsets[attr as usize] = super::abi::toc_encode(len_idx as u32, off as u32);
            if is_var {
                len_idx += 1;
            }
            off = p2roundup(off + len as usize, 8);
        }
        Ok(SaIdxTab {
            offsets,
            variable_lengths,
            layout: layout.lot_num,
        })
    }

    /// The attr's (offset, length) in a buffer (C `SA_ATTR_INFO`): from the TOC
    /// + the header's `sa_lengths[]` (for variable-length attrs).
    fn attr_info(&self, attr: u16, buf: &[u8], tab: &SaIdxTab) -> Option<(u32, u16)> {
        let entry = tab.offsets.get(attr as usize)?;
        if !super::abi::toc_present(*entry) {
            return None;
        }
        let off = super::abi::toc_off(*entry);
        let len_idx = super::abi::toc_len_idx(*entry);
        let table_entry = &self.attr_table[attr as usize];
        let len = if table_entry.length == 0 {
            // Variable-length: read from sa_lengths[len_idx].
            if buf.len() >= SA_HDR_FIXED_SIZE && sa_hdr_magic(buf) == SA_MAGIC {
                sa_length(buf, len_idx as usize)
            } else {
                return None;
            }
        } else {
            table_entry.length
        };
        Some((off, len))
    }

    /// The layout for a buffer (C `SA_LAYOUT_NUM(hdr, bonustype)`): non-SA
    /// bonustypes are the ZPL layout 0; an SA buffer's header names its
    /// layout — a zeroed, uninitialized header (no magic) is the dummy
    /// layout 1 (a dedicated SA object is created empty). A valid header
    /// naming lot 0 is the legacy ZPL layout (an SA-form bonus rebuilt down
    /// to the 16-legacy set, e.g. a cleared `ZPL_PROJID`) — not the dummy.
    fn layout_for(&self, bonustype: u8, buf: &[u8]) -> &SaLot {
        let lot_num: u64 = if bonustype == ot::SA {
            if buf.len() >= SA_HDR_FIXED_SIZE && sa_hdr_magic(buf) == SA_MAGIC {
                sa_layout_num(buf) as u64
            } else {
                // An empty or zeroed (uninitialized) header: the dummy layout.
                1
            }
        } else {
            0
        };
        self.layouts.get(&lot_num).unwrap_or(&self.layouts[&0])
    }

    /// Byteswap the attrs in a buffer (the C `sa_byteswap_cb` body): for each
    /// attr in the layout, `sa_bswap_table[bswap](attr_addr, length)`.
    fn bswap_attrs(&self, bonustype: u8, buf: &mut [u8], tab: &SaIdxTab) {
        let layout = self.layout_for(bonustype, buf);
        for &attr in &layout.attrs {
            let entry = tab.offsets.get(attr as usize);
            let Some(entry) = entry else { continue };
            if !super::abi::toc_present(*entry) {
                continue;
            }
            let off = super::abi::toc_off(*entry) as usize;
            let table_entry = &self.attr_table[attr as usize];
            let len = if table_entry.length == 0 {
                tab.variable_lengths
                    .get(super::abi::toc_len_idx(*entry) as usize)
                    .copied()
                    .unwrap_or(0)
            } else {
                table_entry.length
            };
            let Some(chunk) = buf.get_mut(off..off + len as usize) else {
                continue;
            };
            sa_bswap_data(chunk, table_entry.bswap);
        }
    }

    /// Compute the layouts + sizes, split the data into bonus / spill, write
    /// the bonus (+ spill), find-or-add each region's layout in the layout
    /// ZAP, and set the headers (C `sa_build_layouts` + `sa_find_sizes`).
    ///
    /// The bonus and the spill can carry **different** layouts (C builds one
    /// `sa_lot_t` per region), each with its own header sized by that
    /// region's variable-length attrs.
    fn build_layouts<E: ZioExecutor>(
        &mut self,
        hdl: &SaHandle,
        attrs: Vec<(u16, Vec<u8>)>,
        is_sa: bool,
        io: &ZapIo<E>,
    ) -> OxideResult<()> {
        // Register new attrs first (C `sa_replace_all_by_template_locked`
        // runs `sa_attr_register_sync` before building).
        self.sa_attr_register_sync(io)?;
        // Sort the attrs by attr number (the layout's canonical order).
        let mut attrs = attrs;
        // Attr numbers are unique per object — total order, unstable avoids the
        // stable path's 4K stack scratch (kernel 16 KiB task stack).
        attrs.sort_unstable_by_key(|(a, _)| *a);
        // A dedicated SA object's bonus is created empty (the C `dnode_allocate`
        // pairing: `bonustype == DMU_OT_SA && bonuslen == 0`) and grown by this
        // rebuild to fit the attrs, so its capacity is the bonus region max. A
        // legacy (ZNODE) bonus is pre-sized at object creation, so its capacity
        // is the object's current bonus length.
        let bonus_capacity = if is_sa {
            DN_OLD_MAX_BONUSLEN
        } else {
            hdl.bonus_len as usize
        };
        // The header size is per-region, sized by that region's variable attrs.
        let var_count = |part: &[(u16, Vec<u8>)]| -> usize {
            part.iter()
                .filter(|(a, _)| self.attr_table[*a as usize].length == 0)
                .count()
        };
        // The total size if everything landed in the bonus (C `sa_find_sizes`).
        let data_size: usize = attrs.iter().map(|(_, d)| p2roundup(d.len(), 8)).sum();
        let total = if is_sa {
            sa_hdrsize_for_var(var_count(&attrs))
        } else {
            0
        } + data_size;
        // The split: does everything fit in the bonus? (When spilling, the
        // in-bonus data is bounded to `dn_bonuslen - 128`, reserving the
        // spill slot — the C `dn_bonuslen - sizeof(blkptr_t)` bound.)
        let spilling = self.force_spill || total > bonus_capacity;
        let bonus_limit = if spilling {
            bonus_capacity.saturating_sub(SA_SPILL_SLOT)
        } else {
            bonus_capacity
        };
        // Split the attrs: the longest prefix that fits in the bonus, the
        // rest in the spill (each attr whole — C never splits an attr across
        // the boundary). The fit check uses the whole set's header size, an
        // upper bound on each region's real header size — conservative.
        let hdr_bound = if is_sa {
            sa_hdrsize_for_var(var_count(&attrs))
        } else {
            0
        };
        let (bonus_attrs, spill_attrs) = if !spilling {
            (attrs, Vec::new())
        } else {
            let mut bonus_attrs = Vec::new();
            let mut spill_attrs = Vec::new();
            let mut off = hdr_bound;
            for (a, d) in attrs {
                let al = p2roundup(d.len(), 8);
                if off + al <= bonus_limit {
                    bonus_attrs.push((a, d));
                    off += al;
                } else {
                    spill_attrs.push((a, d));
                }
            }
            (bonus_attrs, spill_attrs)
        };
        // Find-or-add each region's layout (an empty region is the dummy
        // layout 1 — the hash matches the seeded dummy).
        let bonus_lot = self.find_or_add_layout(&bonus_attrs, io)?;
        let spill_lot = self.find_or_add_layout(&spill_attrs, io)?;
        let (bonus_attrs, spill_attrs) = {
            // Lay the data down in the **lot's own** attr order (C
            // `sa_build_layouts` iterates `lot->sa_lot_attrs`): the read
            // path's index tab derives each attr's offset by walking the lot
            // order, so a lot stored in a different (C) order — e.g. the
            // golden layout 2 — must be re-written in that order or the
            // re-laid bonus is mis-decoded.
            let in_lot_order = |part: &[(u16, Vec<u8>)], lot: u64| -> Vec<(u16, Vec<u8>)> {
                self.layouts[&lot]
                    .attrs
                    .iter()
                    .filter_map(|a| part.iter().find(|(x, _)| x == a).cloned())
                    .collect()
            };
            (
                in_lot_order(&bonus_attrs, bonus_lot),
                in_lot_order(&spill_attrs, spill_lot),
            )
        };
        // Lay down the data (a header placeholder per SA region, then attrs).
        let lay_down = |part: &[(u16, Vec<u8>)]| -> Vec<u8> {
            let var_here = part
                .iter()
                .filter(|(a, _)| self.attr_table[*a as usize].length == 0)
                .count();
            let hdrsize = if is_sa {
                sa_hdrsize_for_var(var_here)
            } else {
                0
            };
            let mut buf = vec![0u8; hdrsize];
            let mut len_idx = 0usize;
            for (attr, data) in part {
                let entry = &self.attr_table[*attr as usize];
                // Fixed attrs take the registered length (truncated / padded);
                // variable attrs take the data as-is.
                let eff = if entry.length == 0 {
                    data.len()
                } else {
                    core::cmp::min(data.len(), entry.length as usize)
                };
                let mut slot = vec![0u8; p2roundup(eff, 8)];
                slot[..eff].copy_from_slice(&data[..eff]);
                buf.extend_from_slice(&slot);
                if entry.length == 0 && is_sa {
                    sa_set_length(&mut buf, len_idx, eff as u16);
                    len_idx += 1;
                }
            }
            buf
        };
        let mut bonus_buf = lay_down(&bonus_attrs);
        let mut spill_buf = lay_down(&spill_attrs);
        // Set the headers (layout number + size) — the C `SA_SET_HDR`.
        if is_sa {
            let bonus_hdr = sa_hdrsize_for_var(
                bonus_attrs
                    .iter()
                    .filter(|(a, _)| self.attr_table[*a as usize].length == 0)
                    .count(),
            );
            let spill_hdr = sa_hdrsize_for_var(
                spill_attrs
                    .iter()
                    .filter(|(a, _)| self.attr_table[*a as usize].length == 0)
                    .count(),
            );
            sa_set_hdr(&mut bonus_buf, bonus_lot as u16, bonus_hdr);
            sa_set_hdr(&mut spill_buf, spill_lot as u16, spill_hdr);
        }
        // Size + validate the spill block (C `sa_resize_spill`) **before any
        // write**, so a rejected oversized update leaves the object untouched
        // (C `EFBIG` returns before `dbuf_spill_set_blksz`, and the dmu_tx
        // rolls back): `P2ROUNDUP(size, SPA_MINBLOCKSIZE)` — a multiple of 512
        // covering the laid-down data (512 when empty); C `EFBIG` beyond
        // `SPA_OLD_MAXBLOCKSIZE` (mapped to `InvalidArgument` here).
        let spill_size = if spilling {
            if spill_buf.is_empty() {
                SA_SPILL_MIN
            } else if spill_buf.len() > SA_SPILL_MAX {
                return Err(Error::InvalidArgument);
            } else {
                p2roundup(spill_buf.len(), SA_SPILL_MIN)
            }
        } else {
            0
        };
        // Write the bonus (+ the spill, if any).
        let sb = self.sb.take().ok_or(Error::Internal)?;
        let mut os = Objset::open(sb, io.arc, self.os_id, io.txg, io.executor)?;
        // A legacy → SA upgrade (the C `sa_add_projid` legacy branch): flip
        // the dnode's bonus type **before** the bonus rewrite (C runs
        // `dmu_set_bonustype(db, DMU_OT_SA, tx)` ahead of
        // `sa_replace_all_by_template_locked`), committing the record so the
        // durable dnode carries the new type; the following bonuslen / bonus
        // writes (each syncing the record) then land the SA-form bonus.
        if is_sa && hdl.bonustype != ot::SA {
            // Load the dnode into this `Objset` instance first (the handle
            // came from an earlier open; `set_bonuslen` / `set_bonus` below
            // would load it on demand, but the flip must precede them).
            os.bonus(hdl.objid, io.arc, io.txg, io.executor)?;
            let dn = os.dnode(hdl.objid).ok_or(Error::NotFound)?;
            dn.set_bonus_type(ot::SA);
            os.commit_dnode(hdl.objid, io.txg, io.arc, io.executor)?;
        }
        // Size the bonus to fit the laid-down data (C `dmu_set_bonus` resize,
        // before the fill). A legacy (ZNODE) bonus is pre-sized, so this is a
        // no-op shrink/grow within the same region; a dedicated SA bonus grows
        // from the empty (bonuslen 0) it was created with.
        if bonus_buf.len() as u16
            != os
                .dnode(hdl.objid)
                .map(|d| d.phys().dn_bonuslen)
                .unwrap_or(0)
        {
            os.set_bonuslen(
                hdl.objid,
                bonus_buf.len() as u16,
                io.arc,
                io.txg,
                io.executor,
            )?;
        }
        os.set_bonus(hdl.objid, &bonus_buf, io.arc, io.txg, io.executor)?;
        if spilling {
            let mut spill_block = vec![0u8; spill_size];
            spill_block[..spill_buf.len()].copy_from_slice(&spill_buf);
            os.write_spill(
                hdl.objid,
                spill_size as u64,
                &spill_block,
                io.txg,
                io.arc,
                io.executor,
            )?;
        } else if hdl.spill.is_some() {
            // A spill was present in the prior handle but is no longer needed
            // — drop it (C `dmu_rm_spill`, gated on `if (hdl->sa_spill)`). It
            // must NOT run when no spill was ever present: `rm_spill` clears
            // the dnode's spill slot, which is the last 128 bytes of the bonus
            // union and therefore overlaps a >= 192-byte bonus — an
            // unconditional clear would clobber bonus data sitting there.
            os.rm_spill(hdl.objid, io.arc, io.txg, io.executor)?;
        }
        let sb = os.close();
        self.sb = Some(*sb);
        Ok(())
    }

    /// Find-or-add a layout in the layout ZAP (C `sa_find_layout`): search
    /// the in-memory layouts by **hash + attr count**; if found, return the
    /// number; else add it (a new lot_num past the highest existing) and
    /// persist it to the layout ZAP (a decimal name → attr array).
    ///
    /// The match is order-**insensitive**: `sa_layout_info_hash` is a set
    /// hash (C `sa.c:287`, an XOR of per-attr table entries), and C compares
    /// `sa_lot_hash == hash && sa_lot_attr_count == attr_count` — never the
    /// attr order. A layout loaded from the layout ZAP keeps its on-disk
    /// (C) order, while the write path hands us a canonically sorted set;
    /// an order-sensitive comparison would miss the match and mint a
    /// redundant duplicate lot for the same logical layout (shifting every
    /// later lot number off the C parity).
    fn find_or_add_layout<E: ZioExecutor>(
        &mut self,
        attrs: &[(u16, Vec<u8>)],
        io: &ZapIo<E>,
    ) -> OxideResult<u64> {
        let attr_nums: Vec<u16> = attrs.iter().map(|(a, _)| *a).collect();
        let hash = sa_layout_info_hash(&attr_nums);
        // Search the in-memory layouts (C `sa_find_layout`: hash + count —
        // order-insensitive, so a re-encode of the same logical lot keeps
        // its number regardless of the attr order it was stored in).
        if let Some((_, lot)) = self
            .layouts
            .iter()
            .find(|(_, lot)| lot.hash == hash && lot.attrs.len() == attr_nums.len())
        {
            return Ok(lot.lot_num);
        }
        // Not found: add it. The new lot_num is past the highest existing.
        let new_num = self.layouts.keys().max().map(|m| m + 1).unwrap_or(1);
        // Persist to the layout ZAP in the C form: a bare little-endian u16
        // array (C `sa_add_layout_entry`'s `zap_update(…, 2, attr_count,
        // attrs, …)`, read back with `za_num_integers` — the same shape
        // `create_zpl` emits for layout 2). `sa_lot_parse` accepts both this
        // and the engine framing, so the round-trip is unchanged.
        if self.layout_obj != 0 {
            let sb = self.sb.take().ok_or(Error::Internal)?;
            let mut layouts = Zap::open(sb, self.os_id, self.layout_obj, io)?;
            let name = new_num.to_string().into_bytes();
            let lot_bytes: Vec<u8> = attr_nums.iter().flat_map(|a| a.to_le_bytes()).collect();
            layouts.update_raw(&name, &lot_bytes, 2, attr_nums.len() as u64, io)?;
            let sb = layouts.close();
            self.sb = Some(*sb);
        }
        // Add to the in-memory layouts.
        let var_sizes = attrs
            .iter()
            .filter(|(a, _)| self.attr_table[*a as usize].length == 0)
            .count() as u16;
        self.layouts.insert(
            new_num,
            SaLot {
                lot_num: new_num,
                attrs: attr_nums,
                var_sizes,
                hash,
                idx_tabs: Vec::new(),
            },
        );
        Ok(new_num)
    }

    /// Register new attrs to the registry ZAP (C `sa_attr_register_sync`).
    fn sa_attr_register_sync<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<()> {
        if !self.need_attr_registration || self.reg_obj == 0 {
            return Ok(());
        }
        let sb = self.sb.take().ok_or(Error::Internal)?;
        let mut registry = Zap::open(sb, self.os_id, self.reg_obj, io)?;
        for entry in self.attr_table.iter().filter(|e| !e.registered) {
            let value = super::abi::attr_encode(
                entry.attr as u32,
                entry.length as u32,
                entry.bswap.to_u8() as u32,
            );
            registry.update(entry.name.as_bytes(), value, io)?;
        }
        let sb = registry.close();
        self.sb = Some(*sb);
        // Mark all as registered.
        for entry in self.attr_table.iter_mut() {
            entry.registered = true;
        }
        self.need_attr_registration = false;
        Ok(())
    }

    /// Fill the known attr table entries from the persisted registry ZAP
    /// (C `sa_setup` + `sa_attr_table_setup`'s registry read): each name →
    /// ATTR u64 updates the entry's length / bswap and marks it registered.
    /// Unknown names on disk are skipped (the caller's requested attr set
    /// defines the known universe — C's names are caller-supplied string
    /// constants, and our table holds `&'static str`).
    fn load_registry<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<()> {
        if self.reg_obj == 0 {
            return Ok(());
        }
        let sb = self.sb.take().ok_or(Error::Internal)?;
        let mut registry = Zap::open(sb, self.os_id, self.reg_obj, io)?;
        let mut cur = registry.cursor_init(io)?;
        while let Some(a) = cur.next() {
            let Some(name) = core::str::from_utf8(&a.name).ok() else {
                continue;
            };
            let Some(entry) = self.attr_table.iter_mut().find(|e| e.name == name) else {
                continue;
            };
            entry.length = super::abi::attr_length(a.value) as u16;
            entry.bswap = SaBswapType::from_u8(super::abi::attr_bswap(a.value) as u8)
                .unwrap_or(SaBswapType::SaUint64Array);
            entry.registered = true;
        }
        let sb = registry.close();
        self.sb = Some(*sb);
        Ok(())
    }

    /// Load the persisted layouts from the layout ZAP (C `sa_setup`'s
    /// `zap_cursor_init` loop over the layout table): each decimal name →
    /// attr array fills (or extends) the in-memory layouts.
    fn load_layouts<E: ZioExecutor>(&mut self, io: &ZapIo<E>) -> OxideResult<()> {
        if self.layout_obj == 0 {
            return Ok(());
        }
        let sb = self.sb.take().ok_or(Error::Internal)?;
        let mut layouts = Zap::open(sb, self.os_id, self.layout_obj, io)?;
        let mut cur = layouts.cursor_init(io)?;
        while let Some(a) = cur.next() {
            let Ok(name) = core::str::from_utf8(&a.name) else {
                continue; // not a decimal layout number
            };
            let lot_num: u64 = match name.parse() {
                Ok(n) => n,
                Err(_) => continue,
            };
            let Some(attrs) = sa_lot_parse(&a.value_bytes) else {
                continue;
            };
            if self.layouts.contains_key(&lot_num) {
                continue;
            }
            let var_sizes = attrs
                .iter()
                .filter(|a| {
                    self.attr_table
                        .get(**a as usize)
                        .is_some_and(|e| e.length == 0)
                })
                .count() as u16;
            let hash = sa_layout_info_hash(&attrs);
            self.layouts.insert(
                lot_num,
                SaLot {
                    lot_num,
                    attrs,
                    var_sizes,
                    hash,
                    idx_tabs: Vec::new(),
                },
            );
        }
        let sb = layouts.close();
        self.sb = Some(*sb);
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::arc::ArcCache;
    use crate::io::error::ZioError;
    use crate::io::zio::{MockExecutor, Zio};
    use crate::sa::{sa_hdrsize, SA_LEGACY_ZPL_BONUSLEN, SA_ZPL_ATTRS, SA_ZPL_PROJID};
    use oxidefs_core::Txg;

    const TXG: Txg = Txg::from_u64(1);
    const DBLKSZ: u64 = 4096;
    const VDEV: u64 = 8 << 20; // 8 MiB mock device

    /// A plain in-memory device executor (the SA test stand-in for the pool's
    /// read/write path).
    struct Plain(MockExecutor);

    impl Plain {
        fn new(len: usize) -> Self {
            Self(MockExecutor::new(len))
        }
    }

    impl ZioExecutor for Plain {
        fn read(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.read(zio)
        }
        fn write(&self, zio: &Zio) -> Result<(), ZioError> {
            self.0.write(zio)
        }
        fn flush(&self) -> Result<(), ZioError> {
            self.0.flush()
        }
    }

    fn arc() -> ArcCache {
        ArcCache::new(64 << 20)
    }

    fn dev() -> Plain {
        Plain::new(VDEV as usize)
    }

    /// A registry attr (SaUint64Array bswap).
    fn reg(name: &'static str, len: u16) -> SaAttrReg {
        SaAttrReg {
            name,
            length: len,
            bswap: SaBswapType::SaUint64Array,
        }
    }

    /// Read an 8-byte LE attr value from a handle (panics on `NotFound`).
    fn read_u64(os: &SaOs, hdl: &SaHandle, attr: u16) -> u64 {
        let mut out = [0u8; 8];
        os.lookup(hdl, attr, &mut out).expect("lookup");
        u64::from_le_bytes(out)
    }

    // -- lifecycle ---------------------------------------------------------

    #[test]
    fn create_is_idempotent_and_setup_gates() {
        let a = arc();
        let dev = dev();
        let os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        let sb = os.close();
        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);

        // `setup(0, …)` before `create` — the master is unknown.
        assert_eq!(
            saos.setup(0, &[], &io),
            Err(Error::InvalidArgument),
            "setup(0) must be rejected before create"
        );

        // Create the SA state.
        saos.create(&[reg("TEST_ATTR_A", 8)], &io).expect("create");
        assert_ne!(saos.master_obj(), 0, "master must be assigned");
        assert_eq!(saos.user_table().len(), 17, "16 legacy + 1 registered");
        assert_eq!(saos.user_table()[16], 16, "the registered attr is 16");

        // `create` again — idempotent.
        saos.create(&[reg("TEST_ATTR_A", 8)], &io)
            .expect("create idempotent");

        // `setup` after `create` — the gate (already attached).
        saos.setup(saos.master_obj(), &[reg("TEST_ATTR_A", 8)], &io)
            .expect("setup gate");

        assert!(saos.is_enabled(), "SA must be enabled");
    }

    // -- spine #3 I1 — the C ZPL write shape (the I0 golden, objs 32/35/36) --

    #[test]
    fn create_zpl_byte_pins_the_c_zpl_sa_shape() {
        let a = arc();
        let dev = dev();
        let os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        let sb = os.close();
        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);

        // Create the C ZPL SA state.
        saos.create_zpl(&io).expect("create_zpl");
        let master_obj = saos.master_obj();
        assert_ne!(master_obj, 0, "the master ZAP must be claimed");
        // The in-memory C ZPL baseline: 22 attrs + the ZPL layout at 2.
        assert_eq!(saos.user_table().len(), 22, "the 22 ZPL attrs, 0..21");
        assert_eq!(
            saos.layouts().get(&2).map(|l| l.attrs.as_slice()),
            Some(SA_ZPL_LAYOUT.as_slice()),
            "layout 2 = the C ZPL layout"
        );
        assert_eq!(
            saos.layouts().get(&2).map(|l| l.var_sizes),
            Some(1),
            "one variable attr (ZPL_DACL_ACES)"
        );

        // Idempotent (the master gate).
        saos.create_zpl(&io).expect("create_zpl idempotent");

        // G2 — the dnode types (the golden: "SA master node" / "SA attr
        // registration" / "SA attr layouts" = `ot` 45/46/47).
        let sb = saos.close().expect("close");
        let os = Objset::open(sb, &a, os_id, TXG, &dev).expect("open");
        assert_eq!(
            os.dnode(master_obj).expect("master dnode").phys().dn_type,
            ot::SA_MASTER_NODE,
            "the master ZAP dnode type"
        );
        let sb = os.close();
        let mut master = Zap::open(*sb, os_id, master_obj, &io).expect("open master");
        let reg_obj = master.lookup(SA_REGISTRY, &io).expect("REGISTRY");
        let layout_obj = master.lookup(SA_LAYOUTS, &io).expect("LAYOUTS");
        let sb = master.close();
        let os = Objset::open(*sb, &a, os_id, TXG, &dev).expect("open");
        assert_eq!(
            os.dnode(reg_obj).expect("registry dnode").phys().dn_type,
            ot::SA_ATTR_REGISTRATION,
            "the registry ZAP dnode type"
        );
        assert_eq!(
            os.dnode(layout_obj).expect("layouts dnode").phys().dn_type,
            ot::SA_ATTR_LAYOUTS,
            "the layouts ZAP dnode type"
        );
        let sb = os.close();
        // The registry: exactly the 22 `ZPL_*` entries, each
        // `name -> attr_encode(num, len, bswap)` (the golden's obj 35 —
        // names, lengths, bswaps and attr numbers included).
        let mut registry = Zap::open(*sb, os_id, reg_obj, &io).expect("open registry");
        let mut cur = registry.cursor_init(&io).expect("registry cursor");
        let mut seen: Vec<(Vec<u8>, u64)> = Vec::new();
        while let Some(attr) = cur.next() {
            seen.push((attr.name, attr.value));
        }
        assert_eq!(seen.len(), SA_ZPL_ATTRS.len(), "22 registry entries");
        for (i, reg) in SA_ZPL_ATTRS.iter().enumerate() {
            let want =
                crate::sa::abi::attr_encode(i as u32, reg.length as u32, reg.bswap.to_u8() as u32);
            assert_eq!(
                seen.iter()
                    .find(|(n, _)| n.as_slice() == reg.name.as_bytes())
                    .map(|(_, v)| *v),
                Some(want),
                "registry entry {} ({})",
                i,
                reg.name
            );
        }
        let sb = registry.close();
        // The layouts ZAP: exactly one entry, "2" -> the bare little-endian
        // 15-u16 array (the golden's obj 36 — C's `zap_update(…, 2, 15, …)`
        // form, 30 bytes: not the engine's 4-byte-count-prefixed framing).
        let mut layouts = Zap::open(*sb, os_id, layout_obj, &io).expect("open layouts");
        let mut cur = layouts.cursor_init(&io).expect("layouts cursor");
        let mut entries = 0;
        while let Some(attr) = cur.next() {
            entries += 1;
            assert_eq!(attr.name, b"2", "the only layout entry is \"2\"");
            let want: Vec<u8> = SA_ZPL_LAYOUT.iter().flat_map(|x| x.to_le_bytes()).collect();
            assert_eq!(attr.value_bytes, want, "the bare LE u16 array");
            assert_eq!(
                sa_lot_parse(&attr.value_bytes),
                Some(SA_ZPL_LAYOUT.to_vec()),
                "the C framing parses back"
            );
        }
        assert_eq!(entries, 1, "one layout entry (the dummy is in-memory only)");
        let sb = layouts.close();

        // The decode bar: a fresh `SaOs` + `setup` (the generic read path)
        // recovers the 22-attr table + layout 2, and a legacy ZNODE bonus
        // still decodes under the retained layout 0.
        let mut bonus = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
        bonus[0..16].copy_from_slice(&[0x42u8; 16]);
        let mut os = Objset::open(*sb, &a, os_id, TXG, &dev).expect("open");
        os.create_object(100, DBLKSZ, ot::ZNODE, ot::ZNODE, &bonus, TXG, &dev)
            .expect("znode");
        let sb = os.close();
        let mut saos2 = SaOs::new(*sb, os_id);
        saos2
            .setup(master_obj, &SA_ZPL_ATTRS[16..], &io)
            .expect("setup");
        assert_eq!(saos2.user_table().len(), 22, "16 baseline + 6 registered");
        assert_eq!(
            saos2.layouts().get(&2).map(|l| l.attrs.as_slice()),
            Some(SA_ZPL_LAYOUT.as_slice()),
            "layout 2 decodes"
        );
        let hdl = saos2.handle_get(100, &io).expect("handle_get");
        assert_eq!(saos2.size(&hdl, 0).expect("size 0"), 16);
        let mut out = [0u8; 16];
        saos2.lookup(&hdl, 0, &mut out).expect("lookup 0");
        assert_eq!(out, [0x42u8; 16], "attr 0 decodes under layout 0");
    }

    // -- ZNODE read/write --------------------------------------------------

    #[test]
    fn znode_roundtrip_lookup_and_update() {
        let a = arc();
        let dev = dev();
        // A ZNODE obj with the 264-byte bonus (attr 0 = 0x11…, attr 1 = 0x22…).
        let mut bonus = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
        bonus[0..16].copy_from_slice(&[0x11u8; 16]);
        bonus[16..32].copy_from_slice(&[0x22u8; 16]);
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        os.create_object(100, DBLKSZ, ot::ZNODE, ot::ZNODE, &bonus, TXG, &dev)
            .expect("create_object");
        let sb = os.close();

        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);

        // Read the initial attrs.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(saos.size(&hdl, 0).expect("size 0"), 16);
        let mut out = [0u8; 16];
        saos.lookup(&hdl, 0, &mut out).expect("lookup 0");
        assert_eq!(out, [0x11u8; 16], "attr 0 = 0x11…");
        saos.lookup(&hdl, 1, &mut out).expect("lookup 1");
        assert_eq!(out, [0x22u8; 16], "attr 1 = 0x22…");

        // Update attr 0 → 0x33…; attr 1 preserved; attr 16 absent.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 0, &[0x33u8; 16], &io).expect("update 0");
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.lookup(&hdl, 0, &mut out).expect("lookup 0'");
        assert_eq!(out, [0x33u8; 16], "attr 0 updated");
        saos.lookup(&hdl, 1, &mut out).expect("lookup 1'");
        assert_eq!(out, [0x22u8; 16], "attr 1 preserved");
        assert_eq!(
            saos.lookup(&hdl, 16, &mut out),
            Err(Error::NotFound),
            "attr 16 absent in the ZPL layout"
        );
    }

    // -- SA bonus + byteswap ----------------------------------------------

    #[test]
    fn sa_object_bonus_roundtrip_and_byteswap() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        // A dedicated SA obj: created empty (the C `dnode_allocate` pairing —
        // `bonustype == DMU_OT_SA` requires `bonuslen == 0`); the SA engine
        // grows the bonus as attrs are added.
        os.create_object(100, DBLKSZ, ot::SA, ot::SA, &[], TXG, &dev)
            .expect("create_object");
        let sb = os.close();

        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);
        saos.create(&[reg("SA_ATTR_A", 8), reg("SA_ATTR_B", 16)], &io)
            .expect("create");

        // Fresh handle: the dummy layout (no attrs present).
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(
            saos.lookup(&hdl, 16, &mut [0u8; 8]),
            Err(Error::NotFound),
            "attr 16 absent in the dummy layout"
        );

        // Add attr 16 (8 bytes of 0xA0).
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 16, &[0xA0u8; 8], &io).expect("update 16");
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(
            read_u64(&saos, &hdl, 16),
            0xA0A0A0A0A0A0A0A0,
            "attr 16 = 0xA0…"
        );
        assert!(saos.layouts().contains_key(&2), "layout 2 added");

        // Byteswap: build a foreign (byteswapped) bonus, verify `sa_byteswap`
        // restores it to the native form.
        let native = hdl.bonus.clone();
        let mut foreign = native.clone();
        // Swap the magic (u32) + the layout_info (u16).
        let magic = u32::from_le_bytes(foreign[0..4].try_into().unwrap());
        foreign[0..4].copy_from_slice(&magic.swap_bytes().to_le_bytes());
        let info = u16::from_le_bytes(foreign[4..6].try_into().unwrap());
        foreign[4..6].copy_from_slice(&info.swap_bytes().to_le_bytes());
        // Reverse the 8-byte attr word at offset 8.
        let mut word = foreign[8..16].to_vec();
        word.reverse();
        foreign[8..16].copy_from_slice(&word);
        assert_ne!(foreign, native, "the foreign form differs");

        let mut hdl_f = SaHandle {
            bonus: foreign,
            ..hdl.clone()
        };
        saos.sa_byteswap(&mut hdl_f);
        assert_eq!(hdl_f.bonus, native, "sa_byteswap restores the native form");

        // Add attr 17 (16 bytes of 0xB0); both attrs present.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 17, &[0xB0u8; 16], &io)
            .expect("update 17");
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(read_u64(&saos, &hdl, 16), 0xA0A0A0A0A0A0A0A0, "attr 16");
        let mut out17 = [0u8; 16];
        saos.lookup(&hdl, 17, &mut out17).expect("lookup 17");
        assert_eq!(out17, [0xB0u8; 16], "attr 17 = 0xB0…");
        assert!(saos.layouts().contains_key(&3), "layout 3 added");
    }

    // -- SA spill ----------------------------------------------------------

    #[test]
    fn sa_spill_roundtrip() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        // A dedicated SA obj: created empty (the C `dnode_allocate` pairing —
        // `bonustype == DMU_OT_SA` requires `bonuslen == 0`); the attrs below
        // exceed the 320-byte bonus region, so they spill.
        os.create_object(100, DBLKSZ, ot::SA, ot::SA, &[], TXG, &dev)
            .expect("create_object");
        let sb = os.close();

        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);
        saos.create(
            &[
                reg("SA_ATTR_A", 200),
                reg("SA_ATTR_B", 200),
                reg("SA_ATTR_C", 200),
            ],
            &io,
        )
        .expect("create");

        // Add attr 16 (200B) — exceeds the bonus region, so it spills.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 16, &[0xC0u8; 200], &io)
            .expect("update 16");

        // Add attr 17 (200B) — also in the spill.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 17, &[0xD0u8; 200], &io)
            .expect("update 17");

        // Add attr 18 (200B) — also in the spill.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 18, &[0xE0u8; 200], &io)
            .expect("update 18");

        // Final handle: all three attrs from the spill.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert!(hdl.spill.is_some(), "the spill must be present");
        assert_eq!(
            sa_hdrsize(&hdl.bonus),
            8,
            "the bonus carries only the dummy header"
        );
        assert_eq!(read_u64(&saos, &hdl, 16), 0xC0C0C0C0C0C0C0C0, "attr 16");
        assert_eq!(read_u64(&saos, &hdl, 17), 0xD0D0D0D0D0D0D0D0, "attr 17");
        assert_eq!(read_u64(&saos, &hdl, 18), 0xE0E0E0E0E0E0E0E0, "attr 18");
        assert_eq!(
            saos.lookup(&hdl, 999, &mut [0u8; 8]),
            Err(Error::NotFound),
            "attr 999 absent"
        );
    }

    #[test]
    fn sa_spill_block_sized_to_content() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        // A dedicated SA obj with one variable-length attr (attr 16). Values
        // past the 320-byte bonus spill into a block sized to the content (C
        // `sa_resize_spill`), not the object's data-block size.
        os.create_object(100, DBLKSZ, ot::SA, ot::SA, &[], TXG, &dev)
            .expect("create_object");
        let sb = os.close();

        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);
        saos.create(&[reg("SA_ATTR_A", 0)], &io)
            .expect("create variable-length attr 16");

        // 350 B → past the 320-byte bonus (8 hdr + 352 = 360) so it spills; the
        // spill buffer is under the 512-byte floor, so the block is sized up to
        // SPA_MINBLOCKSIZE (C `sa_resize_spill`: `P2ROUNDUP(size, 512)`, the
        // `size == 0 → SPA_MINBLOCKSIZE` branch is the same 512 floor).
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 16, &[0xB0u8; 350], &io)
            .expect("update 16 (350 B)");
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(
            hdl.spill.as_ref().map(Vec::len),
            Some(512),
            "a spill under the floor is sized up to SPA_MINBLOCKSIZE (512 B)"
        );
        let mut out = [0u8; 350];
        saos.lookup(&hdl, 16, &mut out).expect("lookup 16");
        assert_eq!(out, [0xB0u8; 350], "attr 16 value intact at 350 B");

        // 600 B → spill data 8 (hdr) + 600 = 608 → P2ROUNDUP(…, 512) = 1024.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 16, &[0xC0u8; 600], &io)
            .expect("update 16 (600 B)");
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(
            hdl.spill.as_ref().map(Vec::len),
            Some(1024),
            "the spill block is sized to the content (1024 B)"
        );
        let mut out = [0u8; 600];
        saos.lookup(&hdl, 16, &mut out).expect("lookup 16");
        assert_eq!(out, [0xC0u8; 600], "attr 16 value intact at 600 B");

        // 2000 B → 8 + 2000 = 2008 → 2048 (the block grows with the content).
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 16, &[0xD0u8; 2000], &io)
            .expect("update 16 (2000 B)");
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(
            hdl.spill.as_ref().map(Vec::len),
            Some(2048),
            "the spill block grows with the content (2048 B)"
        );
        let mut out = [0u8; 2000];
        saos.lookup(&hdl, 16, &mut out).expect("lookup 16");
        assert_eq!(out, [0xD0u8; 2000], "attr 16 value intact at 2000 B");

        // 131073 B → 8 + 131080 = 131088 > SPA_OLD_MAXBLOCKSIZE (131072) → C
        // `EFBIG` → `InvalidArgument`, rejected **before** any write so the
        // object is left untouched.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        let big = vec![0xE0u8; 131073];
        assert_eq!(
            saos.update(&hdl, 16, &big, &io),
            Err(Error::InvalidArgument),
            "a value beyond SPA_OLD_MAXBLOCKSIZE is rejected (C EFBIG)"
        );

        // The rejected update leaves the prior value intact.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        let mut out = [0u8; 2000];
        saos.lookup(&hdl, 16, &mut out)
            .expect("lookup 16 (preserved)");
        assert_eq!(
            out, [0xD0u8; 2000],
            "the oversized update is rejected without corrupting the prior value"
        );
    }

    // -- projid (dynamic attr on a DMU_OT_SA object) -----------------------

    #[test]
    fn sa_object_carries_projid_alongside_legacy_zpl() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        // A projid-bearing znode is a dedicated DMU_OT_SA object (C `z_is_sa`,
        // the `zfs_sa_upgrade` model — `dmu_set_bonustype(db, DMU_OT_SA, tx)`
        // + `sa_replace_all_by_template_locked`), created empty (bonuslen 0)
        // and grown by the SA engine. A legacy DMU_OT_ZNODE bonus cannot carry
        // a dynamic attr: it is locked to the 16-legacy layout 0 and never
        // spills (C `sa.c:698`, `sa.c:780`).
        os.create_object(100, DBLKSZ, ot::SA, ot::SA, &[], TXG, &dev)
            .expect("create_object");
        let sb = os.close();

        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);
        saos.create(&[SA_ZPL_PROJID], &io)
            .expect("create (register zpl_projid)");
        assert_eq!(saos.user_table().len(), 17, "16 legacy + projid");
        assert_eq!(saos.user_table()[16], 16, "zpl_projid registers at 16+");

        // Set the dynamic projid (attr 16) = 42 first, then the full 16-legacy
        // ZPL bonus (C `sa_add_projid`'s full bulk snapshot), each attr with a
        // recognizable per-attr value. The C z_is_sa model (a znode whose SA
        // record carries dynamic attrs) always pairs the legacy set with at
        // least one dynamic attr, so the legacy set is never bare — and that
        // is what keeps every intermediate layout a distinct lot > 1 (a bare
        // 16-legacy set is exactly the seeded ZPL lot 0, which the SA-object
        // read path treats as the dummy layout).
        let legacy: [(u16, usize); 16] = [
            (0, 16),
            (1, 16),
            (2, 16),
            (3, 16),
            (4, 8),
            (5, 8),
            (6, 8),
            (7, 8),
            (8, 8),
            (9, 8),
            (10, 8),
            (11, 8),
            (12, 8),
            (13, 8),
            (14, 32),
            (15, 88),
        ];
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        saos.update(&hdl, 16, &42u64.to_le_bytes(), &io)
            .expect("update zpl_projid");
        for (attr, len) in legacy {
            let hdl = saos.handle_get(100, &io).expect("handle_get");
            let val = vec![(attr + 1) as u8; len];
            saos.update(&hdl, attr, &val, &io).expect("update legacy");
        }

        // Final state: the full legacy bonus + the projid all in the SA bonus
        // (280 B = 8 hdr + 264 legacy + 8 projid, under the 320 B dnode bonus —
        // no spill), the 8-byte SA header present, and a layout > 1 (not the
        // ZNODE's fixed layout 0 — a DMU_OT_SA object carries dynamic attrs).
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert!(
            hdl.spill.is_none(),
            "280 B of attrs fit the 320 B SA bonus — no spill"
        );
        assert_eq!(
            sa_hdrsize(&hdl.bonus),
            8,
            "a DMU_OT_SA bonus carries the 8-byte SA header (a ZNODE bonus has none)"
        );
        assert_eq!(hdl.bonus.len(), 280, "8 hdr + 264 legacy + 8 projid");
        assert!(
            hdl.bonus_tab.layout > 1,
            "the legacy+dynamic layout is a new one (> 1), not the ZNODE layout 0"
        );
        // Every legacy ZPL attr round-trips intact alongside the projid.
        for (attr, len) in legacy {
            let mut out = vec![0u8; len];
            saos.lookup(&hdl, attr, &mut out).expect("lookup legacy");
            assert_eq!(
                out,
                vec![(attr + 1) as u8; len],
                "legacy attr {attr} preserved"
            );
        }
        // The dynamic projid (attr 16) round-trips too — the whole point.
        assert_eq!(read_u64(&saos, &hdl, 16), 42, "zpl_projid = 42");
    }

    // -- legacy → SA upgrade (spine #3 I3: C `sa_add_projid`'s legacy branch) --

    #[test]
    fn znode_legacy_bonus_upgrades_to_sa_with_projid() {
        let a = arc();
        let dev = dev();
        let mut os = Objset::create(VDEV, DBLKSZ).expect("create");
        let os_id = os.id();
        // A znode the engine wrote (the `zfs_sa_upgrade` starting point): a
        // `DMU_OT_ZNODE` data object with the 264-byte legacy ZPL bonus, each
        // attr carrying a recognizable per-attr value.
        let legacy: [(u16, usize); 16] = [
            (0, 16),
            (1, 16),
            (2, 16),
            (3, 16),
            (4, 8),
            (5, 8),
            (6, 8),
            (7, 8),
            (8, 8),
            (9, 8),
            (10, 8),
            (11, 8),
            (12, 8),
            (13, 8),
            (14, 32),
            (15, 88),
        ];
        let mut bonus = vec![0u8; SA_LEGACY_ZPL_BONUSLEN];
        let mut off = 0;
        for (attr, len) in legacy {
            bonus[off..off + len].fill((attr + 1) as u8);
            off += len;
        }
        assert_eq!(
            off, SA_LEGACY_ZPL_BONUSLEN,
            "the 16 legacy attrs span the bonus"
        );
        os.create_object(
            100,
            DBLKSZ,
            ot::PLAIN_FILE_CONTENTS,
            ot::ZNODE,
            &bonus,
            TXG,
            &dev,
        )
        .expect("create_object");
        let sb = os.close();

        let mut saos = SaOs::new(*sb, os_id);
        let io = ZapIo::new(TXG, &a, &dev);
        // The C ZPL state: the 22 uppercase `ZPL_*` attrs, `ZPL_PROJID` at 21.
        saos.create_zpl(&io).expect("create_zpl");
        assert_eq!(
            saos.attr_num_by_name("ZPL_PROJID"),
            Some(21),
            "the C state registers ZPL_PROJID at 21"
        );

        // The starting handle: the legacy form — 264 B, the 16 legacy attrs
        // read through layout 0.
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(hdl.bonustype, ot::ZNODE, "the legacy ZPL bonus type");
        assert_eq!(
            hdl.bonus.len(),
            SA_LEGACY_ZPL_BONUSLEN,
            "the 264 B legacy bonus"
        );
        let mut captured: Vec<(u16, Vec<u8>)> = Vec::new();
        for (attr, len) in legacy {
            let mut out = vec![0u8; len];
            saos.lookup(&hdl, attr, &mut out).expect("lookup legacy");
            assert_eq!(out, vec![(attr + 1) as u8; len], "legacy attr {attr} read");
            captured.push((attr, out));
        }

        // The upgrade (C `sa_add_projid`'s legacy branch): add the dynamic
        // `ZPL_PROJID` (attr 21) = 42 — the bonus type flips to `DMU_OT_SA`
        // and the record re-lays in the SA form.
        saos.upgrade_to_sa(&hdl, &[(21, 42u64.to_le_bytes().to_vec())], &io)
            .expect("upgrade_to_sa");

        // The end state (the pinned C shape): a `DMU_OT_SA` bonus of 280 B
        // (8 hdr + 264 legacy + 8 projid — no spill) under a **new** layout 3
        // (layout 2 is the seeded ZPL lot, so the legacy+projid set is its
        // own lot).
        let hdl = saos.handle_get(100, &io).expect("handle_get");
        assert_eq!(hdl.bonustype, ot::SA, "the bonus type flipped to DMU_OT_SA");
        assert_eq!(hdl.bonus.len(), 280, "8 hdr + 264 legacy + 8 projid");
        assert!(
            hdl.spill.is_none(),
            "280 B of attrs fit the 320 B SA bonus — no spill"
        );
        assert_eq!(
            sa_hdrsize(&hdl.bonus),
            8,
            "a DMU_OT_SA bonus carries the 8-byte SA header"
        );
        assert_eq!(
            hdl.bonus_tab.layout, 3,
            "the legacy+projid lot is the new layout 3"
        );
        // Every legacy ZPL attr round-trips intact after the flip.
        for (attr, val) in &captured {
            let mut out = vec![0u8; val.len()];
            saos.lookup(&hdl, *attr, &mut out)
                .expect("lookup legacy after upgrade");
            assert_eq!(out, *val, "legacy attr {attr} preserved");
        }
        // And the dynamic projid is there — the whole point.
        assert_eq!(read_u64(&saos, &hdl, 21), 42, "ZPL_PROJID = 42");

        // Re-attach from scratch (C `sa_setup`): the persisted layout ZAP
        // carries the new lot in its C form (a bare LE-u16 array), and the
        // re-opened state reads the upgraded bonus through it.
        let master_obj = saos.master_obj();
        let sb = saos.close().expect("close");
        let mut saos2 = SaOs::new(sb, os_id);
        saos2
            .setup(master_obj, &SA_ZPL_ATTRS[16..22], &io)
            .expect("setup");
        let hdl = saos2.handle_get(100, &io).expect("handle_get");
        assert_eq!(
            hdl.bonustype,
            ot::SA,
            "the persisted bonus type survives the re-open"
        );
        assert_eq!(
            hdl.bonus_tab.layout, 3,
            "the C-framed layout 3 parsed from the ZAP"
        );
        assert_eq!(
            read_u64(&saos2, &hdl, 21),
            42,
            "ZPL_PROJID survives the re-open"
        );
        let mut out = [0u8; 8];
        saos2
            .lookup(&hdl, 5, &mut out)
            .expect("lookup mode after re-open");
        assert_eq!(out, [6u8; 8], "the legacy mode attr survives the re-open");
    }
}
