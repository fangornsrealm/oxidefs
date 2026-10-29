//! # Unicode normalization (the Rust port of C `u8_textprep`)
//!
//! A faithful port of the OpenZFS C Unicode normalization engine
//! (`module/unicode/u8_textprep.c`) that backs ZAP name normalization
//! (`zap_normflags != 0`): UTF-8 validation, combining-class lookup,
//! simple case conversion, canonical / compatibility decomposition, and
//! canonical composition (NFD / NFC / NFKD / NFKC), including the Hangul
//! Jamo decomposition / composition special cases.
//!
//! The table data ([`super::norm_data`]) is the Unicode 5.0.0
//! normalization data generated from the C reference header
//! (`include/sys/u8_textprep_data.h`), walked exactly as the C reader
//! walks it (b1 → b2 → b3 → b4 → final table).
//!
//! The port is byte-exact against the C reference: every algorithm,
//! sentinel, and error condition matches. The only deliberate
//! differences are bounds-checked table access (an out-of-range lookup
//! is treated as "no entry" instead of undefined behavior — unreachable
//! on the well-formed generated tables) and the absence of the
//! `U8_STRCMP_CI_LOWER` / `U8_TEXTPREP_TOLOWER` / `U8_UNICODE_320`
//! paths (all `#if 0`-disabled in the C source).
//!
//! ## Public API (the C `u8_textprep_str(9F)` / `u8_strcmp(9F)` /
//! `u8_validate(9F)` surface)
//!
//! - [`u8_textprep_str`] — normalize / case-convert a UTF-8 string;
//! - [`u8_strcmp`] — compare two UTF-8 strings with optional simple case
//!   conversion and/or normalization equivalency;
//! - [`u8_validate`] — validate a UTF-8 character (or string) and return
//!   its byte length.

use alloc::vec::Vec;

use oxidefs_core::Error;

use super::norm_data::*;

// ─────────────────────────────────────────────────────────────────────
// Errors (the C `errnum` / errno)
// ─────────────────────────────────────────────────────────────────────

/// The error conditions the C engine reports through `*errnum` (errno).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormError {
    /// `EILSEQ` — an illegal byte sequence.
    Eilseq,
    /// `EINVAL` — an incomplete character / invalid length.
    Einvalid,
    /// `EBADF` — an invalid flag combination.
    Ebadf,
    /// `ERANGE` — out of range (Unicode version / UCS-2 range).
    Erange,
}

impl NormError {
    /// The errno value (reported by the C oracle on the error paths).
    #[must_use]
    pub const fn as_errno(self) -> i32 {
        match self {
            Self::Eilseq => 84,
            Self::Einvalid => 22,
            Self::Ebadf => 9,
            Self::Erange => 34,
        }
    }
}

impl From<NormError> for Error {
    fn from(_e: NormError) -> Self {
        // Every C-engine error condition is an invalid argument at the API
        // level. (The ZAP layer maps them to `NotSupported` instead,
        // matching C `zap_name_init_str`'s `ENOTSUP`.)
        Error::InvalidArgument
    }
}

// ─────────────────────────────────────────────────────────────────────
// Flag bits (C `sys/u8_textprep.h`)
// ─────────────────────────────────────────────────────────────────────

/// Case-sensitive comparison (`U8_STRCMP_CS`).
pub const STRCMP_CS: u32 = 0x00000001;
/// Case-insensitive (upper-case folded) comparison (`U8_STRCMP_CI_UPPER`).
pub const STRCMP_CI_UPPER: u32 = 0x00000002;
/// Canonical decomposition (`U8_CANON_DECOMP`).
pub const CANON_DECOMP: u32 = 0x00000010;
/// Compatibility decomposition (`U8_COMPAT_DECOMP`).
pub const COMPAT_DECOMP: u32 = 0x00000020;
/// Canonical composition (`U8_CANON_COMP`).
pub const CANON_COMP: u32 = 0x00000040;

/// Normalization forms (`U8_STRCMP_NFD` / `NFC` / `NFKD` / `NFKC`).
pub const NFD: u32 = CANON_DECOMP;
pub const NFC: u32 = CANON_DECOMP | CANON_COMP;
pub const NFKD: u32 = COMPAT_DECOMP;
pub const NFKC: u32 = COMPAT_DECOMP | CANON_COMP;

/// Text preparation: convert to upper case (`U8_TEXTPREP_TOUPPER`).
pub const TEXTPREP_TOUPPER: u32 = STRCMP_CI_UPPER;
/// Text preparation: do not stop at NUL bytes (`U8_TEXTPREP_IGNORE_NULL`).
pub const TEXTPREP_IGNORE_NULL: u32 = 0x00010000;
/// Text preparation: pass invalid UTF-8 through (`U8_TEXTPREP_IGNORE_INVALID`).
pub const TEXTPREP_IGNORE_INVALID: u32 = 0x00020000;
/// Text preparation: do not block (`U8_TEXTPREP_NOWAIT`).
pub const TEXTPREP_NOWAIT: u32 = 0x00040000;

/// Validation flags (`U8_VALIDATE_*`).
///
/// `CHECK_ADDITIONAL` is accepted (and a no-op: the C "additional
/// characters" list is empty) and `UCS2_RANGE` is honored (reject
/// 4-byte characters).
pub const VALIDATE_ENTIRE: u32 = 0x00100000;
pub const VALIDATE_CHECK_ADDITIONAL: u32 = 0x00200000;
pub const VALIDATE_UCS2_RANGE: u32 = 0x00400000;

// ─────────────────────────────────────────────────────────────────────
// Internal constants (C `u8_textprep.c` + the data-header sentinels)
// ─────────────────────────────────────────────────────────────────────

/// The maximum possible number of bytes in a UTF-8 character.
const MB_CUR_MAX: usize = 4;
/// The maximum number of bytes in a Stream-Safe Text.
const STREAM_SAFE_TEXT_MAX: usize = 128;
/// The maximum number of characters in a combining/conjoining sequence.
const MAX_CHARS_A_SEQ: usize = 32;
/// The actual upper bound of a combining/conjoining sequence.
const UPPER_LIMIT_IN_A_SEQ: usize = 31;
/// The combining class value for a Starter.
const STARTER: u8 = 0;
/// The maximum bytes for a UCS-2 (U+0000–U+FFFF) character.
const MAX_BYTES_UCS2: usize = 3;

/// `U8_TBL_ELEMENT_NOT_DEF` — a "no entry" table element.
const TBL_NOT_DEF: u8 = 0xFF;
/// `U8_TBL_ELEMENT_FILLER` — the pair separator in composition entries.
const TBL_FILLER: u8 = 0xF7;
/// The "both canonical and compatibility" decomposition type byte.
const DECOMP_BOTH: u8 = 0xF5;
/// The "canonical decomposition" type byte.
const DECOMP_CANONICAL: u8 = 0xF6;
/// The 16-bit b4-table indicator (`U8_16BIT_TABLE_INDICATOR`).
const BIT16: u16 = 0x8000;

// -- Hangul (C `u8_textprep.c` macros) --------------------------------

const HANGUL_SYL_FIRST: u32 = 0xAC00;
const HANGUL_SYL_LAST: u32 = 0xD7A3;
const HANGUL_JAMO_L_FIRST: u32 = 0x1100;
const HANGUL_JAMO_L_LAST: u32 = 0x1112;
const HANGUL_JAMO_V_FIRST: u32 = 0x1161;
const HANGUL_JAMO_V_LAST: u32 = 0x1175;
// The T-first is 0x11A7 (not the actual U+11A8): the trailing consonant
// is optional, so the C does a pre-calculation of subtracting one.
const HANGUL_JAMO_T_FIRST: u32 = 0x11A7;
const HANGUL_JAMO_T_LAST: u32 = 0x11C2;
const HANGUL_V_COUNT: u32 = 21;
const HANGUL_VT_COUNT: u32 = 588;
const HANGUL_T_COUNT: u32 = 28;
/// The first byte of any Hangul Jamo UTF-8 sequence.
const HANGUL_JAMO_1ST_BYTE: u8 = 0xE1;

#[inline]
fn is_jamo_l(u: u32) -> bool {
    u >= HANGUL_JAMO_L_FIRST && u <= HANGUL_JAMO_L_LAST
}
#[inline]
fn is_jamo_v(u: u32) -> bool {
    u >= HANGUL_JAMO_V_FIRST && u <= HANGUL_JAMO_V_LAST
}
#[inline]
fn is_jamo_t(u: u32) -> bool {
    u > HANGUL_JAMO_T_FIRST && u <= HANGUL_JAMO_T_LAST
}
#[inline]
fn is_hangul_syllable(u: u32) -> bool {
    u >= HANGUL_SYL_FIRST && u <= HANGUL_SYL_LAST
}

/// `U8_PUT_3BYTES_INTO_UTF32` — decode three UTF-8 continuation bytes.
#[inline]
fn utf32_3bytes(b1: u8, b2: u8, b3: u8) -> u32 {
    (u32::from(b1 & 0x0F) << 12) | (u32::from(b2 & 0x3F) << 6) | u32::from(b3 & 0x3F)
}

