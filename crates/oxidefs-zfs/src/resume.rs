//! # K6-7 — the send/receive resume token
//!
//! The resume token is the wire string a resumable receive leaves behind and
//! the send side consumes to continue (`61_PLAN_K6.md` §2.5):
//!
//! - **encode** — C `get_receive_resume_token_impl` (`module/zfs/dsl_dataset.c`):
//!   the resume-state fields in an `fnvlist` (`fnvlist_pack` = the native
//!   `nvlist` wire format), gzipped at level 6 (`zfs_gzip_compress`, the
//!   zlib format), checksummed with `fletcher_4_native`, and framed as
//!   `<version>-<checksum zc_word[0]>-<uncompressed length>-<hex(payload)>`
//!   (`ZFS_SEND_RESUME_TOKEN_VERSION = 1`).
//! - **decode** — C `zfs_send_resume_token_to_nvlist` (`lib/libzfs/
//!   libzfs_sendrecv.c`): parse the frame, hex-decode, verify the fletcher-4
//!   checksum of the *compressed* payload, `uncompress` to exactly the
//!   declared length, `nvlist_unpack`. Every failure is a "resume token is
//!   corrupt (…)" auxiliary error — [`ResumeTokenError::to_c_aux`] carries
//!   the exact text for CLI stderr parity (K6-11).
//!
//! The token's fields are the C `DS_FIELD_RESUME_*` resume state
//! (`include/sys/dsl_dataset.h`): `fromguid` / `object` / `offset` / `bytes`
//! / `toguid` / `toname`, the capability booleans `largeblockok` /
//! `embedok` / `compressok` / `rawok` (plus `savedok`, read by C's
//! `lzc_flags_from_resume_nvl`), and the redacted-snapshot arrays
//! `redact_snaps` / `book_redact_snaps`. C encodes a field only when the
//! state carries it (`zap_lookup` / `zap_contains` success) and C's consumers
//! (`zfs_send_saved`, `zfs_send_resume_impl_cb_impl`) require
//! `object` / `offset` / `bytes` / `toguid` and reject a mismatched
//! `toguid` against the dataset's own state — this codec keeps every field
//! optional and leaves those checks to the consumer (K6-7b), mirroring C,
//! where the decode function itself only unpacks.
//!
//! The nvlist payload is packed through [`oxidefs_nvpair::Nvlist::pack`]
//! (the native wire format of the C `nvlist_pack` the token is built from);
//! the compressed payload is a standard zlib stream, so C's `uncompress`
//! and Rust's [`crate::compress::gzip_decompress`] interoperate. The
//! cross-backend byte parity is golden-tested against the installed OpenZFS
//! C libraries (`tests/abi/resume_token_test.rs`).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the strings / vecs, `core` otherwise.

use alloc::{
    format,
    string::{String, ToString},
    vec::Vec,
};

use oxidefs_core::cabi::{
    DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA, DMU_BACKUP_FEATURE_LARGE_BLOCKS,
    DMU_BACKUP_FEATURE_RAW,
};
use oxidefs_core::{Error, OxideResult};
use oxidefs_nvpair::Nvlist;

use crate::chksum::fletcher4_compute;
use crate::compress::{gzip_compress, gzip_decompress};

/// `ZFS_SEND_RESUME_TOKEN_VERSION` (`include/sys/zfs_ioctl.h`) — the only
/// token version C accepts.
pub const RESUME_TOKEN_VERSION: u32 = 1;

/// The C token's field names (the `nvlist` keys `get_receive_resume_token_impl`
/// writes and `zfs_send_saved` / `zfs_send_resume_impl_cb_impl` read).
pub const FIELD_FROMGUID: &str = "fromguid";
pub const FIELD_OBJECT: &str = "object";
pub const FIELD_OFFSET: &str = "offset";
pub const FIELD_BYTES: &str = "bytes";
pub const FIELD_TOGUID: &str = "toguid";
pub const FIELD_TONAME: &str = "toname";
pub const FIELD_LARGEBLOCKOK: &str = "largeblockok";
pub const FIELD_EMBEDOK: &str = "embedok";
pub const FIELD_COMPRESSOK: &str = "compressok";
pub const FIELD_RAWOK: &str = "rawok";
pub const FIELD_SAVEDOK: &str = "savedok";
pub const FIELD_REDACT_SNAPS: &str = "redact_snaps";
pub const FIELD_BOOK_REDACT_SNAPS: &str = "book_redact_snaps";

/// The gzip level C compresses the token payload with
/// (`zfs_gzip_compress(…, 6)`).
const TOKEN_GZIP_LEVEL: u8 = 6;

/// The resume-state token (the C resume state packed per
/// `get_receive_resume_token_impl`).
///
/// Every field is optional exactly as on the wire: C encodes a field only
/// when the dataset's resume state carries it, and C's decode
/// (`zfs_send_resume_token_to_nvlist`) only unpacks — presence checks are
/// the consumer's job (`zfs_send_saved` requires `object` / `offset` /
/// `bytes` / `toguid`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResumeToken {
    /// The send origin's guid (`fromguid`) — `None` for a full send.
    pub from_guid: Option<u64>,
    /// The resume object (`object`).
    pub object: Option<u64>,
    /// The resume offset within the object (`offset`).
    pub offset: Option<u64>,
    /// The bytes received so far (`bytes`).
    pub bytes: Option<u64>,
    /// The target's guid (`toguid`).
    pub to_guid: Option<u64>,
    /// The target's name (`toname`).
    pub to_name: Option<String>,
    /// `largeblockok` — the receive accepted large blocks.
    pub largeblock_ok: bool,
    /// `embedok` — the receive accepted embedded data.
    pub embed_ok: bool,
    /// `compressok` — the receive accepted compressed data.
    pub compress_ok: bool,
    /// `rawok` — the receive was raw.
    pub raw_ok: bool,
    /// `savedok` — the send was a saved send (read by C's
    /// `lzc_flags_from_resume_nvl`).
    pub saved_ok: bool,
    /// The redacted-snapshot object list (`redact_snaps`).
    pub redact_snaps: Vec<u64>,
    /// The bookmark redacted-snapshot list (`book_redact_snaps`).
    pub bookmark_redact_snaps: Vec<u64>,
}

/// A corrupt resume token, classified the way C's
/// `zfs_send_resume_token_to_nvlist` classifies its failure
/// (`zfs_error_aux` text in [`Self::to_c_aux`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeTokenError {
    /// `sscanf("%u-%llx-%llx-")` failed — the frame is malformed.
    InvalidFormat,
    /// The version word is not [`RESUME_TOKEN_VERSION`].
    InvalidVersion(u32),
    /// The payload after the last `-` is not clean hex.
    PayloadNotHex,
    /// The fletcher-4 `zc_word[0]` of the compressed payload does not match
    /// the frame's checksum.
    BadChecksum,
    /// The payload is not a zlib stream expanding to exactly the declared
    /// length.
    DecompressionFailed,
    /// The payload is not a valid native `nvlist`.
    NvlistUnpackFailed,
}

impl ResumeTokenError {
    /// The C `zfs_error_aux` text for this failure class (the CLI stderr
    /// parity text, K6-11).
    pub fn to_c_aux(&self) -> String {
        match self {
            Self::InvalidFormat => "resume token is corrupt (invalid format)".to_string(),
            Self::InvalidVersion(v) => format!("resume token is corrupt (invalid version {v})"),
            Self::PayloadNotHex => {
                "resume token is corrupt (payload is not hex-encoded)".to_string()
            }
            Self::BadChecksum => "resume token is corrupt (incorrect checksum)".to_string(),
            Self::DecompressionFailed => {
                "resume token is corrupt (decompression failed)".to_string()
            }
            Self::NvlistUnpackFailed => {
                "resume token is corrupt (nvlist_unpack failed)".to_string()
            }
        }
    }
}

impl ResumeToken {
    /// The token's `nvlist` payload (C `token_nv`, the fields present).
    ///
    /// The pair order is irrelevant on the wire — [`Nvlist::pack`] emits
    /// C's sorted order — but the *set* of present fields is the contract.
    #[must_use]
    pub fn to_nvlist(&self) -> Nvlist {
        let mut nvl = Nvlist::new();
        if let Some(v) = self.from_guid {
            nvl.set_u64(FIELD_FROMGUID, v);
        }
        if let Some(v) = self.object {
            nvl.set_u64(FIELD_OBJECT, v);
        }
        if let Some(v) = self.offset {
            nvl.set_u64(FIELD_OFFSET, v);
        }
        if let Some(v) = self.bytes {
            nvl.set_u64(FIELD_BYTES, v);
        }
        if let Some(v) = self.to_guid {
            nvl.set_u64(FIELD_TOGUID, v);
        }
        if let Some(name) = &self.to_name {
            nvl.set_string(FIELD_TONAME, name);
        }
        if self.largeblock_ok {
            nvl.set_bool(FIELD_LARGEBLOCKOK, true);
        }
        if self.embed_ok {
            nvl.set_bool(FIELD_EMBEDOK, true);
        }
        if self.compress_ok {
            nvl.set_bool(FIELD_COMPRESSOK, true);
        }
        if self.raw_ok {
            nvl.set_bool(FIELD_RAWOK, true);
        }
        if self.saved_ok {
            nvl.set_bool(FIELD_SAVEDOK, true);
        }
        if !self.redact_snaps.is_empty() {
            nvl.set_u64_array(FIELD_REDACT_SNAPS, &self.redact_snaps);
        }
        if !self.bookmark_redact_snaps.is_empty() {
            nvl.set_u64_array(FIELD_BOOK_REDACT_SNAPS, &self.bookmark_redact_snaps);
        }
        nvl
    }

    /// The packed `nvlist` payload (C `fnvlist_pack(token_nv, …)`).
    #[must_use]
    pub fn packed_nvlist(&self) -> Vec<u8> {
        self.to_nvlist().pack()
    }

    /// Encode the token (C `get_receive_resume_token_impl`'s tail):
    /// `fnvlist_pack` → `zfs_gzip_compress(level 6)` →
    /// `fletcher_4_native` → `<version>-<cksum>-<packed_len>-<hex>`, where
    /// the version is decimal and the checksum (`zc_word[0]`) and packed
    /// length are **hex** — exactly C's `asprintf("%u-%llx-%llx-%s", …)`,
    /// which C's decoder (`sscanf("%u-%llx-%llx-", …)`) parses back.
    ///
    /// # Panics
    ///
    /// [`crate::compress::gzip_compress`] returns `None` only for an empty
    /// input; the packed `nvlist` is never empty (its header alone is 16
    /// bytes), so this cannot happen.
    #[must_use]
    pub fn encode(&self) -> String {
        let packed = self.packed_nvlist();
        let compressed =
            gzip_compress(&packed, TOKEN_GZIP_LEVEL).expect("a packed nvlist is never empty");
        let cksum = fletcher4_compute(&compressed).as_words()[0];
        let hex = hex_encode(&compressed);
        format!(
            "{}-{cksum:x}-{len:x}-{hex}",
            RESUME_TOKEN_VERSION,
            len = packed.len()
        )
    }