/// `U8_SAVE_HANGUL_AS_UTF8` — encode a scalar as 3-byte UTF-8 at `i`.
#[inline]
fn save_hangul(out: &mut [u8], i: usize, b: u32) {
    out[i] = 0xE0 | ((b & 0xF000) >> 12) as u8;
    out[i + 1] = 0x80 | ((b & 0x0FC0) >> 6) as u8;
    out[i + 2] = 0x80 | (b & 0x3F) as u8;
}

/// `U8_ASCII_TOUPPER`.
#[inline]
fn ascii_toupper(c: u8) -> u8 {
    if c >= b'a' && c <= b'z' {
        c - b'a' + b'A'
    } else {
        c
    }
}

// ─────────────────────────────────────────────────────────────────────
// The three UTF-8 validation vectors (C `u8_textprep.c`, derived —
// the C tables are simple byte ranges, so they are computed at
// compile time instead of transcribed)
// ─────────────────────────────────────────────────────────────────────

const fn make_number_of_bytes() -> [i8; 256] {
    let mut t = [0i8; 256];
    let mut i = 0;
    while i < 0x80 {
        t[i] = 1;
        i += 1;
    }
    while i < 0xC2 {
        t[i] = -1; // U8_ILLEGAL_CHAR
        i += 1;
    }
    while i < 0xE0 {
        t[i] = 2;
        i += 1;
    }
    while i < 0xF0 {
        t[i] = 3;
        i += 1;
    }
    while i < 0xF5 {
        t[i] = 4;
        i += 1;
    }
    while i < 0x100 {
        t[i] = -2; // U8_OUT_OF_RANGE_CHAR
        i += 1;
    }
    t
}
/// `u8_number_of_bytes[256]` — the number of bytes in the UTF-8
/// character starting with this byte (negative: illegal / out of range).
const NUMBER_OF_BYTES: [i8; 256] = make_number_of_bytes();

const fn make_min_2nd_byte() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0xC2;
    while i <= 0xDF {
        t[i] = 0x80;
        i += 1;
    }
    t[0xE0] = 0xA0;
    i = 0xE1;
    while i <= 0xEF {
        t[i] = 0x80;
        i += 1;
    }
    t[0xF0] = 0x90;
    i = 0xF1;
    while i <= 0xF4 {
        t[i] = 0x80;
        i += 1;
    }
    t
}
/// `u8_valid_min_2nd_byte[256]`.
const VALID_MIN_2ND_BYTE: [u8; 256] = make_min_2nd_byte();

const fn make_max_2nd_byte() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0xC2;
    while i <= 0xDF {
        t[i] = 0xBF;
        i += 1;
    }
    i = 0xE0;
    while i <= 0xEF {
        t[i] = 0xBF;
        i += 1;
    }
    t[0xED] = 0x9F;
    i = 0xF0;
    while i <= 0xF3 {
        t[i] = 0xBF;
        i += 1;
    }
    t[0xF4] = 0x8F;
    t
}
/// `u8_valid_max_2nd_byte[256]`.
const VALID_MAX_2ND_BYTE: [u8; 256] = make_max_2nd_byte();

// ─────────────────────────────────────────────────────────────────────
// The normalization state (C `u8_normalization_states_t`)
// ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// `U8_STATE_START`.
    Start,
    /// `U8_STATE_HANGUL_L`.
    HangulL,
    /// `U8_STATE_HANGUL_LV`.
    HangulLv,
    /// `U8_STATE_HANGUL_LVT`.
    HangulLvt,
    /// `U8_STATE_HANGUL_V`.
    HangulV,
    /// `U8_STATE_HANGUL_T`.
    HangulT,
    /// `U8_STATE_COMBINING_MARK`.
    CombiningMark,
}

// ─────────────────────────────────────────────────────────────────────
// combining_class (C `combining_class`)
// ─────────────────────────────────────────────────────────────────────

/// The combining class of the character `s[..sz]` (C
/// `combining_class`): 0 (Starter) if `sz` is 1 or > 4 or the table has
/// no entry; the class value otherwise.
#[must_use]
fn combining_class(s: &[u8], sz: usize) -> u8 {
    let (b1, b2, b3, b4) = match sz {
        2 => (0u16, 0u16, u16::from(s[0]), u16::from(s[1])),
        3 => (0, u16::from(s[0]), u16::from(s[1]), u16::from(s[2])),
        4 => (
            u16::from(s[0]),
            u16::from(s[1]),
            u16::from(s[2]),
            u16::from(s[3]),
        ),
        _ => return 0,
    };
    let b1 = match U8_COMMON_B1_TBL.get(b1 as usize) {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return 0,
    };
    let b2 = match U8_COMBINING_CLASS_B2_TBL
        .get(b1 as usize)
        .and_then(|r| r.get(b2 as usize))
    {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return 0,
    };
    let b3 = match U8_COMBINING_CLASS_B3_TBL
        .get(b2 as usize)
        .and_then(|r| r.get(b3 as usize))
    {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return 0,
    };
    U8_COMBINING_CLASS_B4_TBL
        .get(b3 as usize)
        .and_then(|r| r.get(b4 as usize))
        .copied()
        .unwrap_or(0)
}

// ─────────────────────────────────────────────────────────────────────
// do_decomp (C `do_decomp`)
// ─────────────────────────────────────────────────────────────────────

/// Decompose the character `s[..sz]` (C `do_decomp`), writing the
/// decomposed bytes to `out` (which must be at least
/// `STREAM_SAFE_TEXT_MAX + 1` bytes) and updating the normalization
/// `state`.
///
/// Returns the number of bytes written (the input size when there is no
/// decomposition — the input bytes are already in `out` on the no-op
/// paths, as in C where `out == s` or are copied).
///
/// The canonical vs. compatibility dispatch follows the C final-table
/// layout: `(1)` compatibility-only entries start with a byte < 0xF5;
/// `(2)` canonical entries start with 0xF6; `(3)` "both" entries start
/// with 0xF5 followed by a displacement byte.
fn do_decomp(out: &mut [u8], s: &[u8], sz: usize, canonical: bool, state: &mut State) -> usize {
    let mut b1 = 0u16;
    let mut b2 = 0u16;
    let b3: u16;
    let b4: u16;
    let mut hangul: Option<u32> = None;
    match sz {
        2 => {
            b3 = u16::from(s[0]);
            b4 = u16::from(s[1]);
        }
        3 => {
            hangul = Some(utf32_3bytes(s[0], s[1], s[2]));
            b2 = u16::from(s[0]);
            b3 = u16::from(s[1]);
            b4 = u16::from(s[2]);
        }
        4 => {
            b1 = u16::from(s[0]);
            b2 = u16::from(s[1]);
            b3 = u16::from(s[2]);
            b4 = u16::from(s[3]);
        }
        _ => {
            // Fallback (should not happen if called properly).
            out[0] = s[0];
            out[1] = 0;
            *state = State::Start;
            return 1;
        }
    }

    // Echo the input into `out` first (C does `b3 = u8s[0] = s[0]; ...` up
    // front), so the no-decomposition and Hangul-Jamo echo paths below
    // already have the input bytes present in the output buffer.
    out[..sz].copy_from_slice(&s[..sz]);
    out[sz] = 0;

    // A Hangul syllable decomposes into L + V (+ T); a Hangul Jamo has no
    // further decomposition (the conjoining is done later by composition
    // / the caller). These paths `return` above, so they need `out`
    // populated.
    if let Some(u1) = hangul {
        if is_hangul_syllable(u1) {
            let v = u1 - HANGUL_SYL_FIRST;
            let l = HANGUL_JAMO_L_FIRST + v / HANGUL_VT_COUNT;
            let vw = HANGUL_JAMO_V_FIRST + (v % HANGUL_VT_COUNT) / HANGUL_T_COUNT;
            let t = v % HANGUL_T_COUNT;
            save_hangul(out, 0, l);
            save_hangul(out, 3, vw);
            if t != 0 {
                save_hangul(out, 6, HANGUL_JAMO_T_FIRST + t);
                out[9] = 0;
                *state = State::HangulLvt;
                return 9;
            }
            out[6] = 0;
            *state = State::HangulLv;
            return 6;
        }
        if is_jamo_l(u1) {
            *state = State::HangulL;
            return 3;
        }
        if is_jamo_v(u1) {
            *state = if *state == State::HangulL {
                State::HangulLv
            } else {
                State::HangulV
            };
            return 3;
        }
        if is_jamo_t(u1) {
            *state = if *state == State::HangulLv {
                State::HangulLvt
            } else {
                State::HangulT
            };
            return 3;
        }
    }

    // At this point the caller must sort out a non-Hangul state.
    *state = State::Start;

    let b1 = match U8_COMMON_B1_TBL.get(b1 as usize) {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return sz,
    };
    let b2 = match U8_DECOMP_B2_TBL
        .get(b1 as usize)
        .and_then(|r| r.get(b2 as usize))
    {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return sz,
    };
    let d = match U8_DECOMP_B3_TBL
        .get(b2 as usize)
        .and_then(|r| r.get(b3 as usize))
    {
        Some(d) => d,
        None => return sz,
    };
    let mut tbl_id = d.tbl_id;
    if tbl_id == TBL_NOT_DEF as u16 {
        return sz;
    }
    let (mut start, end) = if tbl_id >= BIT16 {
        tbl_id -= BIT16;
        let row = U8_DECOMP_B4_16BIT_TBL.get(tbl_id as usize);
        (
            row.and_then(|r| r.get(b4 as usize)).copied().unwrap_or(0) as usize,
            row.and_then(|r| r.get(b4 as usize + 1))
                .copied()
                .unwrap_or(0) as usize,
        )
    } else {
        let row = U8_DECOMP_B4_TBL.get(tbl_id as usize);
        (
            row.and_then(|r| r.get(b4 as usize)).copied().unwrap_or(0) as usize,
            row.and_then(|r| r.get(b4 as usize + 1))
                .copied()
                .unwrap_or(0) as usize,
        )
    };
    if start >= end {
        return sz;
    }

    let final_tbl = U8_DECOMP_FINAL_TBL;
    let base = d.base as usize;

    // Get the type, T, of the byte sequence.
    let t = final_tbl[base + start];
    if canonical {
        // Is the mapping only for compatibility decomposition?
        if t < DECOMP_BOTH {
            return sz;
        }
        start += 1;
        if t == DECOMP_BOTH {
            let disp = final_tbl[base + start] as usize;
            start += 1 + disp;
            let len = end - start;
            out[..len].copy_from_slice(&final_tbl[base + start..base + end]);
            out[len] = 0;
            return len;
        }
    } else {
        if t == DECOMP_BOTH {
            start += 1;
            start += final_tbl[base + start] as usize;
        } else if t == DECOMP_CANONICAL {
            start += 1;
        }
    }
    let len = end - start;
    out[..len].copy_from_slice(&final_tbl[base + start..base + end]);
    out[len] = 0;
    len
}

// ─────────────────────────────────────────────────────────────────────
// find_composition_start (C `find_composition_start`)
// ─────────────────────────────────────────────────────────────────────

/// Find the composition-mapping entry for the character `s[..sz]` (C
/// `find_composition_start`), returning its offset into the composition
/// final table, or `None`.
///
/// The entry layout (see C `do_composition`):
/// `| C | b0 | ... | bn | F | B0 | ... | Bm | F | ...` where `C` counts
/// the (mark, composite) pairs, each pair being the mark bytes, a
/// FILLER, the composite bytes, and a FILLER.
fn find_composition_start(s: &[u8], sz: usize) -> Option<usize> {
    let (b1, b2, b3, b4) = match sz {
        1 => (0u16, 0u16, 0u16, u16::from(s[0])),
        2 => (0, 0, u16::from(s[0]), u16::from(s[1])),
        3 => (0, u16::from(s[0]), u16::from(s[1]), u16::from(s[2])),
        4 => (
            u16::from(s[0]),
            u16::from(s[1]),
            u16::from(s[2]),
            u16::from(s[3]),
        ),
        _ => return None,
    };
    let b1 = *U8_COMPOSITION_B1_TBL
        .get(b1 as usize)
        .filter(|&&x| x != TBL_NOT_DEF)?;
    let b2 = *U8_COMPOSITION_B2_TBL
        .get(b1 as usize)
        .and_then(|r| r.get(b2 as usize))
        .filter(|&&x| x != TBL_NOT_DEF)?;
    let d = U8_COMPOSITION_B3_TBL
        .get(b2 as usize)
        .and_then(|r| r.get(b3 as usize))?;
    let mut tbl_id = d.tbl_id;
    if tbl_id == TBL_NOT_DEF as u16 {
        return None;
    }
    let (start, end) = if tbl_id >= BIT16 {
        tbl_id -= BIT16;
        let r = U8_COMPOSITION_B4_16BIT_TBL.get(tbl_id as usize)?;
        (
            *r.get(b4 as usize)? as usize,
            *r.get(b4 as usize + 1)? as usize,
        )
    } else {
        let r = U8_COMPOSITION_B4_TBL.get(tbl_id as usize)?;
        (
            *r.get(b4 as usize)? as usize,
            *r.get(b4 as usize + 1)? as usize,
        )
    };
    if start >= end {
        return None;
    }
    Some(d.base as usize + start)
}

// ─────────────────────────────────────────────────────────────────────
// blocked (C `blocked`)
// ─────────────────────────────────────────────────────────────────────

/// Whether the mark at index `last` is blocked by an earlier mark in the
/// sequence (C `blocked`).
#[must_use]
fn blocked(comb_class: &[u8; MAX_CHARS_A_SEQ], last: usize) -> bool {
    let my = comb_class[last];
    (1..last).any(|i| comb_class[i] >= my || comb_class[i] == STARTER)
}

// ─────────────────────────────────────────────────────────────────────
// do_composition (C `do_composition`)
// ─────────────────────────────────────────────────────────────────────