    /// Decode a token (C `zfs_send_resume_token_to_nvlist`), mirroring the
    /// C decoder step for step: parse the frame (version decimal, checksum
    /// and packed length **hex** — `sscanf("%u-%llx-%llx-", …)`), decode
    /// the hex payload after the *last* `-` (`strrchr`; `strlen/2`
    /// silently drops a trailing nibble, and each pair is a
    /// `sscanf("%2hhx")`), verify the fletcher-4 `zc_word[0]`, decompress
    /// to exactly the declared length, and unpack the `nvlist`.
    ///
    /// The mirror is deliberate, quirk and all: a frame with no payload
    /// dash (`"1-2-3"`) still counts three `sscanf` fields in C, so C
    /// fails it at the checksum (`BadChecksum`), not the format — as
    /// does this decode.
    ///
    /// # Errors
    ///
    /// [`ResumeTokenError`] with the C failure class (see [`Self::to_c_aux`]).
    pub fn decode(token: &str) -> Result<Self, ResumeTokenError> {
        // C: sscanf(token, "%u-%llx-%llx-", &version, &checksum, &packed_len);
        // the count must be exactly 3.  The version is decimal (%u), the
        // checksum and the packed length are hex (%llx); a conversion with
        // no digits fails the count, but sscanf counts only *assigned*
        // items — so a missing trailing '-' ("1-2-3") still parses.
        let (version, rest) = sscanf_decimal(token).ok_or(ResumeTokenError::InvalidFormat)?;
        let rest = rest
            .strip_prefix('-')
            .ok_or(ResumeTokenError::InvalidFormat)?;
        let (checksum, rest) = sscanf_hex(rest).ok_or(ResumeTokenError::InvalidFormat)?;
        let rest = rest
            .strip_prefix('-')
            .ok_or(ResumeTokenError::InvalidFormat)?;
        let (packed_len, _rest) = sscanf_hex(rest).ok_or(ResumeTokenError::InvalidFormat)?;

        if version != RESUME_TOKEN_VERSION {
            return Err(ResumeTokenError::InvalidVersion(version));
        }

        // C: token = strrchr(token, '-') + 1; len = strlen(token) / 2 —
        // the payload is everything after the *last* '-', and a trailing
        // nibble is silently dropped.
        let hex = &token[token.rfind('-').unwrap() + 1..];
        let bytes = hex.as_bytes();
        let n_pairs = bytes.len() / 2;
        let mut compressed = Vec::with_capacity(n_pairs);
        for i in 0..n_pairs {
            // C: sscanf(token + i*2, "%2hhx", byte) — the first digit must
            // be hex (else the "payload is not hex-encoded" error); a
            // non-hex second digit is simply not consumed ("5g" → 0x05).
            let hi = (bytes[i * 2] as char)
                .to_digit(16)
                .ok_or(ResumeTokenError::PayloadNotHex)?;
            let lo = (bytes[i * 2 + 1] as char).to_digit(16).unwrap_or(0);
            compressed.push(((hi << 4) | lo) as u8);
        }

        // C: fletcher_4_native_varsize(compressed, len, &cksum);
        // cksum.zc_word[0] must match the frame's checksum.
        if fletcher4_compute(&compressed).as_words()[0] != checksum {
            return Err(ResumeTokenError::BadChecksum);
        }

        // C: zfs_alloc(packed_len); uncompress(packed, &packed_len,
        // compressed, len) — a failure, or an expansion to any other
        // length, is "decompression failed"; Rust's gzip_decompress
        // enforces the exact length.
        let packed = gzip_decompress(&compressed, packed_len as usize)
            .map_err(|_| ResumeTokenError::DecompressionFailed)?;

        // C: nvlist_unpack(packed, packed_len, &nv, KM_SLEEP).
        let nvl = Nvlist::unpack(&packed).map_err(|_| ResumeTokenError::NvlistUnpackFailed)?;

        Ok(Self::from_nvlist(&nvl))
    }

    fn from_nvlist(nvl: &Nvlist) -> Self {
        let u64 = |name: &str| nvl.get_u64(name);
        let bool = |name: &str| nvl.get(name).is_some();
        let arr = |name: &str| nvl.get_u64_array(name).unwrap_or_default().to_vec();
        Self {
            from_guid: u64(FIELD_FROMGUID),
            object: u64(FIELD_OBJECT),
            offset: u64(FIELD_OFFSET),
            bytes: u64(FIELD_BYTES),
            to_guid: u64(FIELD_TOGUID),
            to_name: nvl.get_string(FIELD_TONAME).map(String::from),
            largeblock_ok: bool(FIELD_LARGEBLOCKOK),
            embed_ok: bool(FIELD_EMBEDOK),
            compress_ok: bool(FIELD_COMPRESSOK),
            raw_ok: bool(FIELD_RAWOK),
            saved_ok: bool(FIELD_SAVEDOK),
            redact_snaps: arr(FIELD_REDACT_SNAPS),
            bookmark_redact_snaps: arr(FIELD_BOOK_REDACT_SNAPS),
        }
    }
}