/// Canonical composition of the collected sequence in `s` (C
/// `do_composition`): compose a Starter with its following combining
/// marks where the tables allow it (including the Hangul L+V(+T)
/// conjoining), then — if the last character is a Starter — keep
/// composing it with the following source characters (advancing `off`
/// past each consumed one) until no more composition is possible.
///
/// The result is written back to `s` (composition never grows the
/// sequence). `last` is the index of the last character (not `last + 1`)
/// in `comb_class` / `start` / `disp`. Returns the composed length.
fn do_composition(
    s: &mut [u8],
    comb_class: &[u8; MAX_CHARS_A_SEQ],
    start: &[u8; MAX_CHARS_A_SEQ],
    disp: &[u8; MAX_CHARS_A_SEQ],
    last: usize,
    src: &[u8],
    off: &mut usize,
    end: usize,
) -> usize {
    let mut t = [0u8; STREAM_SAFE_TEXT_MAX + 1];
    let mut saved_marks = [0usize; MAX_CHARS_A_SEQ];

    // The "last" is the index pointing to the last character, not last+1;
    // clamp as in C.
    let last = last.min(UPPER_LIMIT_IN_A_SEQ);

    let mut i: usize = 0;
    let mut l: usize = 0;
    while i <= last {
        // The last, or any non-Starter at the beginning: no composition
        // chance — copy the character to the temporary buffer.
        if i >= last || comb_class[i] != STARTER {
            let size = disp[i] as usize;
            t[l..l + size].copy_from_slice(&s[start[i] as usize..start[i] as usize + size]);
            l += size;
            i += 1;
            continue;
        }

        // If this could be the start of Hangul Jamo, try to conjoin them.
        let st_i = start[i] as usize;
        if s[st_i] == HANGUL_JAMO_1ST_BYTE {
            let u1 = utf32_3bytes(s[st_i], s[st_i + 1], s[st_i + 2]);
            let u2 = utf32_3bytes(s[st_i + 3], s[st_i + 4], s[st_i + 5]);
            if is_jamo_l(u1) && is_jamo_v(u2) {
                let mut syllable = HANGUL_SYL_FIRST
                    + ((u1 - HANGUL_JAMO_L_FIRST) * HANGUL_V_COUNT + (u2 - HANGUL_JAMO_V_FIRST))
                        * HANGUL_T_COUNT;
                let mut ni = i + 2;
                if ni <= last {
                    let st_ni = start[ni] as usize;
                    let u3 = utf32_3bytes(s[st_ni], s[st_ni + 1], s[st_ni + 2]);
                    if is_jamo_t(u3) {
                        syllable += u3 - HANGUL_JAMO_T_FIRST;
                        ni += 1;
                    }
                }
                save_hangul(&mut t[l..], 0, syllable);
                i = ni; // C: i-- / continue / for-i++ ⇒ resume at ni
                l += 3;
                continue;
            }
        }

        // Find the composition mapping for this Starter.
        let p = match find_composition_start(&s[st_i..st_i + disp[i] as usize], disp[i] as usize) {
            Some(p) => p,
            None => {
                let size = disp[i] as usize;
                t[l..l + size].copy_from_slice(&s[st_i..st_i + size]);
                l += size;
                i += 1;
                continue;
            }
        };

        let mut saved_p = p;
        let saved_i = i;
        let saved_l = l;
        let mut saved_marks_count = 0usize;
        let final_tbl = U8_COMPOSITION_FINAL_TBL;

        loop {
            // TRY_THE_NEXT_MARK: advance to the next character and try to
            // match it against the possible (joinable) characters of the
            // entry at `saved_p`.
            i += 1;
            let size = disp[i] as usize;
            let q = &s[start[i] as usize..start[i] as usize + size];

            let mut match_found = false;
            let mut cp = saved_p;
            let c = final_tbl[cp];
            cp += 1;
            let mut cnt = c;
            while cnt > 0 {
                cnt -= 1;
                let mut k = 0;
                while k < size {
                    if final_tbl[cp] != q[k] {
                        break;
                    }
                    k += 1;
                    cp += 1;
                }
                // Have we found it?
                if k >= size && final_tbl[cp] == TBL_FILLER {
                    match_found = true;
                    l = saved_l;
                    cp += 1;
                    while final_tbl[cp] != TBL_FILLER {
                        t[l] = final_tbl[cp];
                        l += 1;
                        cp += 1;
                    }
                    break;
                }
                // No match: skip the mark's FILLER, the composite, and its
                // FILLER — on to the next pair.
                if final_tbl[cp] != TBL_FILLER {
                    while {
                        cp += 1;
                        final_tbl[cp] != TBL_FILLER
                    } {}
                }
                while {
                    cp += 1;
                    final_tbl[cp] != TBL_FILLER
                } {}
                cp += 1;
            }

            if !match_found {
                // If this was a Starter, then this is a new start: copy the
                // (uncomposable) Starter and resume the outer scan at the new
                // Starter — C does `i--; goto SAVE_THE_CHAR` then the outer
                // `for`'s single `i++`, so we must `break` to the outer
                // `while` (NOT `continue` the inner retry loop, which would
                // re-advance `i` and run past `last`).
                if comb_class[i] == STARTER {
                    i -= 1;
                    let size = disp[i] as usize;
                    t[l..l + size].copy_from_slice(&s[start[i] as usize..start[i] as usize + size]);
                    l += size;
                    i += 1;
                    break;
                }
                // Otherwise save the combining mark for later appending.
                saved_marks[saved_marks_count] = i;
                saved_marks_count += 1;
            }

            if saved_l == l {
                // No composition yet: skip blocked marks (saving them),
                // and if a non-blocked mark follows, try it against the
                // same entry.
                while i < last {
                    if blocked(comb_class, i + 1) {
                        saved_marks[saved_marks_count] = i + 1;
                        saved_marks_count += 1;
                        i += 1;
                    } else {
                        break;
                    }
                }
                if i < last {
                    continue; // TRY_THE_NEXT_MARK (with `saved_p`)
                }
            } else if i < last {
                // A composition was done: try to compose the composite
                // further. C updates `saved_p` to the composite's entry before
                // `goto TRY`, so capture it here too.
                if let Some(new_p) = find_composition_start(&t[saved_l..l], l - saved_l) {
                    saved_p = new_p;
                    continue; // TRY_THE_NEXT_MARK
                }
            }

            // No more composition possible: if nothing was composed, copy
            // the original Starter, then append the saved marks in order.
            if saved_l == l {
                let size = disp[saved_i] as usize;
                t[l..l + size]
                    .copy_from_slice(&s[start[saved_i] as usize..start[saved_i] as usize + size]);
                l += size;
            }
            for m in 0..saved_marks_count {
                let size = disp[saved_marks[m]] as usize;
                let st_m = start[saved_marks[m]] as usize;
                t[l..l + size].copy_from_slice(&s[st_m..st_m + size]);
                l += size;
            }
            i += 1; // C for-loop increment — resume the outer scan
            break;
        }
    }

    // If the last character is a Starter and the following source
    // characters can be composed with it, do so (advancing `off`) until
    // there is no more composition possible.
    if comb_class[last] == STARTER {
        let mut p = *off;
        let saved_l = l.saturating_sub(disp[last] as usize);
        let final_tbl = U8_COMPOSITION_FINAL_TBL;
        let mut safe_return = false;
        while p < end && !safe_return {
            let nob = NUMBER_OF_BYTES[src[p] as usize];
            if nob <= 1 {
                break;
            }
            let size = nob as usize;
            if p + size > end {
                break;
            }
            let saved_p = p;
            let mut tc = [0u8; MB_CUR_MAX];
            tc[..size].copy_from_slice(&src[p..p + size]);
            p += size;

            let q = match find_composition_start(&t[saved_l..l], l - saved_l) {
                Some(q) => q,
                None => {
                    p = saved_p;
                    break;
                }
            };

            let mut match_found = false;
            let mut cp = q;
            let c = final_tbl[cp];
            cp += 1;
            let mut cnt = c;
            while cnt > 0 {
                cnt -= 1;
                let mut k = 0;
                while k < size {
                    if final_tbl[cp] != tc[k] {
                        break;
                    }
                    k += 1;
                    cp += 1;
                }
                if k >= size && final_tbl[cp] == TBL_FILLER {
                    match_found = true;
                    l = saved_l;
                    cp += 1;
                    while final_tbl[cp] != TBL_FILLER {
                        // Practically impossible, but don't take chances.
                        if l >= STREAM_SAFE_TEXT_MAX {
                            p = saved_p;
                            safe_return = true;
                            break;
                        }
                        t[l] = final_tbl[cp];
                        l += 1;
                        cp += 1;
                    }
                    break;
                }
                if final_tbl[cp] != TBL_FILLER {
                    while {
                        cp += 1;
                        final_tbl[cp] != TBL_FILLER
                    } {}
                }
                while {
                    cp += 1;
                    final_tbl[cp] != TBL_FILLER
                } {}
                cp += 1;
            }

            if !match_found {
                p = saved_p;
                break;
            }
        }
        *off = p; // SAFE_RETURN
    }

    // Copy the composed sequence back (composition never grows it).
    s[..l].copy_from_slice(&t[..l]);
    s[l] = 0;
    l
}

// ─────────────────────────────────────────────────────────────────────
// do_case_conv (C `do_case_conv`, the to-upper path)
// ─────────────────────────────────────────────────────────────────────

/// The simple case conversion of the character `s[..sz]` to upper case
/// (C `do_case_conv`): the mapped bytes (a different length is
/// possible), or the input echoed when there is no mapping. `out` must
/// be at least `MB_CUR_MAX + 1` bytes. Returns the byte length.
fn case_conv_toupper(out: &mut [u8], s: &[u8], sz: usize) -> usize {
    // C `do_case_conv` seeds the output with the source bytes first: a
    // character with no mapping passes through unchanged.
    out[..sz].copy_from_slice(&s[..sz]);
    let mut b1 = 0u16;
    let mut b2 = 0u16;
    let b3: u16;
    let b4: u16;
    match sz {
        2 => {
            b3 = u16::from(s[0]);
            b4 = u16::from(s[1]);
        }
        3 => {
            b2 = u16::from(s[0]);
            b3 = u16::from(s[1]);
            b4 = u16::from(s[2]);
        }
        4 => {
            b1 = u16::from(s[0]);
            b2 = u16::from(s[1]);
            b3 = u16::from(s[2]);
            b4 = u16::from(s[3]);
        }
        // Fallback (not possible if called properly).
        _ => {
            out[0] = ascii_toupper(s[0]);
            return 1;
        }
    }

    let b1 = match U8_COMMON_B1_TBL.get(b1 as usize) {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return sz,
    };
    let b2 = match U8_CASE_COMMON_B2_TBL
        .get(b1 as usize)
        .and_then(|r| r.get(b2 as usize))
    {
        Some(v) if *v != TBL_NOT_DEF => *v,
        _ => return sz,
    };
    let d = match U8_TOUPPER_B3_TBL
        .get(b2 as usize)
        .and_then(|r| r.get(b3 as usize))
    {
        Some(d) => d,
        None => return sz,
    };
    let tbl_id = d.tbl_id;
    if tbl_id == TBL_NOT_DEF as u16 {
        return sz;
    }
    let row = U8_TOUPPER_B4_TBL.get(tbl_id as usize);
    let start_id = row.and_then(|r| r.get(b4 as usize)).copied().unwrap_or(0) as usize;
    let end_id = row
        .and_then(|r| r.get(b4 as usize + 1))
        .copied()
        .unwrap_or(0) as usize;

    // Either there is no match or an error in the table.
    if start_id >= end_id || end_id - start_id > MB_CUR_MAX {
        return sz;
    }
    let len = end_id - start_id;
    for i in 0..len {
        out[i] = U8_TOUPPER_FINAL_TBL[d.base as usize + start_id + i];
    }
    out[len] = 0;
    len
}

// ─────────────────────────────────────────────────────────────────────
// collect_a_seq (C `collect_a_seq`)
// ─────────────────────────────────────────────────────────────────────

/// Collect one (Stream-Safe) sequence of characters from `src[off..end]`
/// into `out` (at least `STREAM_SAFE_TEXT_MAX + 1` bytes), applying — in
/// this order — simple case conversion, canonical / compatibility
/// decomposition, and (only after a decomposition) canonical composition
/// (C `collect_a_seq`).
///
/// Advances `off` past the consumed source bytes (and, when canonical
/// composition pulls in following source characters, past those too).
/// Sets `*errnum` on the early-return error paths (as C does) — the
/// caller decides whether to ignore it (`U8_TEXTPREP_IGNORE_INVALID`).
///
/// Returns the byte length of the sequence (excluding the NUL that
/// terminates it).
fn collect_a_seq(
    out: &mut [u8],
    src: &[u8],
    off: &mut usize,
    end: usize,
    is_toupper: bool,
    canonical_decomp: bool,
    compatibility_decomp: bool,
    canonical_comp: bool,
    errnum: &mut Option<NormError>,
    state: &mut State,
) -> usize {
    if *off >= end {
        out[0] = 0;
        return 0;
    }

    // First: collect the first character, with case conversion if asked.
    let mut sz = NUMBER_OF_BYTES[src[*off] as usize];
    if sz < 0 {
        *errnum = Some(NormError::Eilseq);
        out[0] = src[*off];
        *off += 1;
        out[1] = 0;
        return 1;
    }
    if sz == 1 {
        out[0] = if is_toupper {
            ascii_toupper(src[*off])
        } else {
            src[*off]
        };
        *off += 1;
        out[1] = 0;
    } else if *off + sz as usize > end {
        *errnum = Some(NormError::Einvalid);
        let n = end - *off;
        out[..n].copy_from_slice(&src[*off..end]);
        *off = end;
        out[n] = 0;
        return n;
    } else {
        let s = sz as usize;
        if is_toupper {
            let i = case_conv_toupper(out, &src[*off..*off + s], s);
            *off += s;
            sz = i as i8;
        } else {
            out[..s].copy_from_slice(&src[*off..*off + s]);
            *off += s;
            out[s] = 0;
        }
    }

    // Then: canonical/compatibility decomposition, followed by an
    // optional canonical composition (only after a decomposition).
    if canonical_decomp || compatibility_decomp {
        let mut comb_class = [0u8; MAX_CHARS_A_SEQ];
        let mut start = [0u8; MAX_CHARS_A_SEQ];
        let mut disp = [0u8; MAX_CHARS_A_SEQ];
        let mut last: usize;
        let mut saved_sz: usize;
        if sz == 1 {
            *state = State::Start;
            saved_sz = 1;
            comb_class[0] = 0;
            start[0] = 0;
            disp[0] = 1;
            last = 1;
        } else {
            // do_decomp is in-place in C; stage the (≤ 4-byte) input.
            let mut tmp = [0u8; MB_CUR_MAX];
            let s_sz = sz as usize;
            tmp[..s_sz].copy_from_slice(&out[..s_sz]);
            let saved = do_decomp(out, &tmp, s_sz, canonical_decomp, state);
            saved_sz = saved;
            let mut i = 0usize;
            last = 0;
            while i < saved_sz {
                let szc = NUMBER_OF_BYTES[out[i] as usize];
                let szc = if szc > 0 { szc as usize } else { 1 };
                comb_class[last] = combining_class(&out[i..i + szc], szc);
                start[last] = i as u8;
                disp[last] = szc as u8;
                last += 1;
                i += szc;
            }

            // Decomposition yields various Hangul states but not on
            // combining marks: find out here by checking the last char.
            if *state == State::Start && comb_class[last - 1] != 0 {
                *state = State::CombiningMark;
            }
        }

        let saved_last = last;

        // Collect the following combining marks / conjoinable Jamo.
        'collect: loop {
            if *off >= end {
                break;
            }
            let mut szc = NUMBER_OF_BYTES[src[*off] as usize];
            if szc <= 1 {
                break;
            }
            if *off + szc as usize > end {
                break;
            }

            let collect_cc: u8;
            if src[*off] == HANGUL_JAMO_1ST_BYTE {
                let u1 = utf32_3bytes(src[*off], src[*off + 1], src[*off + 2]);
                if *state == State::HangulL && is_jamo_v(u1) {
                    collect_cc = 0;
                    *state = State::HangulLv;
                } else if *state == State::HangulLv && is_jamo_t(u1) {
                    collect_cc = 0;
                    *state = State::HangulLvt;
                } else {
                    collect_cc = combining_class(&src[*off..*off + szc as usize], szc as usize);
                    if collect_cc == STARTER {
                        break;
                    }
                    if *state != State::Start && *state != State::CombiningMark {
                        break;
                    }
                    *state = State::CombiningMark;
                }
            } else {
                collect_cc = combining_class(&src[*off..*off + szc as usize], szc as usize);
                if collect_cc == STARTER {
                    break;
                }
                if *state != State::Start && *state != State::CombiningMark {
                    break;
                }
                *state = State::CombiningMark;
            }

            // COLLECT_A_HANGUL: a degenerate 31-character combining
            // sequence is terminated with U+034F (CGJ) and turned into a
            // Stream-Safe Text.
            if last >= UPPER_LIMIT_IN_A_SEQ {
                // TURN_STREAM_SAFE
                *state = State::Start;
                comb_class[last] = 0;
                start[last] = saved_sz as u8;
                disp[last] = 2;
                last += 1;
                out[saved_sz] = 0xCD;
                out[saved_sz + 1] = 0x8F;
                saved_sz += 2;
                break 'collect;
            }

            // Some combining marks decompose into another mark or marks.
            if *state == State::CombiningMark {
                let k = last;
                let l = szc as usize;
                let mut uts = [0u8; STREAM_SAFE_TEXT_MAX + 1];
                let i3 = do_decomp(&mut uts, &src[*off..*off + l], l, canonical_decomp, state);
                let mut j = 0usize;
                let mut turn_stream_safe = false;
                while j < i3 {
                    let szj = NUMBER_OF_BYTES[uts[j] as usize];
                    let szj = if szj > 0 { szj as usize } else { 1 };
                    comb_class[last] = combining_class(&uts[j..j + szj], szj);
                    start[last] = (saved_sz + j) as u8;
                    disp[last] = szj as u8;
                    last += 1;
                    if last >= UPPER_LIMIT_IN_A_SEQ {
                        last = k;
                        turn_stream_safe = true;
                        break;
                    }
                    j += szj;
                }
                if turn_stream_safe {
                    // TURN_STREAM_SAFE
                    *state = State::Start;
                    comb_class[last] = 0;
                    start[last] = saved_sz as u8;
                    disp[last] = 2;
                    last += 1;
                    out[saved_sz] = 0xCD;
                    out[saved_sz + 1] = 0x8F;
                    saved_sz += 2;
                    break 'collect;
                }
                *state = State::CombiningMark;
                szc = i3 as i8;
                *off += l;
                out[saved_sz..saved_sz + i3].copy_from_slice(&uts[..i3]);
                saved_sz += i3;
            } else {
                comb_class[last] = collect_cc;
                start[last] = saved_sz as u8;
                disp[last] = szc as u8;
                last += 1;
                let l = szc as usize;
                out[saved_sz..saved_sz + l].copy_from_slice(&src[*off..*off + l]);
                *off += l;
                saved_sz += l;
            }

            // U+0345 (COMBINING GREEK YPOGEGRAMMENI) converts to U+0399
            // (GREEK CAPITAL LETTER IOTA) on the way to upper case — the
            // only special (ambiguous) case conversion of a combining
            // mark.
            if is_toupper
                && (szc as usize) >= 2
                && out[saved_sz - 2] == 0xCD
                && out[saved_sz - 1] == 0x85
            {
                out[saved_sz - 2] = 0xCE;
                out[saved_sz - 1] = 0x99;
            }
        }

        // Canonical ordering: bubble-sort the collected combining marks
        // (only the ones collected after the first character; the
        // decomposition tables already carry fully-expanded, canonically
        // ordered decompositions).
        last -= 1;
        if last >= saved_last {
            for i in 0..last {
                let mut j = last;
                while j > i {
                    if comb_class[j] != 0 && comb_class[j - 1] > comb_class[j] {
                        swap_marks(out, &mut start, &mut disp, &mut comb_class, j - 1, j);
                    }
                    j -= 1;
                }
            }
        }

        if !canonical_comp {
            out[saved_sz] = 0;
            return saved_sz;
        }

        // Now do the canonical composition (NFC / NFKC finish-up).
        do_composition(out, &comb_class, &start, &disp, last, src, off, end)
    } else {
        sz as usize
    }
}

/// `U8_SWAP_COMB_MARKS` — swap the two adjacent collected characters
/// `a` and `b = a + 1` (their bytes in `u8s`, and their bookkeeping).
fn swap_marks(
    u8s: &mut [u8],
    start: &mut [u8; MAX_CHARS_A_SEQ],
    disp: &mut [u8; MAX_CHARS_A_SEQ],
    comb_class: &mut [u8; MAX_CHARS_A_SEQ],
    a: usize,
    b: usize,
) {
    let da = disp[a] as usize;
    let db = disp[b] as usize;
    let sa = start[a] as usize;
    let sb = start[b] as usize;
    // The two characters are adjacent in the buffer, so the swap is an
    // overlapping copy — stage both into temps to avoid aliasing.
    let mut u8a = [0u8; MB_CUR_MAX];
    let mut u8b = [0u8; MB_CUR_MAX];
    u8a[..da].copy_from_slice(&u8s[sa..sa + da]);
    u8b[..db].copy_from_slice(&u8s[sb..sb + db]);
    u8s[sa..sa + db].copy_from_slice(&u8b[..db]);
    let new_sb = sa + db;
    u8s[new_sb..new_sb + da].copy_from_slice(&u8a[..da]);
    comb_class.swap(a, b);
    disp.swap(a, b);
    start[b] = new_sb as u8;
}