// ---------------------------------------------------------------------------
// K6-7b — resumable-receive state machine (C `dmu_recv.c`) + saved-send
// ---------------------------------------------------------------------------
/// The base error message C's `zfs_send_saved` wraps every saved-send
/// failure in (`libzfs_sendrecv.c`: `snprintf(errbuf, …, "saved send
/// failed")`, passed as the `zfs_error` action). The CLI prints it as
/// `<base>: <aux>` (`zfs_verror` → `"%s: %s\n"`, action then
/// `libzfs_error_description` = the aux when one is set), so the aux texts
/// in [`SendSavedError::to_c_aux`] are the *specific* reason and this base
/// is what the CLI (K6-11) prepends.
pub const ZFS_SEND_SAVED_BASE: &str = "saved send failed";

/// A saved-send (`zfs send -t`) rejected by the dataset-state checks C's
/// `zfs_send_saved` performs after decoding both tokens
/// (`libzfs_sendrecv.c`). Each variant's [`Self::to_c_aux`] is the exact
/// `zfs_error_aux` text; the base is [`ZFS_SEND_SAVED_BASE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendSavedError {
    /// The provided token lacks `object` / `offset` / `bytes` / `toguid` —
    /// C `zfs_error_aux("provided resume token is corrupt")`.
    ProvidedTokenCorrupt,
    /// The dataset's saved token has no `toguid` — C
    /// `zfs_error_aux("dataset's resume token is corrupt")`.
    SavedTokenCorrupt,
    /// The provided token's `toguid` differs from the dataset's saved
    /// `toguid` — C `zfs_error_aux("provided resume token does not match
    /// dataset")`.
    GuidMismatch,
}

impl SendSavedError {
    /// The exact C `zfs_error_aux` text for this failure (the CLI stderr
    /// parity text; the CLI prepends [`ZFS_SEND_SAVED_BASE`]).
    #[must_use]
    pub fn to_c_aux(&self) -> String {
        match self {
            Self::ProvidedTokenCorrupt => "provided resume token is corrupt".to_string(),
            Self::SavedTokenCorrupt => "dataset's resume token is corrupt".to_string(),
            Self::GuidMismatch => "provided resume token does not match dataset".to_string(),
        }
    }
}

impl ResumeToken {
    /// The initial resumable-receive state a resumable receive writes when it
    /// begins (C `dmu_recv_begin_sync`, the `drc->drc_resumable` branch):
    /// `OBJECT = 1`, `OFFSET = 0`, `BYTES = 0`, `TOGUID = to_guid`,
    /// `TONAME = to_name`, `FROMGUID = from_guid` **only when non-zero**, and
    /// the capability booleans set exactly when their feature flag is
    /// present. The redacted-snapshot arrays are left empty — C fills
    /// `book_redact_snaps` from the stream's `BEGINNV_REDACT_FROM_SNAPS`
    /// nvlist, which the caller (the recv driver) attaches afterwards.
    #[must_use]
    pub fn receive_begin_state(
        featureflags: u64,
        to_guid: u64,
        to_name: &str,
        from_guid: u64,
    ) -> Self {
        Self {
            from_guid: (from_guid != 0).then_some(from_guid),
            object: Some(1),
            offset: Some(0),
            bytes: Some(0),
            to_guid: Some(to_guid),
            to_name: Some(to_name.to_string()),
            largeblock_ok: (featureflags & DMU_BACKUP_FEATURE_LARGE_BLOCKS) != 0,
            embed_ok: (featureflags & DMU_BACKUP_FEATURE_EMBED_DATA) != 0,
            compress_ok: (featureflags & DMU_BACKUP_FEATURE_COMPRESSED) != 0,
            raw_ok: (featureflags & DMU_BACKUP_FEATURE_RAW) != 0,
            ..Default::default()
        }
    }

    /// Advance the resumable-receive state to the object / offset / bytes
    /// just received (C `save_resume_state`). C's invariants — `object`
    /// non-zero (we only resume from data records), and `object` / `offset`
    /// / `bytes` monotonic non-decreasing in stream order — are `ASSERT`s
    /// (debug-only in C), so they are `debug_assert!`s here: `release`
    /// builds just record the new state, exactly as C does.
    ///
    /// C also `ASSERT`s `bytes_read != 0` because it uses `bytes != 0` as a
    /// "state written" flag on the ZAP entries. That flag is unneeded here —
    /// this state's presence is carried by the surrounding `Option` (it is
    /// `Some` as soon as a resumable receive begins) — so `bytes` may
    /// legitimately be `0` at the first record (the stream start).
    pub fn save_resume_state(&mut self, object: u64, offset: u64, bytes_read: u64) {
        debug_assert!(object != 0, "C ASSERT(object != 0)");
        debug_assert!(
            object >= self.object.unwrap_or(0),
            "C ASSERT3U(object, >=, ds_resume_object)"
        );
        debug_assert!(
            object != self.object.unwrap_or(0) || offset >= self.offset.unwrap_or(0),
            "C ASSERT(object != ds_resume_object || offset >= ds_resume_offset)"
        );
        debug_assert!(
            bytes_read >= self.bytes.unwrap_or(0),
            "C ASSERT3U(rwa->bytes_read, >=, ds_resume_bytes)"
        );
        self.object = Some(object);
        self.offset = Some(offset);
        self.bytes = Some(bytes_read);
    }