// ─────────────────────────────────────────────────────────────────────
// do_case_compare (C `do_case_compare`, the to-upper path)
// ─────────────────────────────────────────────────────────────────────

/// Compare `s1[..n1]` and `s2[..n2]` one character at a time, folding
/// to upper case (C `do_case_compare`, the `U8_STRCMP_CI_UPPER` path).
/// Like `strcmp`: 0 if equal, < 0 / > 0 otherwise.
fn case_compare(s1: &[u8], s2: &[u8], n1: usize, n2: usize, errnum: &mut Option<NormError>) -> i32 {
    let mut i1 = 0usize;
    let mut i2 = 0usize;
    let mut p1 = 0usize;
    let mut p2 = 0usize;
    while p1 < n1 && p2 < n2 {
        let mut sz1 = NUMBER_OF_BYTES[s1[p1] as usize];
        if sz1 < 0 {
            *errnum = Some(NormError::Eilseq);
            sz1 = 1;
        }
        let mut u8s1 = [0u8; MB_CUR_MAX + 1];
        if sz1 == 1 {
            u8s1[0] = ascii_toupper(s1[p1]);
            p1 += 1;
        } else if i1 + sz1 as usize > n1 {
            *errnum = Some(NormError::Einvalid);
            let n = n1 - i1;
            u8s1[..n].copy_from_slice(&s1[i1..n1]);
            p1 = n1;
        } else {
            let s = sz1 as usize;
            let i = case_conv_toupper(&mut u8s1, &s1[p1..p1 + s], s);
            p1 += s;
            if i != 1 {
                // Keep the first byte available for the 1-vs-1 compare;
                // the multi-byte compare below uses the whole string.
                let _ = i;
            }
        }

        let mut sz2 = NUMBER_OF_BYTES[s2[p2] as usize];
        if sz2 < 0 {
            *errnum = Some(NormError::Eilseq);
            sz2 = 1;
        }
        let mut u8s2 = [0u8; MB_CUR_MAX + 1];
        if sz2 == 1 {
            u8s2[0] = ascii_toupper(s2[p2]);
            p2 += 1;
        } else if i2 + sz2 as usize > n2 {
            *errnum = Some(NormError::Einvalid);
            let n = n2 - i2;
            u8s2[..n].copy_from_slice(&s2[i2..n2]);
            p2 = n2;
        } else {
            let s = sz2 as usize;
            case_conv_toupper(&mut u8s2, &s2[p2..p2 + s], s);
            p2 += s;
        }

        // Now compare the two characters.
        if sz1 == 1 && sz2 == 1 {
            if u8s1[0] > u8s2[0] {
                return 1;
            }
            if u8s1[0] < u8s2[0] {
                return -1;
            }
        } else {
            let f = cmp_cstr(&u8s1, &u8s2, 0);
            if f != 0 {
                return f;
            }
        }

        i1 += sz1 as usize;
        i2 += sz2 as usize;
    }

    // If we reached the end of both, they are the same; if only one, the
    // other string has something left.
    if i1 >= n1 {
        if i2 >= n2 {
            return 0;
        }
        return -1;
    }
    1
}

// ─────────────────────────────────────────────────────────────────────
// do_norm_compare (C `do_norm_compare`)
// ─────────────────────────────────────────────────────────────────────

/// Compare two UTF-8 strings by collecting one (normalized) sequence at
/// a time and comparing the sequences (C `do_norm_compare`). Like
/// `strcmp`: 0 if equal, < 0 / > 0 otherwise.
fn norm_compare(
    s1: &[u8],
    s2: &[u8],
    n1: usize,
    n2: usize,
    flag: u32,
    errnum: &mut Option<NormError>,
) -> i32 {
    let is_toupper = flag & TEXTPREP_TOUPPER != 0;
    let canonical_decomp = flag & CANON_DECOMP != 0;
    let compatibility_decomp = flag & COMPAT_DECOMP != 0;
    let canonical_comp = flag & CANON_COMP != 0;

    let mut p1 = 0usize;
    let mut p2 = 0usize;
    while p1 < n1 && p2 < n2 {
        let mut seq1 = [0u8; STREAM_SAFE_TEXT_MAX + 1];
        let mut seq2 = [0u8; STREAM_SAFE_TEXT_MAX + 1];
        let mut state1 = State::Start;
        let mut state2 = State::Start;
        let mut err1 = None;
        let mut err2 = None;

        let sz1 = if s1[p1] < 0x80 && (p1 + 1 >= n1 || s1[p1 + 1] < 0x80) {
            seq1[0] = if is_toupper {
                ascii_toupper(s1[p1])
            } else {
                s1[p1]
            };
            seq1[1] = 0;
            p1 += 1;
            1
        } else {
            let mut off1 = p1;
            let j = collect_a_seq(
                &mut seq1,
                s1,
                &mut off1,
                n1,
                is_toupper,
                canonical_decomp,
                compatibility_decomp,
                canonical_comp,
                &mut err1,
                &mut state1,
            );
            p1 = off1;
            j
        };

        let sz2 = if s2[p2] < 0x80 && (p2 + 1 >= n2 || s2[p2 + 1] < 0x80) {
            seq2[0] = if is_toupper {
                ascii_toupper(s2[p2])
            } else {
                s2[p2]
            };
            seq2[1] = 0;
            p2 += 1;
            1
        } else {
            let mut off2 = p2;
            let j = collect_a_seq(
                &mut seq2,
                s2,
                &mut off2,
                n2,
                is_toupper,
                canonical_decomp,
                compatibility_decomp,
                canonical_comp,
                &mut err2,
                &mut state2,
            );
            p2 = off2;
            j
        };

        // Record the first reported error (C keeps overwriting `*errnum`;
        // only the compare result crosses the API boundary).
        if err1.is_none() {
            *errnum = err2;
        } else {
            *errnum = err1;
        }

        // Now compare the two sequences.
        if sz1 == 1 && sz2 == 1 {
            if seq1[0] > seq2[0] {
                return 1;
            }
            if seq1[0] < seq2[0] {
                return -1;
            }
        } else {
            let result = cmp_cstr(&seq1, &seq2, 0);
            if result != 0 {
                return result;
            }
        }
    }

    // If we reached the end of both, they are the same; if only one, the
    // other string has something left.
    if p1 >= n1 {
        if p2 >= n2 {
            return 0;
        }
        return -1;
    }
    1
}

// ─────────────────────────────────────────────────────────────────────
// Public API (C `u8_validate` / `u8_strcmp` / `u8_textprep_str`)
// ─────────────────────────────────────────────────────────────────────

/// Compare two NUL-free (or NUL-terminated) byte strings the way C
/// `strcmp` / `strncmp` do: the first differing byte decides and its
/// difference is returned (glibc semantics: `*s1 − *s2` as unsigned
/// 8-bit, e.g. `"cc"` vs `"aa"` → `2`, `"ab"` vs `"abc"` → `−99`).
/// The NUL terminator of the shorter string counts as byte `0`. `n`
/// bounds the compared bytes (0 = unbounded, i.e. `strcmp`).
fn cmp_cstr(a: &[u8], b: &[u8], n: usize) -> i32 {
    let end = if n == 0 {
        a.len().max(b.len())
    } else {
        n.min(a.len().max(b.len()))
    };
    for i in 0..end {
        let c1 = *a.get(i).unwrap_or(&0) as i32;
        let c2 = *b.get(i).unwrap_or(&0) as i32;
        if c1 != c2 {
            return c1 - c2;
        }
        if c1 == 0 {
            return 0;
        }
    }
    0
}

/// Validate the UTF-8 character at the start of `input` (or the whole
/// string with [`VALIDATE_ENTIRE`]) and return its byte length (C
/// `u8_validate`; the C "additional characters" list is empty here, so
/// [`VALIDATE_CHECK_ADDITIONAL`] is a no-op).
///
/// With [`VALIDATE_UCS2_RANGE`], 4-byte characters are rejected
/// (`ERANGE`).
///
/// # Errors
///
/// [`NormError::Eilseq`] (illegal byte sequence), [`NormError::Einvalid`]
/// (truncated character), or [`NormError::Erange`] (out-of-range byte, or
/// a 4-byte character under [`VALIDATE_UCS2_RANGE`]).
#[must_use]
pub fn u8_validate(input: &[u8], flag: u32) -> Result<usize, NormError> {
    let no_need_to_validate_entire = flag & VALIDATE_ENTIRE == 0;
    let validate_ucs2_range_only = flag & VALIDATE_UCS2_RANGE != 0;
    // CHECK_ADDITIONAL walks the "additional characters" list — empty in
    // this port, so the check is a no-op (C `for (p = list; p[i]; i++)`).

    let mut off = 0usize;
    let mut ret_val = 0usize;
    while off < input.len() {
        let sz = NUMBER_OF_BYTES[input[off] as usize];
        if sz == -1 {
            return Err(NormError::Eilseq);
        }
        if sz == -2 || (validate_ucs2_range_only && (sz as usize) > MAX_BYTES_UCS2) {
            return Err(NormError::Erange);
        }
        if input.len() - off < sz as usize {
            return Err(NormError::Einvalid);
        }
        if sz == 1 {
            off += 1;
            ret_val += 1;
        } else {
            let f = input[off];
            off += 1;
            ret_val += 1;
            let s = sz as usize;
            for i in 1..s {
                let b = input[off];
                if i == 1 {
                    if b < VALID_MIN_2ND_BYTE[f as usize] || b > VALID_MAX_2ND_BYTE[f as usize] {
                        return Err(NormError::Eilseq);
                    }
                } else if b < 0x80 || b > 0xBF {
                    return Err(NormError::Eilseq);
                }
                off += 1;
                ret_val += 1;
            }
        }
        if no_need_to_validate_entire {
            break;
        }
    }
    Ok(ret_val)
}

/// Compare two UTF-8 strings like `strcmp`, with optional simple case
/// conversion and/or normalization equivalency (C `u8_strcmp`; the
/// Unicode version is fixed at the tables' Unicode 5.0.0).
///
/// `n` bounds the compared length (0 = unbounded, as in C). `flag`
/// accepts the `STRCMP_*` / `NFD` / `NFC` / `NFKD` / `NFKC` combinations;
/// an invalid combination silently falls back to `STRCMP_CS` (C records
/// `EBADF` in `*errnum` but still compares case-sensitively).
///
/// The strings must be NUL-free (or NUL-terminated with `n` bounding the
/// prefix, as in C).
#[must_use]
pub fn u8_strcmp(a: &[u8], b: &[u8], n: usize, flag: u32) -> i32 {
    let mut flag = flag;
    if flag == 0 {
        flag = STRCMP_CS;
    } else {
        let f = flag & (STRCMP_CS | STRCMP_CI_UPPER);
        if f == 0 {
            flag |= STRCMP_CS;
        } else if f != STRCMP_CS && f != STRCMP_CI_UPPER {
            flag = STRCMP_CS; // C: *errnum = EBADF; flag = CS
        }
        let f = flag & (CANON_DECOMP | COMPAT_DECOMP | CANON_COMP);
        if f != 0 && f != NFD && f != NFC && f != NFKD && f != NFKC {
            flag = STRCMP_CS; // C: *errnum = EBADF; flag = CS
        }
    }

    if flag == STRCMP_CS {
        // C: `n == 0 ? strcmp(s1, s2) : strncmp(s1, s2, n)`.
        return cmp_cstr(a, b, n);
    }

    let n1 = if n != 0 { a.len().min(n) } else { a.len() };
    let n2 = if n != 0 { b.len().min(n) } else { b.len() };

    let mut errnum = None;
    if flag == STRCMP_CI_UPPER {
        // Simple case conversion is much faster — done separately.
        return case_compare(a, b, n1, n2, &mut errnum);
    }
    norm_compare(a, b, n1, n2, flag, &mut errnum)
}

/// Normalize / case-convert a UTF-8 string (C `u8_textprep_str`; the
/// Unicode version is fixed at the tables' Unicode 5.0.0).
///
/// `flag` selects the operation: the `NFD` / `NFC` / `NFKD` / `NFKC`
/// normalization forms (an invalid combination is [`NormError::Ebadf`]),
/// optionally combined with [`TEXTPREP_TOUPPER`], and the
/// `U8_TEXTPREP_IGNORE_NULL` / `U8_TEXTPREP_IGNORE_INVALID` handling
/// flags.
///
/// Without a normalization flag the string is only case-converted (the
/// C fast path).
///
/// # Errors
///
/// [`NormError::Ebadf`] (invalid normalization-flag combination),
/// [`NormError::Eilseq`] (an illegal byte, when
/// [`TEXTPREP_IGNORE_INVALID`] is not set), or [`NormError::Einvalid`]
/// (a truncated character at the end, when [`TEXTPREP_IGNORE_INVALID`]
/// is not set).
pub fn u8_textprep_str(input: &[u8], flag: u32) -> Result<Vec<u8>, NormError> {
    let f = flag & (CANON_DECOMP | COMPAT_DECOMP | CANON_COMP);
    if f != 0 && f != NFD && f != NFC && f != NFKD && f != NFKC {
        return Err(NormError::Ebadf);
    }
    if input.is_empty() {
        return Ok(Vec::new());
    }

    let do_not_ignore_null = flag & TEXTPREP_IGNORE_NULL == 0;
    let do_not_ignore_invalid = flag & TEXTPREP_IGNORE_INVALID == 0;
    let is_toupper = flag & TEXTPREP_TOUPPER != 0;

    let mut out: Vec<u8> = Vec::with_capacity(input.len());
    let mut off = 0usize;
    let end = input.len();

    // No normalization flag: simple case conversion only (the C fast
    // path — normalization would take much more time and resource).
    if f == 0 {
        while off < end {
            if input[off] == 0 && do_not_ignore_null {
                break;
            }
            let mut sz = NUMBER_OF_BYTES[input[off] as usize];
            if sz < 0 {
                if do_not_ignore_invalid {
                    return Err(NormError::Eilseq);
                }
                sz = 1;
            }
            if sz == 1 {
                out.push(if is_toupper {
                    ascii_toupper(input[off])
                } else {
                    input[off]
                });
                off += 1;
            } else if off + sz as usize > end {
                if do_not_ignore_invalid {
                    return Err(NormError::Einvalid);
                }
                // The remaining incomplete bytes are treated as a
                // character.
                out.extend_from_slice(&input[off..end]);
                off = end;
            } else {
                let s = sz as usize;
                if is_toupper {
                    let mut tmp = [0u8; MB_CUR_MAX + 1];
                    let i = case_conv_toupper(&mut tmp, &input[off..off + s], s);
                    off += s;
                    out.extend_from_slice(&tmp[..i]);
                } else {
                    off += s;
                    out.extend_from_slice(&input[off - s..off]);
                }
            }
        }
        return Ok(out);
    }

    let canonical_decomp = flag & CANON_DECOMP != 0;
    let compatibility_decomp = flag & COMPAT_DECOMP != 0;
    let canonical_comp = flag & CANON_COMP != 0;

    while off < end {
        if input[off] == 0 && do_not_ignore_null {
            break;
        }
        // A 7-bit ASCII character that is the last, or followed by
        // another 7-bit ASCII character, is copied without going through
        // `collect_a_seq`.
        if input[off] < 0x80 && (off + 1 >= end || input[off + 1] < 0x80) {
            out.push(if is_toupper {
                ascii_toupper(input[off])
            } else {
                input[off]
            });
            off += 1;
        } else {
            let mut errnum = None;
            let mut state = State::Start;
            let mut seq = [0u8; STREAM_SAFE_TEXT_MAX + 1];
            let j = collect_a_seq(
                &mut seq,
                input,
                &mut off,
                end,
                is_toupper,
                canonical_decomp,
                compatibility_decomp,
                canonical_comp,
                &mut errnum,
                &mut state,
            );
            if errnum.is_some() && do_not_ignore_invalid {
                return Err(errnum.expect("errnum was checked"));
            }
            out.extend_from_slice(&seq[..j]);
        }
    }
    Ok(out)
}