    /// Verify a resumed send's `BEGIN` record matches the saved state (C
    /// `resume_check`): the stream's `resume_object` / `resume_offset` must
    /// both be present and equal the saved `object` / `offset`. C returns
    /// `EINVAL` for both a missing field and a mismatch, so both map to
    /// [`Error::InvalidArgument`].
    pub fn resume_check(
        &self,
        provided_object: Option<u64>,
        provided_offset: Option<u64>,
    ) -> OxideResult<()> {
        let provided_object = provided_object.ok_or(Error::InvalidArgument)?;
        let provided_offset = provided_offset.ok_or(Error::InvalidArgument)?;
        let stored_object = self.object.ok_or(Error::InvalidArgument)?;
        let stored_offset = self.offset.ok_or(Error::InvalidArgument)?;
        if provided_object != stored_object || provided_offset != stored_offset {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }
}

/// The `zfs send -t` merge C's `zfs_send_saved` performs:
///
/// 1. If a `provided` resume token is given, require `object` / `offset` /
///    `bytes` / `toguid` all present ([`SendSavedError::ProvidedTokenCorrupt`]);
/// 2. require the dataset's `saved` token to have a `toguid`
///    ([`SendSavedError::SavedTokenCorrupt`]);
/// 3. require the two `toguid`s to match ([`SendSavedError::GuidMismatch`])
///    — in that exact order;
/// 4. unconditionally rewrite `object` / `offset` / `bytes` (from the
///    provided token, or `0` when none was given) and `toname` to the
///    dataset's own name, returning the merged token that `zfs_send_resume`
///    then feeds to the stream.
///
/// Both tokens arrive already decoded (a decode failure is
/// [`ResumeTokenError`], its aux carried by [`ResumeTokenError::to_c_aux`],
/// base [`ZFS_SEND_SAVED_BASE`]).
#[must_use]
pub fn zfs_send_saved(
    saved: ResumeToken,
    provided: Option<ResumeToken>,
    dataset_name: &str,
) -> Result<ResumeToken, SendSavedError> {
    let mut object = 0;
    let mut offset = 0;
    let mut bytes = 0;
    if let Some(resume) = provided {
        object = resume.object.ok_or(SendSavedError::ProvidedTokenCorrupt)?;
        offset = resume.offset.ok_or(SendSavedError::ProvidedTokenCorrupt)?;
        bytes = resume.bytes.ok_or(SendSavedError::ProvidedTokenCorrupt)?;
        let resume_guid = resume.to_guid.ok_or(SendSavedError::ProvidedTokenCorrupt)?;
        let saved_guid = saved.to_guid.ok_or(SendSavedError::SavedTokenCorrupt)?;
        if resume_guid != saved_guid {
            return Err(SendSavedError::GuidMismatch);
        }
    }
    let mut merged = saved;
    merged.object = Some(object);
    merged.offset = Some(offset);
    merged.bytes = Some(bytes);
    merged.to_name = Some(dataset_name.to_string());
    Ok(merged)
}

/// Encode `bytes` as lowercase hex (C's `%02x` per byte).
fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from_digit((b >> 4) as u32, 16).expect("nibble"));
        s.push(char::from_digit((b & 0x0f) as u32, 16).expect("nibble"));
    }
    s
}

/// C `sscanf("%u")`: the leading run of decimal digits (an empty run
/// fails the conversion), clamped to `u32` on overflow — sscanf clamps to
/// the type's max and still counts the conversion.  Returns the value and
/// the remainder of the string.
fn sscanf_decimal(s: &str) -> Option<(u32, &str)> {
    let n = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if n == 0 {
        return None;
    }
    let value = s[..n].parse::<u64>().unwrap_or(u64::MAX);
    Some((value.min(u32::MAX as u64) as u32, &s[n..]))
}