/// Normalize `name` the way a ZAP does (C `zap_normalize`):
/// the table's `normflags` with `U8_TEXTPREP_IGNORE_NULL` and
/// `U8_TEXTPREP_IGNORE_INVALID` added, so the name is normalized to its
/// full length and invalid byte sequences pass through unmodified
/// (C `zap_impl.c`: `u8_textprep_str(name, &inlen, namenorm, &outlen,
/// normflags | U8_TEXTPREP_IGNORE_NULL | U8_TEXTPREP_IGNORE_INVALID,
/// U8_UNICODE_LATEST, &err)`).
///
/// # Errors
///
/// A [`NormError`] when the name cannot be normalized under `normflags`
/// (C: non-zero `err`, propagated to the caller as `ENOTSUP`).
pub fn zap_normalize(normflags: u64, name: &[u8]) -> Result<Vec<u8>, NormError> {
    let flags = normflags as u32 | TEXTPREP_IGNORE_NULL | TEXTPREP_IGNORE_INVALID;
    u8_textprep_str(name, flags)
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let b = s.as_bytes();
        (0..b.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    fn nfc(input: &[u8]) -> Vec<u8> {
        u8_textprep_str(input, NFC | TEXTPREP_IGNORE_NULL | TEXTPREP_IGNORE_INVALID).unwrap()
    }

    #[test]
    fn combining_class_spot_checks() {
        // U+0343 COMBINING TILDE-ACUTE → 230 (verified against C).
        assert_eq!(combining_class(&[0xCC, 0x83], 2), 230);
        // U+1AB0 (a 3-byte character with ccc 0).
        assert_eq!(combining_class(&[0xE1, 0xAB, 0xB0], 3), 0);
        // U+0301 COMBINING ACUTE ACCENT → 230.
        assert_eq!(combining_class(&[0xCC, 0x81], 2), 230);
        // Starters.
        assert_eq!(combining_class(b"a", 1), 0);
        assert_eq!(combining_class(&[0xC3, 0xA9], 2), 0);
    }

    #[test]
    fn decomposition_spot_checks() {
        let mut out = [0u8; STREAM_SAFE_TEXT_MAX + 1];
        let mut state = State::Start;

        // é U+00E9 → e (65) + U+0301 (CC 81).
        let n = do_decomp(&mut out, &[0xC3, 0xA9], 2, true, &mut state);
        assert_eq!(&out[..n], &[0x65, 0xCC, 0x81]);
        // á U+00E1 → a (61) + U+0301.
        let n = do_decomp(&mut out, &[0xC3, 0xA1], 2, true, &mut state);
        assert_eq!(&out[..n], &[0x61, 0xCC, 0x81]);
        // à U+00E0 → a (61) + U+0300 (CC 80).
        let n = do_decomp(&mut out, &[0xC3, 0xA0], 2, true, &mut state);
        assert_eq!(&out[..n], &[0x61, 0xCC, 0x80]);
        // A character with no decomposition is echoed (returns its size).
        // U+00B0 DEGREE SIGN has no canonical decomposition.
        let n = do_decomp(&mut out, &[0xC2, 0xB0], 2, true, &mut state);
        assert_eq!(n, 2);
    }

    #[test]
    fn hangul_decomposition() {
        let mut out = [0u8; STREAM_SAFE_TEXT_MAX + 1];
        let mut state = State::Start;
        // U+AC00 → L U+1100 (E1 84 80) + V U+1161 (E1 85 A1), state LV.
        let n = do_decomp(&mut out, &[0xEA, 0xB0, 0x80], 3, true, &mut state);
        assert_eq!(&out[..n], &[0xE1, 0x84, 0x80, 0xE1, 0x85, 0xA1]);
        assert_eq!(state, State::HangulLv);
        // U+AC01 → L U+1100 + V U+1161 + T U+11A8 (E1 86 A8), state LVT.
        // (C uses T_FIRST = 0x11A7 as the base, so T index 1 → 0x11A8.)
        let n = do_decomp(&mut out, &[0xEA, 0xB0, 0x81], 3, true, &mut state);
        assert_eq!(
            &out[..n],
            &[0xE1, 0x84, 0x80, 0xE1, 0x85, 0xA1, 0xE1, 0x86, 0xA8]
        );
        assert_eq!(state, State::HangulLvt);
    }

    #[test]
    fn nfc_composition_spot_checks() {
        // a + U+0301 → á (C3 A1).
        assert_eq!(nfc(&hex("61cc81")), hex("c3a1"));
        // e + U+0301 → é (C3 A9).
        assert_eq!(nfc(&hex("65cc81")), hex("c3a9"));
        // a + U+0300 → à (C3 A0).
        assert_eq!(nfc(&hex("61cc80")), hex("c3a0"));
        // é precomposed is a fixpoint.
        assert_eq!(nfc(&hex("c3a9")), hex("c3a9"));
        // NFD of é is the identity under NFC round-trip.
        assert_eq!(nfc(&nfc(&hex("c3a9"))), hex("c3a9"));
    }

    #[test]
    fn nfd_decomposition_roundtrip() {
        // NFD(é) = e + U+0301; NFC(e + U+0301) = é.
        let nfd = u8_textprep_str(&hex("c3a9"), NFD).unwrap();
        assert_eq!(nfd, hex("65cc81"));
        assert_eq!(nfc(&nfd), hex("c3a9"));
    }

    #[test]
    fn nfc_is_idempotent_on_cafe() {
        // "café" precomposed vs. decomposed — both normalize to the
        // precomposed form.
        let pre = hex("636166c3a9");
        let decomp = hex("63616665cc81");
        let n = nfc(&pre);
        assert_eq!(n, pre);
        assert_eq!(nfc(&decomp), pre);
        assert_eq!(nfc(&n), pre);
    }

    #[test]
    fn utf8_validate() {
        assert_eq!(u8_validate(b"abc", 0), Ok(1));
        assert_eq!(u8_validate(b"abc", VALIDATE_ENTIRE), Ok(3));
        assert_eq!(u8_validate(&[0xC3, 0xA9], VALIDATE_ENTIRE), Ok(2));
        assert_eq!(u8_validate(&[0xE1, 0x84, 0x80], VALIDATE_ENTIRE), Ok(3));
        assert_eq!(
            u8_validate(&[0xF0, 0x9F, 0x98, 0x80], VALIDATE_ENTIRE),
            Ok(4)
        );
        assert_eq!(u8_validate(&[0x80], 0), Err(NormError::Eilseq));
        assert_eq!(u8_validate(&[0xFF], 0), Err(NormError::Erange));
        assert_eq!(u8_validate(&[0xC3], 0), Err(NormError::Einvalid));
        assert_eq!(
            u8_validate(&[0xE0, 0x80], VALIDATE_ENTIRE),
            Err(NormError::Einvalid)
        );
        assert_eq!(
            u8_validate(&[0xF0, 0x9F, 0x98, 0x80], VALIDATE_UCS2_RANGE),
            Err(NormError::Erange)
        );
        // Overlong / surrogate.
        assert_eq!(
            u8_validate(&[0xC0, 0x80], VALIDATE_ENTIRE),
            Err(NormError::Eilseq)
        );
        assert_eq!(
            u8_validate(&[0xED, 0xA0, 0x80], VALIDATE_ENTIRE),
            Err(NormError::Eilseq)
        );
    }

    #[test]
    fn textprep_flag_validation() {
        // CANON_DECOMP | CANON_COMP without COMPAT_DECOMP = NFC (valid);
        // CANON_COMP alone is not a form.
        assert!(matches!(
            u8_textprep_str(b"a", CANON_COMP),
            Err(NormError::Ebadf)
        ));
        assert!(u8_textprep_str(b"a", 0).is_ok());
    }

    #[test]
    fn zap_normalize_adds_the_ignore_flags() {
        // The same NFC result as the explicit flag set (the ZAP path,
        // C `zap_normalize`), including the IGNORE_NULL / IGNORE_INVALID
        // pass-through behavior.
        let flags = NFC | TEXTPREP_IGNORE_NULL | TEXTPREP_IGNORE_INVALID;
        let cafe = hex("c3a9"); // café, NFC
        assert_eq!(
            zap_normalize(NFC as u64, &cafe),
            u8_textprep_str(&cafe, flags)
        );
        // Trailing invalid byte passes through (IGNORE_INVALID).
        assert_eq!(zap_normalize(NFC as u64, b"a\xc3"), Ok(b"a\xc3".to_vec()));
        // A bad flag combination fails (C: `err != 0` → ENOTSUP upstream).
        assert!(matches!(
            zap_normalize(CANON_COMP as u64, b"a"),
            Err(NormError::Ebadf)
        ));
    }

    #[test]
    fn toupper_case_conversion() {
        // é U+00E9 → É U+00C9 (C3 89) under TOUPPER.
        let up = u8_textprep_str(&hex("c3a9"), TEXTPREP_TOUPPER).unwrap();
        assert_eq!(up, hex("c389"));
        // ü U+00FF has no upper-case entry in the C table: the original
        // character must pass through unchanged (C `do_case_conv` seeds
        // the output with the source bytes before the table lookup).
        assert_eq!(
            u8_textprep_str(&hex("c39f"), TEXTPREP_TOUPPER),
            Ok(hex("c39f"))
        );
        // ASCII.
        assert_eq!(
            u8_textprep_str(b"abc", TEXTPREP_TOUPPER),
            Ok(b"ABC".to_vec())
        );
        // Mixed: normalization + upper case on é+acute is a fixpoint.
    }

    #[test]
    fn strcmp_parity_cases() {
        assert_eq!(u8_strcmp(b"abc", b"abc", 0, 0), 0);
        assert_eq!(u8_strcmp(b"abc", b"abd", 0, 0), -1);
        assert_eq!(u8_strcmp(b"abd", b"abc", 0, 0), 1);
        assert_eq!(u8_strcmp(b"abc", b"ab", 0, 0), 99); // 'c' − NUL (C byte-difference)
        assert_eq!(u8_strcmp(b"ab", b"abc", 0, 0), -99); // NUL − 'c' (C byte-difference)
        assert_eq!(u8_strcmp(b"abc", b"abd", 2, 0), 0); // n bounds
                                                        // Case-insensitive upper folding.
        assert_eq!(u8_strcmp(b"abc", b"ABC", 0, STRCMP_CI_UPPER), 0);
        // NFC equivalency: é precomposed vs. decomposed.
        assert_eq!(u8_strcmp(&hex("c3a9"), &hex("65cc81"), 0, NFC), 0);
    }
}