/// C `sscanf("%llx")`: an optional `0x`/`0X` prefix plus the leading run
/// of hex digits (an empty run fails the conversion), clamped to
/// `u64::MAX` on overflow.  Returns the value and the remainder of the
/// string.
fn sscanf_hex(s: &str) -> Option<(u64, &str)> {
    let (s, prefix) = if let Some(t) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (t, 2)
    } else {
        (s, 0)
    };
    let n = s.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
    if n == 0 {
        return None;
    }
    let value = u64::from_str_radix(&s[..n], 16).unwrap_or(u64::MAX);
    Some((value, &s[prefix + n..]))
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use oxidefs_nvpair::NvpairValue;
    use proptest::prelude::*;

    /// A full-featured resume state (every field present) — the same state
    /// the C golden probe (`tests/abi/resume_token_probe.c`) encodes, so
    /// Rust ⇄ C token comparison is field-by-field meaningful.
    fn full_token() -> ResumeToken {
        ResumeToken {
            from_guid: Some(1123581321358),
            object: Some(900),
            offset: Some(4096),
            bytes: Some(16384),
            to_guid: Some(87654321),
            to_name: Some("tank/dst".to_string()),
            largeblock_ok: true,
            embed_ok: true,
            compress_ok: true,
            raw_ok: true,
            saved_ok: false,
            redact_snaps: vec![12, 34],
            bookmark_redact_snaps: vec![56],
        }
    }

    #[test]
    fn encode_decode_roundtrip_full() {
        let t = full_token();
        let token = t.encode();
        let back = ResumeToken::decode(&token).expect("a self-encoded token decodes");
        assert_eq!(back, t);
    }

    #[test]
    fn encode_decode_roundtrip_minimal() {
        // The C `zfs_send_saved` minimum: object / offset / bytes / toguid
        // / toname, no flags, no arrays.
        let t = ResumeToken {
            object: Some(7),
            offset: Some(0),
            bytes: Some(0),
            to_guid: Some(42),
            to_name: Some("dst".to_string()),
            ..Default::default()
        };
        let back = ResumeToken::decode(&t.encode()).expect("decodes");
        assert_eq!(back, t);
        assert!(back.redact_snaps.is_empty());
        assert!(!back.largeblock_ok);
    }

    #[test]
    fn empty_token_is_still_a_valid_nvlist() {
        // C encodes whatever state it has (possibly none); the frame is
        // still well-formed.
        let t = ResumeToken::default();
        let back = ResumeToken::decode(&t.encode()).expect("decodes");
        assert_eq!(back, t);
    }

    #[test]
    fn decode_rejects_bad_version() {
        // A valid frame rebuilt with version 2.
        let token = full_token().encode();
        let rest = &token[token.find('-').unwrap() + 1..];
        let err = ResumeToken::decode(&format!("2-{rest}")).expect_err("version 2 is rejected");
        assert_eq!(err, ResumeTokenError::InvalidVersion(2));
        assert_eq!(
            err.to_c_aux(),
            "resume token is corrupt (invalid version 2)"
        );
    }

    #[test]
    fn decode_rejects_invalid_format() {
        // C `sscanf("%u-%llx-%llx-", …)` counts fewer than 3 fields.
        for bad in ["", "1", "1-", "1-2", "1-2-", "1-2-x", "x-y-z-"] {
            assert_eq!(
                ResumeToken::decode(bad),
                Err(ResumeTokenError::InvalidFormat),
                "{bad:?} must be invalid format"
            );
        }
    }

    #[test]
    fn decode_missing_payload_is_a_bad_checksum() {
        // C quirk pinned: `sscanf` still counts three fields when the
        // payload dash is absent ("1-2-3") or the payload is empty
        // ("1-2-3-"), so the genuine C decoder rejects these as a bad
        // checksum (the empty payload's fletcher-4 is 0), *not* an
        // invalid format.  The mirror must classify them the same way.
        for bad in ["1-2-3", "1-2-3-"] {
            assert_eq!(
                ResumeToken::decode(bad),
                Err(ResumeTokenError::BadChecksum),
                "{bad:?} must be a bad checksum"
            );
        }
    }

    #[test]
    fn decode_rejects_non_hex_payload() {
        // A valid frame whose payload has one non-hex digit ('g').
        let token = full_token().encode();
        let split = token.rfind('-').unwrap() + 1;
        let bad = format!("{}g{}", &token[..split], &token[split + 1..]);
        assert_eq!(
            ResumeToken::decode(&bad),
            Err(ResumeTokenError::PayloadNotHex)
        );
    }

    #[test]
    fn decode_truncated_payload_is_a_bad_checksum() {
        // A valid frame whose payload lost its final hex digit: C (and the
        // mirror) drop the trailing nibble (strlen/2), so the surviving
        // payload is simply a different one — its checksum no longer
        // matches (a PayloadNotHex would diverge from the C decoder).
        let token = full_token().encode();
        let split = token.rfind('-').unwrap();
        let bad = format!("{}-{}", &token[..split], &token[split + 2..]);
        assert_eq!(
            ResumeToken::decode(&bad),
            Err(ResumeTokenError::BadChecksum)
        );
    }

    #[test]
    fn decode_rejects_bad_checksum() {
        // A valid frame whose checksum word is bumped by one (the frame's
        // checksum field is hex, as C's `%llx` writes and reads it).
        let token = full_token().encode();
        let parts: Vec<&str> = token.splitn(4, '-').collect();
        let cksum: u64 = u64::from_str_radix(parts[1], 16).unwrap();
        let bad = format!(
            "{}-{:x}-{}-{}",
            parts[0],
            cksum.wrapping_add(1),
            parts[2],
            parts[3]
        );
        assert_eq!(
            ResumeToken::decode(&bad),
            Err(ResumeTokenError::BadChecksum)
        );
    }

    #[test]
    fn decode_rejects_bad_decompression() {
        // A valid frame whose checksum is *recomputed* over a payload that
        // is not a zlib stream: the checksum must pass, so use a payload
        // whose fletcher-4 word 0 we set explicitly.
        let payload = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let cksum = fletcher4_compute(&payload).as_words()[0];
        let hex = hex_encode(&payload);
        // Declared length (hex, as the frame carries it): something the
        // payload cannot expand to.
        let token = format!("1-{cksum:x}-9999-{hex}");
        assert_eq!(
            ResumeToken::decode(&token),
            Err(ResumeTokenError::DecompressionFailed)
        );
    }

    #[test]
    fn decode_huge_packed_len_is_decompression_failed_not_panic() {
        // Regression: a frame with a valid fletcher-4 checksum and a valid
        // zlib payload, but a declared packed length of u64::MAX. Before the
        // expansion cap in `gzip_decompress`, this allocated `usize::MAX`
        // bytes (capacity-overflow panic — a process crash); now it fails
        // with C's own failure class.
        let payload =
            gzip_compress(b"hello world, this is a packed nvlist", 6).expect("compresses");
        let cksum = fletcher4_compute(&payload).as_words()[0];
        let token = format!("1-{cksum:x}-ffffffffffffffff-{}", hex_encode(&payload));
        assert_eq!(
            ResumeToken::decode(&token),
            Err(ResumeTokenError::DecompressionFailed)
        );
    }

    #[test]
    fn decode_valid_stream_tiny_declared_len_is_decompression_failed() {
        // A valid zlib payload (the recomputed checksum passes) whose
        // declared packed length (1) is far *below* its expansion: the
        // decompressor requires the exact declared length, so this is a
        // clean DecompressionFailed — never truncated data, never a panic.
        let payload =
            gzip_compress(b"hello world, this is a packed nvlist", 6).expect("compresses");
        let cksum = fletcher4_compute(&payload).as_words()[0];
        let token = format!("1-{cksum:x}-1-{}", hex_encode(&payload));
        assert_eq!(
            ResumeToken::decode(&token),
            Err(ResumeTokenError::DecompressionFailed)
        );
    }

    // -- no-panic gate (proptest) ------------------------------------------

    proptest!(
        /// Arbitrary frames — random version / checksum / packed length /
        /// payload bytes — must never panic [`ResumeToken::decode`]: they
        /// either decode or fail with a [`ResumeTokenError`]. (The pre-fix
        /// huge-`packed_len` frame instead panicked with capacity overflow.)
        #[test]
        fn decode_never_panics(
            version in 0u32..=u32::MAX,
            cksum in any::<u64>(),
            packed_len in any::<u64>(),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let token = format!(
                "{version}-{cksum:x}-{packed_len:x}-{}",
                hex_encode(&payload)
            );
            let _ = ResumeToken::decode(&token);
        }
    );

    #[test]
    fn packed_nvlist_is_stable() {
        let t = full_token();
        assert_eq!(t.packed_nvlist(), t.to_nvlist().pack());
        // The packed nvlist starts with the native header
        // (NV_ENCODE_NATIVE=0, host endian, reserved, version=0,
        // NV_UNIQUE_NAME).
        let packed = t.packed_nvlist();
        assert_eq!(&packed[..4], &[0, 1, 0, 0]);
        assert_eq!(&packed[4..8], &0i32.to_le_bytes()); // NV_VERSION = 0
        assert_eq!(&packed[8..12], &1i32.to_le_bytes()); // NV_UNIQUE_NAME
    }

    #[test]
    fn bool_field_encodes_as_boolean_type() {
        let nvl = full_token().to_nvlist();
        let v = nvl.get(FIELD_LARGEBLOCKOK).expect("present");
        assert_eq!(*v, NvpairValue::Bool(true));
    }

    // -- K6-7b: resumable-receive state machine (C dmu_recv.c) -------------

    #[test]
    fn receive_begin_state_initial_values() {
        let t = ResumeToken::receive_begin_state(0, 87654321, "tank/dst", 0);
        // C dmu_recv_begin_sync: OBJECT=1, OFFSET=0, BYTES=0, TOGUID, TONAME.
        assert_eq!(t.object, Some(1));
        assert_eq!(t.offset, Some(0));
        assert_eq!(t.bytes, Some(0));
        assert_eq!(t.to_guid, Some(87654321));
        assert_eq!(t.to_name.as_deref(), Some("tank/dst"));
        // FROMGUID is written only when non-zero (drrb->drr_fromguid != 0).
        assert_eq!(t.from_guid, None);
        // No capability flags → no capability booleans set.
        assert!(!t.largeblock_ok && !t.embed_ok && !t.compress_ok && !t.raw_ok);
    }

    #[test]
    fn receive_begin_state_fromguid_only_when_nonzero() {
        assert_eq!(
            ResumeToken::receive_begin_state(0, 1, "d", 1123581321358).from_guid,
            Some(1123581321358)
        );
        assert_eq!(
            ResumeToken::receive_begin_state(0, 1, "d", 0).from_guid,
            None
        );
    }

    #[test]
    fn receive_begin_state_capability_flag_mapping() {
        use oxidefs_core::cabi::{
            DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA,
            DMU_BACKUP_FEATURE_LARGE_BLOCKS, DMU_BACKUP_FEATURE_RAW,
        };
        // Each flag independently maps to its capability boolean.
        let all = ResumeToken::receive_begin_state(
            DMU_BACKUP_FEATURE_LARGE_BLOCKS
                | DMU_BACKUP_FEATURE_EMBED_DATA
                | DMU_BACKUP_FEATURE_COMPRESSED
                | DMU_BACKUP_FEATURE_RAW,
            1,
            "d",
            0,
        );
        assert!(all.largeblock_ok && all.embed_ok && all.compress_ok && all.raw_ok);

        let one = ResumeToken::receive_begin_state(DMU_BACKUP_FEATURE_EMBED_DATA, 1, "d", 0);
        assert!(!one.largeblock_ok);
        assert!(one.embed_ok);
        assert!(!one.compress_ok);
        assert!(!one.raw_ok);
    }

    #[test]
    fn save_resume_state_advances() {
        let mut t = ResumeToken::receive_begin_state(0, 1, "tank/dst", 0);
        assert_eq!(t.object, Some(1));
        assert_eq!(t.offset, Some(0));
        assert_eq!(t.bytes, Some(0));
        t.save_resume_state(900, 4096, 16384);
        assert_eq!(t.object, Some(900));
        assert_eq!(t.offset, Some(4096));
        assert_eq!(t.bytes, Some(16384));
        // The identity fields survive the advance.
        assert_eq!(t.to_guid, Some(1));
        assert_eq!(t.to_name.as_deref(), Some("tank/dst"));
    }

    #[test]
    fn save_resume_state_is_monotonic() {
        let mut t = ResumeToken::receive_begin_state(0, 1, "d", 0);
        t.save_resume_state(100, 0, 1024);
        t.save_resume_state(100, 512, 2048); // same object, higher offset
        t.save_resume_state(200, 0, 4096); // higher object
        assert_eq!(t.object, Some(200));
        assert_eq!(t.offset, Some(0));
        assert_eq!(t.bytes, Some(4096));
    }

    #[test]
    fn resume_check_matches() {
        let mut t = ResumeToken::receive_begin_state(0, 1, "d", 0);
        t.save_resume_state(900, 4096, 16384);
        assert_eq!(t.resume_check(Some(900), Some(4096)), Ok(()));
    }

    #[test]
    fn resume_check_mismatch_is_einval() {
        let mut t = ResumeToken::receive_begin_state(0, 1, "d", 0);
        t.save_resume_state(900, 4096, 16384);
        assert_eq!(
            t.resume_check(Some(901), Some(4096)),
            Err(Error::InvalidArgument),
            "object mismatch"
        );
        assert_eq!(
            t.resume_check(Some(900), Some(4097)),
            Err(Error::InvalidArgument),
            "offset mismatch"
        );
    }

    #[test]
    fn resume_check_missing_provided_is_einval() {
        let mut t = ResumeToken::receive_begin_state(0, 1, "d", 0);
        t.save_resume_state(900, 4096, 16384);
        assert_eq!(
            t.resume_check(None, Some(4096)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(t.resume_check(Some(900), None), Err(Error::InvalidArgument));
        assert_eq!(t.resume_check(None, None), Err(Error::InvalidArgument));
    }

    // -- K6-7b: zfs send -t (C zfs_send_saved) -----------------------------

    /// A saved state as a resumable receive would leave it: identity + an
    /// advanced object/offset/bytes.
    fn saved_state() -> ResumeToken {
        let mut t = ResumeToken::receive_begin_state(0, 87654321, "tank/orig", 0);
        t.save_resume_state(900, 4096, 16384);
        t
    }

    #[test]
    fn zfs_send_saved_no_provided_resets_to_stream_start() {
        // C: obj/off/bytes default to 0 and toname is the dataset's own name.
        let merged = zfs_send_saved(saved_state(), None, "tank/resumed").expect("ok");
        assert_eq!(merged.object, Some(0));
        assert_eq!(merged.offset, Some(0));
        assert_eq!(merged.bytes, Some(0));
        assert_eq!(merged.to_guid, Some(87654321));
        assert_eq!(merged.to_name.as_deref(), Some("tank/resumed"));
    }

    #[test]
    fn zfs_send_saved_with_provided_uses_its_position() {
        let mut provided = ResumeToken::default();
        provided.object = Some(900);
        provided.offset = Some(4096);
        provided.bytes = Some(16384);
        provided.to_guid = Some(87654321);
        let merged = zfs_send_saved(saved_state(), Some(provided), "tank/resumed").expect("ok");
        assert_eq!(merged.object, Some(900));
        assert_eq!(merged.offset, Some(4096));
        assert_eq!(merged.bytes, Some(16384));
        assert_eq!(merged.to_name.as_deref(), Some("tank/resumed"));
    }

    #[test]
    fn zfs_send_saved_rejects_provided_without_fields() {
        // A provided token must carry object/offset/bytes/toguid; missing any
        // one is ProvidedTokenCorrupt. Strip each field, in turn.
        let base = || ResumeToken {
            object: Some(900),
            offset: Some(4096),
            bytes: Some(16384),
            to_guid: Some(87654321),
            ..Default::default()
        };
        let mut p = base();
        p.object = None;
        assert_eq!(
            zfs_send_saved(saved_state(), Some(p), "d").unwrap_err(),
            SendSavedError::ProvidedTokenCorrupt
        );
        let mut p = base();
        p.offset = None;
        assert_eq!(
            zfs_send_saved(saved_state(), Some(p), "d").unwrap_err(),
            SendSavedError::ProvidedTokenCorrupt
        );
        let mut p = base();
        p.bytes = None;
        assert_eq!(
            zfs_send_saved(saved_state(), Some(p), "d").unwrap_err(),
            SendSavedError::ProvidedTokenCorrupt
        );
        let mut p = base();
        p.to_guid = None;
        assert_eq!(
            zfs_send_saved(saved_state(), Some(p), "d").unwrap_err(),
            SendSavedError::ProvidedTokenCorrupt
        );
    }

    #[test]
    fn zfs_send_saved_rejects_saved_without_toguid() {
        let mut saved = saved_state();
        saved.to_guid = None;
        let mut provided = ResumeToken::default();
        provided.object = Some(900);
        provided.offset = Some(4096);
        provided.bytes = Some(16384);
        provided.to_guid = Some(1);
        assert_eq!(
            zfs_send_saved(saved, Some(provided), "d").unwrap_err(),
            SendSavedError::SavedTokenCorrupt
        );
    }

    #[test]
    fn zfs_send_saved_rejects_guid_mismatch() {
        let mut provided = ResumeToken::default();
        provided.object = Some(900);
        provided.offset = Some(4096);
        provided.bytes = Some(16384);
        provided.to_guid = Some(999); // ≠ saved's 87654321
        assert_eq!(
            zfs_send_saved(saved_state(), Some(provided), "d").unwrap_err(),
            SendSavedError::GuidMismatch
        );
    }

    #[test]
    fn send_saved_error_aux_texts_match_c() {
        assert_eq!(ZFS_SEND_SAVED_BASE, "saved send failed");
        assert_eq!(
            SendSavedError::ProvidedTokenCorrupt.to_c_aux(),
            "provided resume token is corrupt"
        );
        assert_eq!(
            SendSavedError::SavedTokenCorrupt.to_c_aux(),
            "dataset's resume token is corrupt"
        );
        assert_eq!(
            SendSavedError::GuidMismatch.to_c_aux(),
            "provided resume token does not match dataset"
        );
    }
}
