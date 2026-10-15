//! FUSE wire-format primitives for OxideFS.
//!
//! This module defines the `#[repr(C)]` structures that make up the FUSE
//! protocol between the Linux kernel driver and the OxideFS userspace
//! daemon, plus the parse/encode helpers used by the main loop.
//!
//! ## Layout
//!
//! Every FUSE request and reply begins with a fixed-size header
//! ([`InHeader`] / [`OutHeader`]) followed by an opcode-specific payload.
//! The payload structures in this module mirror `include/uapi/linux/fuse.h`.
//!
//! ## Safety
//!
//! The read/write helpers operate on raw `u8` buffers supplied by the
//! caller. All pointer arithmetic is confined to `unsafe` blocks with
//! `// SAFETY:` comments.

use oxidefs_core::dataset::{Dataset, DatasetType};
use oxidefs_core::pool::Pool;
use oxidefs_ioctl::IocCmd;

// ─────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────

/// Size of [`InHeader`] in bytes (40).
pub const IN_HEADER_SIZE: usize = 40;
/// Size of [`OutHeader`] in bytes (16).
pub const OUT_HEADER_SIZE: usize = 16;
/// Maximum size of a single FUSE message (16 MiB, the kernel default).
pub const MAX_MSG_SIZE: usize = 16 * 1024 * 1024;

/// FUSE protocol version we negotiate (7.31, matching the `fuse` crate).
pub const FUSE_KERNEL_VERSION: u32 = 7;
pub const FUSE_KERNEL_MINOR_VERSION: u32 = 31;

// ── Opcodes (from include/uapi/linux/fuse.h) ────────────────────────

pub const OP_INIT: u32 = 26;
pub const OP_GETATTR: u32 = 1;
pub const OP_SETATTR: u32 = 4;
pub const OP_READLINK: u32 = 5;
pub const OP_SYMLINK: u32 = 6;
pub const OP_MKNOD: u32 = 8;
pub const OP_MKDIR: u32 = 9;
pub const OP_UNLINK: u32 = 10;
pub const OP_RMDIR: u32 = 11;
pub const OP_RENAME: u32 = 12;
pub const OP_LINK: u32 = 13;
pub const OP_OPEN: u32 = 14;
pub const OP_CREATE: u32 = 15;
pub const OP_READ: u32 = 16;
pub const OP_WRITE: u32 = 17;
pub const OP_RELEASE: u32 = 18;
pub const OP_FSYNC: u32 = 20;
pub const OP_SETXATTR: u32 = 21;
pub const OP_GETXATTR: u32 = 22;
pub const OP_LISTXATTR: u32 = 23;
pub const OP_REMOVEXATTR: u32 = 24;
pub const OP_FLUSH: u32 = 25;
pub const OP_STATFS: u32 = 36;
pub const OP_READDIR: u32 = 28;
pub const OP_RENAME2: u32 = 47;

// ── INIT flags ───────────────────────────────────────────────────────

pub const INIT_F_ASYNC_READ: u32 = 1 << 1;
pub const INIT_F_AUTO_INVAL_DATA: u32 = 1 << 5;
pub const INIT_F_MAX_PAGES: u32 = 1 << 9;
pub const INIT_F_BIG_WRITES: u32 = 1 << 12;
pub const INIT_F_PARALLEL_DIROPS: u32 = 1 << 13;

// ── Open flags (mirror POSIX) ───────────────────────────────────────

pub const FOPEN_DIRECT_IO: u32 = 1;
pub const FOPEN_KEEP_CACHE: u32 = 2;
pub const FOPEN_NOFLUSH: u32 = 4;

// ── Attr timeout ────────────────────────────────────────────────────

/// Default attribute timeout sent in replies (1 second).
pub const DEFAULT_ATTR_TIMEOUT: f64 = 1.0;

// ─────────────────────────────────────────────────────────────────────
// Header structures
// ─────────────────────────────────────────────────────────────────────

/// `fuse_in_header` from `include/uapi/linux/fuse.h`.
///
/// ```c
/// struct fuse_in_header {
///     uint32_t len;
///     uint32_t opcode;
///     uint64_t unique;
///     uint64_t pid;
///     uint32_t uid;
///     uint32_t gid;
/// };
/// ```
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InHeader {
    /// Total length of this message (header + payload).
    pub len: u32,
    /// The FUSE opcode.
    pub opcode: u32,
    /// Unique request ID (assigned by the kernel).
    pub unique: u64,
    /// PID of the calling process.
    pub pid: u64,
    /// UID of the calling process.
    pub uid: u32,
    /// GID of the calling process.
    pub gid: u32,
}

impl InHeader {
    /// Read an [`InHeader`] from the front of `buf`.
    ///
    /// Returns `None` if `buf` is too short.
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<&Self> {
        if buf.len() < IN_HEADER_SIZE {
            return None;
        }
        // SAFETY: `buf` is at least `IN_HEADER_SIZE` bytes; all fields are
        // simple integers that can be read in any alignment.
        unsafe {
            let p = buf.as_ptr() as *const Self;
            Some(&*p)
        }
    }

    /// Serialize this header into `out` (must be ≥ `IN_HEADER_SIZE`).
    pub fn to_bytes(&self, out: &mut [u8]) {
        let b = out[..IN_HEADER_SIZE].as_mut_ptr();
        // SAFETY: `b` points to a valid, writable buffer of sufficient
        // size, and all fields are simple integers.
        unsafe {
            b.add(0).cast::<u32>().write_unaligned(self.len);
            b.add(4).cast::<u32>().write_unaligned(self.opcode);
            b.add(8).cast::<u64>().write_unaligned(self.unique);
            b.add(16).cast::<u64>().write_unaligned(self.pid);
            b.add(24).cast::<u32>().write_unaligned(self.uid);
            b.add(28).cast::<u32>().write_unaligned(self.gid);
        }
    }
}

/// `fuse_out_header` from `include/uapi/linux/fuse.h`.
///
/// ```c
/// struct fuse_out_header {
///     uint32_t len;
///     int32_t  error;   // negative errno, 0 for success
///     uint64_t unique;
/// };
/// ```
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutHeader {
    /// Total length of this reply (header + payload).
    pub len: u32,
    /// Negative errno (0 = success).
    pub error: i32,
    /// Matches the `unique` of the originating request.
    pub unique: u64,
}

impl OutHeader {
    /// Serialize this header into `out` (must be ≥ `OUT_HEADER_SIZE`).
    pub fn to_bytes(&self, out: &mut [u8]) {
        let b = out[..OUT_HEADER_SIZE].as_mut_ptr();
        // SAFETY: same reasoning as `InHeader::to_bytes`.
        unsafe {
            b.add(0).cast::<u32>().write_unaligned(self.len);
            b.add(4).cast::<i32>().write_unaligned(self.error);
            b.add(8).cast::<u64>().write_unaligned(self.unique);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Payload structures
// ─────────────────────────────────────────────────────────────────────

/// `fuse_init_in` – the payload of a `FUSE_INIT` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Init {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub time_gran: u32,
    pub max_write: u32,
    pub max_pages: u16,
    pub unused: [u16; 9],
}

impl Init {
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::SIZE {
            return None;
        }
        let b = buf.as_ptr();
        // SAFETY: all fields are simple integers.
        unsafe {
            Some(Self {
                major: b.cast::<u32>().read_unaligned(),
                minor: b.add(4).cast::<u32>().read_unaligned(),
                max_readahead: b.add(8).cast::<u32>().read_unaligned(),
                flags: b.add(12).cast::<u32>().read_unaligned(),
                max_background: b.add(16).cast::<u16>().read_unaligned(),
                congestion_threshold: b.add(18).cast::<u16>().read_unaligned(),
                time_gran: b.add(20).cast::<u32>().read_unaligned(),
                max_write: b.add(24).cast::<u32>().read_unaligned(),
                max_pages: b.add(28).cast::<u16>().read_unaligned(),
                unused: *b.add(30).cast::<[u16; 9]>(),
            })
        }
    }
}

impl Init {
    const SIZE: usize = 56;
}

/// `fuse_init_out` – the reply to `FUSE_INIT`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitReply {
    pub major: u32,
    pub minor: u32,
    pub max_readahead: u32,
    pub flags: u32,
    pub max_background: u16,
    pub congestion_threshold: u16,
    pub time_gran: u32,
    pub max_write: u32,
    pub max_pages: u16,
    pub unused: [u16; 9],
}

impl InitReply {
    /// Encode this reply into `out` (must be ≥ 56 bytes).
    pub fn to_bytes(&self, out: &mut [u8]) {
        let b = out.as_mut_ptr();
        // SAFETY: all fields are simple integers.
        unsafe {
            b.cast::<u32>().write_unaligned(self.major);
            b.add(4).cast::<u32>().write_unaligned(self.minor);
            b.add(8).cast::<u32>().write_unaligned(self.max_readahead);
            b.add(12).cast::<u32>().write_unaligned(self.flags);
            b.add(16).cast::<u16>().write_unaligned(self.max_background);
            b.add(18)
                .cast::<u16>()
                .write_unaligned(self.congestion_threshold);
            b.add(20).cast::<u32>().write_unaligned(self.time_gran);
            b.add(24).cast::<u32>().write_unaligned(self.max_write);
            b.add(28).cast::<u16>().write_unaligned(self.max_pages);
            *b.add(30).cast::<[u16; 9]>() = self.unused;
        }
    }
}

/// `fuse_file_attr` – the `struct stat` equivalent used in
/// `FUSE_GETATTR`, `FUSE_CREATE`, `FUSE_MKNOD`, etc.
///
/// This mirrors `struct stat` on 64-bit Linux (x86_64).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u64,
    pub st_nlink: u64,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub st_size: u64,
    pub st_blksize: u64,
    pub st_blocks: u64,
    pub st_atime: i64,
    pub st_atimensec: i32,
    pub st_mtime: i64,
    pub st_mtimensec: i32,
    pub st_ctime: i64,
    pub st_ctimensec: i32,
    pub _padding: [i32; 2],
}

impl Stat {
    /// Size of [`Stat`] in bytes (144 on x86_64).
    pub const SIZE: usize = std::mem::size_of::<Self>();

    /// Encode this stat into `out` (must be ≥ `SIZE`).
    pub fn to_bytes(&self, out: &mut [u8]) {
        let b = out.as_mut_ptr();
        // SAFETY: `Stat` is `#[repr(C)]` with all-simple fields, so a
        // direct `std::ptr::copy` of `SIZE` bytes is valid.
        unsafe {
            std::ptr::copy_nonoverlapping(self as *const Self as *const u8, b, Self::SIZE);
        }
    }

    /// Build a [`Stat`] from a core [`Dataset`].
    ///
    /// The `st_mode` field encodes file type + permission bits:
    /// - filesystem / directory → `S_IFDIR | 0o755`
    /// - volume → `S_IFBLK | 0o660`
    /// - snapshot → `S_IFDIR | 0o555` (read-only)
    /// - clone → `S_IFDIR | 0o755`
    #[must_use]
    pub fn from_dataset(ds: &Dataset) -> Self {
        let st_mode: u64 = match ds.dataset_type {
            DatasetType::Filesystem => 0o040_755,
            DatasetType::Volume => 0o060_660,
            DatasetType::Snapshot => 0o040_555,
            DatasetType::Clone => 0o040_755,
        };
        Self {
            st_dev: 0,
            st_ino: ds.id.to_u64(),
            st_mode,
            st_nlink: 2,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            st_size: ds.stats.filesystem_size,
            st_blksize: 4096,
            st_blocks: (ds.stats.filesystem_size / 512),
            st_atime: ds.stats.last_modified as i64,
            st_atimensec: 0,
            st_mtime: ds.stats.last_modified as i64,
            st_mtimensec: 0,
            st_ctime: ds.stats.last_modified as i64,
            st_ctimensec: 0,
            _padding: [0, 0],
        }
    }

    /// Build a [`Stat`] for the pool root directory.
    #[must_use]
    pub fn from_pool(pool: &Pool) -> Self {
        Self {
            st_dev: 0,
            st_ino: pool.id.to_u64(),
            st_mode: 0o040_755,
            st_nlink: 2,
            st_uid: 0,
            st_gid: 0,
            st_rdev: 0,
            st_size: 4096,
            st_blksize: 4096,
            st_blocks: 8,
            st_atime: 0,
            st_atimensec: 0,
            st_mtime: 0,
            st_mtimensec: 0,
            st_ctime: 0,
            st_ctimensec: 0,
            _padding: [0, 0],
        }
    }
}

/// `fuse_open_out` – the reply payload to `FUSE_OPEN` / `FUSE_CREATE`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenReply {
    pub fh: u64,
    pub flags: u32,
    pub padding: u32,
}

impl OpenReply {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn to_bytes(&self, out: &mut [u8]) {
        // SAFETY: all-simple fields.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }
}

/// `fuse_statfs` – the reply payload to `FUSE_STATFS`.
///
/// ```c
/// struct fuse_statfs {
///     uint64_t blocks;
///     uint64_t bfree;
///     uint64_t bavail;
///     uint64_t files;
///     uint64_t ffree;
///     uint32_t bsize;
///     uint32_t namelen;
///     uint32_t frsize;
/// };
/// ```
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Statfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}

impl Statfs {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn to_bytes(&self, out: &mut [u8]) {
        // SAFETY: all-simple fields.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }

    /// Build a [`Statfs`] from a core [`Pool`]'s stats.
    #[must_use]
    pub fn from_pool(pool: &Pool) -> Self {
        let bsize = 512u64;
        let blocks = pool.stats.capacity / bsize;
        let free = pool.stats.free / bsize;
        Self {
            blocks,
            bfree: free,
            bavail: free,
            files: pool.config.datasets.len() as u64,
            ffree: 1_000_000,
            bsize: bsize as u32,
            namelen: 255,
            frsize: bsize as u32,
        }
    }

    /// Build a [`Statfs`] from a core [`Dataset`]'s stats.
    #[must_use]
    pub fn from_dataset(ds: &Dataset) -> Self {
        let bsize = 512u64;
        let blocks = ds.stats.filesystem_size / bsize;
        let free = ds.stats.available / bsize;
        Self {
            blocks,
            bfree: free,
            bavail: free,
            files: ds.stats.file_count,
            ffree: 1_000_000,
            bsize: bsize as u32,
            namelen: 255,
            frsize: bsize as u32,
        }
    }
}

/// `fuse_write_in` – the payload of a `FUSE_WRITE` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteIn {
    pub fh: u64,
    pub offset: u64,
    pub mode: u32,
    pub flags: u32,
    pub total: u32,
    pub padding: u32,
}

/// `fuse_read_in` – the payload of a `FUSE_READ` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadIn {
    pub fh: u64,
    pub offset: u64,
    pub size: u32,
    pub mode: u32,
    pub total: u32,
    pub padding: u32,
}

/// `fuse_open_in` – the payload of a `FUSE_OPEN` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenIn {
    pub fh: u64,
    pub flags: u32,
    pub mode: u32,
}

/// `fuse_mkdir_in` – the payload of a `FUSE_MKDIR` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MkdirIn {
    pub mode: u32,
    pub umask: u32,
}

/// `fuse_link_in` – the payload of a `FUSE_LINK` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkIn {
    pub oldnodeid: u64,
}

/// `fuse_rename_in` – the payload of a `FUSE_RENAME` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenameIn {
    pub newdir: u64,
    pub noreplace: u32,
    pub padding: u32,
}

/// `fuse_setattr_in` – the payload of a `FUSE_SETATTR` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetattrIn {
    pub valid: u32,
    pub padding: u32,
    pub size: u64,
    pub atime: i64,
    pub atimensec: i32,
    pub mtime: i64,
    pub mtimensec: i32,
    pub ctime: i64,
    pub ctimensec: i32,
    pub mode: u32,
    pub unused4: u32,
    pub uid: u32,
    pub gid: u32,
    pub unused6: u32,
}

/// `fuse_create_in` – the payload of a `FUSE_CREATE` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateIn {
    pub mode: u32,
    pub flags: u32,
}

/// `fuse_lseek_in` – the payload of a `FUSE_LSEEK` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LseekIn {
    pub fh: u64,
    pub offset: u64,
    pub whence: u32,
    pub padding: u32,
}

/// `fuse_ioctl_in` – the payload of a `FUSE_IOCTL` request.
///
/// This is the mechanism through which the CLI tools (`opool`, `ofs`)
/// pass `IocCmd` + JSON payload to the FUSE daemon when running with
/// `--mount`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoctlIn {
    pub cmd: u32,
    pub arg: u64,
    pub size: u32,
    pub output_size: u32,
}

impl IoctlIn {
    /// Size of [`IoctlIn`] in bytes (20).
    pub const SIZE: usize = std::mem::size_of::<Self>();
}

/// `fuse_getxattr_in` – the payload of a `FUSE_GETXATTR` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GetxattrIn {
    pub size: u32,
    pub padding: u32,
}

/// `fuse_setxattr_in` – the payload of a `FUSE_SETXATTR` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetxattrIn {
    pub size: u32,
    pub flags: u32,
}

/// `fuse_release_in` – the payload of a `FUSE_RELEASE` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseIn {
    pub fh: u64,
    pub flags: u32,
    pub release_flags: u32,
    pub lock_owner: u64,
    pub keep_alive: u32,
    pub padding: u32,
}

/// `fuse_fsync_in` – the payload of a `FUSE_FSYNC` request.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsyncIn {
    pub fh: u64,
    pub flags: u32,
    pub padding: u32,
}

// ─────────────────────────────────────────────────────────────────────
// Message
// ─────────────────────────────────────────────────────────────────────

/// A parsed FUSE request: header + typed payload.
///
/// The `payload` field is the opcode-specific structure extracted from
/// the raw byte buffer. For opcodes that carry a `name` string
/// (e.g. `FUSE_LOOKUP`, `FUSE_CREATE`, `FUSE_UNLINK`), the name is
/// stored separately.
#[derive(Debug, Clone)]
pub struct InMessage {
    /// The request header.
    pub header: InHeader,
    /// The opcode-specific payload (if applicable).
    pub payload: Option<Message>,
    /// The name string (for name-bearing opcodes).
    pub name: Option<String>,
    /// The raw payload bytes (after the header, before the name).
    /// Used by `FUSE_READ` / `FUSE_WRITE` which carry data buffers.
    pub raw_payload: Vec<u8>,
}

/// Discriminated union of opcode payloads.
#[derive(Debug, Clone)]
pub enum Message {
    Init(Init),
    Getattr,
    Setattr(SetattrIn),
    Mknod,
    Mkdir(MkdirIn),
    Unlink,
    Rmdir,
    Rename,
    Open(OpenIn),
    Create(CreateIn),
    Read(ReadIn),
    Write(WriteIn),
    Release(ReleaseIn),
    Fsync(FsyncIn),
    Statfs,
    Getxattr(GetxattrIn),
    Setxattr(SetxattrIn),
    Ioctl(IoctlIn),
    Flush,
    /// An unrecognized opcode.
    Unknown {
        opcode: u32,
    },
}

impl InMessage {
    /// Parse a FUSE request from a raw byte buffer.
    ///
    /// Returns `Err(Error::InvalidArgument)` if the buffer is too short
    /// or the opcode is not recognized.
    pub fn parse(buf: &[u8]) -> oxidefs_core::OxideResult<Self> {
        use oxidefs_core::Error;

        let header = InHeader::from_bytes(buf)
            .copied()
            .ok_or_else(|| Error::InvalidArgument)?;

        let payload_start = IN_HEADER_SIZE;
        let payload_bytes = &buf[payload_start..];

        let (payload, name, raw_payload) = match header.opcode {
            OP_INIT => (
                Some(Message::Init(
                    Init::from_bytes(payload_bytes).ok_or_else(|| Error::InvalidArgument)?,
                )),
                None,
                Vec::new(),
            ),
            OP_GETATTR => (Some(Message::Getattr), None, Vec::new()),
            OP_STATFS => (Some(Message::Statfs), None, Vec::new()),
            OP_FLUSH => (Some(Message::Flush), None, Vec::new()),
            OP_READ => {
                if payload_bytes.len() >= std::mem::size_of::<ReadIn>() {
                    let r = ReadIn::from_bytes(payload_bytes).unwrap();
                    (Some(Message::Read(r)), None, Vec::new())
                } else {
                    (
                        Some(Message::Read(ReadIn {
                            fh: 0,
                            offset: 0,
                            size: 0,
                            mode: 0,
                            total: 0,
                            padding: 0,
                        })),
                        None,
                        Vec::new(),
                    )
                }
            }
            OP_WRITE => {
                let (w, data) = if payload_bytes.len() >= std::mem::size_of::<WriteIn>() {
                    let wi = WriteIn::from_bytes(payload_bytes).unwrap();
                    let data_start = std::mem::size_of::<WriteIn>();
                    let data = if payload_bytes.len() > data_start {
                        payload_bytes[data_start..].to_vec()
                    } else {
                        Vec::new()
                    };
                    (wi, data)
                } else {
                    (
                        WriteIn {
                            fh: 0,
                            offset: 0,
                            mode: 0,
                            flags: 0,
                            total: 0,
                            padding: 0,
                        },
                        Vec::new(),
                    )
                };
                (Some(Message::Write(w)), None, data)
            }
            OP_OPEN => {
                if payload_bytes.len() >= std::mem::size_of::<OpenIn>() {
                    (
                        Some(Message::Open(OpenIn::from_bytes(payload_bytes).unwrap())),
                        None,
                        Vec::new(),
                    )
                } else {
                    (
                        Some(Message::Open(OpenIn {
                            fh: 0,
                            flags: 0,
                            mode: 0,
                        })),
                        None,
                        Vec::new(),
                    )
                }
            }
            OP_CREATE => {
                let create_in = if payload_bytes.len() >= std::mem::size_of::<CreateIn>() {
                    CreateIn::from_bytes(payload_bytes).unwrap()
                } else {
                    CreateIn { mode: 0, flags: 0 }
                };
                let name = extract_name(payload_bytes, std::mem::size_of::<CreateIn>());
                (Some(Message::Create(create_in)), name, Vec::new())
            }
            OP_MKDIR => {
                if payload_bytes.len() >= std::mem::size_of::<MkdirIn>() {
                    (
                        Some(Message::Mkdir(MkdirIn::from_bytes(payload_bytes).unwrap())),
                        extract_name(payload_bytes, std::mem::size_of::<MkdirIn>()),
                        Vec::new(),
                    )
                } else {
                    (
                        Some(Message::Mkdir(MkdirIn { mode: 0, umask: 0 })),
                        None,
                        Vec::new(),
                    )
                }
            }
            OP_UNLINK => (None, extract_name(payload_bytes, 0), Vec::new()),
            OP_RMDIR => (None, extract_name(payload_bytes, 0), Vec::new()),
            OP_RENAME => {
                // rename: two names (old, new)
                let (old, _new) = extract_two_names(payload_bytes);
                (None, old, Vec::new())
            }
            OP_RELEASE => {
                if payload_bytes.len() >= std::mem::size_of::<ReleaseIn>() {
                    (
                        Some(Message::Release(
                            ReleaseIn::from_bytes(payload_bytes).unwrap(),
                        )),
                        None,
                        Vec::new(),
                    )
                } else {
                    (
                        Some(Message::Release(ReleaseIn {
                            fh: 0,
                            flags: 0,
                            release_flags: 0,
                            lock_owner: 0,
                            keep_alive: 0,
                            padding: 0,
                        })),
                        None,
                        Vec::new(),
                    )
                }
            }
            OP_FSYNC => {
                if payload_bytes.len() >= std::mem::size_of::<FsyncIn>() {
                    (
                        Some(Message::Fsync(FsyncIn::from_bytes(payload_bytes).unwrap())),
                        None,
                        Vec::new(),
                    )
                } else {
                    (
                        Some(Message::Fsync(FsyncIn {
                            fh: 0,
                            flags: 0,
                            padding: 0,
                        })),
                        None,
                        Vec::new(),
                    )
                }
            }
            OP_GETXATTR => {
                if payload_bytes.len() >= std::mem::size_of::<GetxattrIn>() {
                    (
                        Some(Message::Getxattr(
                            GetxattrIn::from_bytes(payload_bytes).unwrap(),
                        )),
                        extract_name(payload_bytes, std::mem::size_of::<GetxattrIn>()),
                        Vec::new(),
                    )
                } else {
                    (
                        Some(Message::Getxattr(GetxattrIn {
                            size: 0,
                            padding: 0,
                        })),
                        None,
                        Vec::new(),
                    )
                }
            }
            OP_SETXATTR => {
                if payload_bytes.len() >= std::mem::size_of::<SetxattrIn>() {
                    (
                        Some(Message::Setxattr(
                            SetxattrIn::from_bytes(payload_bytes).unwrap(),
                        )),
                        extract_name(payload_bytes, std::mem::size_of::<SetxattrIn>()),
                        Vec::new(),
                    )
                } else {
                    (
                        Some(Message::Setxattr(SetxattrIn { size: 0, flags: 0 })),
                        None,
                        Vec::new(),
                    )
                }
            }
            _ => (
                Some(Message::Unknown {
                    opcode: header.opcode,
                }),
                None,
                Vec::new(),
            ),
        };

        Ok(Self {
            header,
            payload,
            name,
            raw_payload,
        })
    }
}

// ─────────────────────────────────────────────────────────────────────
// Payload trait helpers
// ─────────────────────────────────────────────────────────────────────

/// Helper trait for reading `#[repr(C)]` payload structs from a byte buffer.
trait FromBytes {
    /// Read a value from the front of `buf`. Returns `None` if too short.
    fn from_bytes(buf: &[u8]) -> Option<Self>
    where
        Self: Sized;
}

macro_rules! impl_from_bytes {
    ($ty:ty, $size:expr) => {
        impl FromBytes for $ty {
            fn from_bytes(buf: &[u8]) -> Option<Self> {
                if buf.len() < $size {
                    return None;
                }
                // SAFETY: $ty is #[repr(C)] with only simple integer fields,
                // so reading $size bytes is valid.
                unsafe {
                    let mut val = std::mem::MaybeUninit::<$ty>::uninit();
                    std::ptr::copy_nonoverlapping(
                        buf.as_ptr(),
                        val.as_mut_ptr().cast::<u8>(),
                        $size,
                    );
                    Some(val.assume_init())
                }
            }
        }
    };
}

impl_from_bytes!(ReadIn, std::mem::size_of::<ReadIn>());
impl_from_bytes!(WriteIn, std::mem::size_of::<WriteIn>());
impl_from_bytes!(OpenIn, std::mem::size_of::<OpenIn>());
impl_from_bytes!(CreateIn, std::mem::size_of::<CreateIn>());
impl_from_bytes!(MkdirIn, std::mem::size_of::<MkdirIn>());
impl_from_bytes!(SetattrIn, std::mem::size_of::<SetattrIn>());
impl_from_bytes!(ReleaseIn, std::mem::size_of::<ReleaseIn>());
impl_from_bytes!(FsyncIn, std::mem::size_of::<FsyncIn>());
impl_from_bytes!(GetxattrIn, std::mem::size_of::<GetxattrIn>());
impl_from_bytes!(SetxattrIn, std::mem::size_of::<SetxattrIn>());

/// Extract a NUL-terminated name string from `buf` starting at `offset`.
fn extract_name(buf: &[u8], offset: usize) -> Option<String> {
    if offset >= buf.len() {
        return None;
    }
    let slice = &buf[offset..];
    let nul = slice.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&slice[..nul]).to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Extract two NUL-terminated names from a `FUSE_RENAME` payload.
fn extract_two_names(buf: &[u8]) -> (Option<String>, Option<String>) {
    let old = extract_name(buf, 0);
    if old.is_none() {
        return (None, None);
    }
    let nul_pos = match buf.iter().position(|&b| b == 0) {
        Some(pos) => pos,
        None => return (old, None),
    };
    let new = extract_name(buf, nul_pos + 1);
    (old, new)
}

// ─────────────────────────────────────────────────────────────────────
// Reply encoding
// ─────────────────────────────────────────────────────────────────────

/// Result of an encode operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OxideResultEncoded {
    /// Success; the buffer contains a valid reply of the given length.
    Ok(usize),
    /// The output buffer was too small.
    BufferTooSmall,
}

/// Encode a FUSE reply: `OutHeader` + payload.
///
/// Returns the total number of bytes written to `out`.
///
/// # Arguments
///
/// * `out` – the output buffer (must be ≥ `OUT_HEADER_SIZE + payload_len`).
/// * `unique` – the `unique` ID from the originating request.
/// * `err` – the negative errno (0 for success).
/// * `payload` – the opcode-specific reply payload (empty for error-only replies).
///
/// # Returns
///
/// The total length of the encoded reply.
pub fn encode_reply(out: &mut [u8], unique: u64, err: i32, payload: &[u8]) -> OxideResultEncoded {
    if out.len() < OUT_HEADER_SIZE + payload.len() {
        return OxideResultEncoded::BufferTooSmall;
    }
    let total = OUT_HEADER_SIZE + payload.len();
    let header = OutHeader {
        len: total as u32,
        error: err,
        unique,
    };
    header.to_bytes(out);
    out[OUT_HEADER_SIZE..total].copy_from_slice(payload);
    OxideResultEncoded::Ok(total)
}

/// Encode a control-plane ioctl reply: the `IocCmd` number + JSON payload
/// encoded as a byte string.
///
/// This is used when the CLI tools pass `--mount` and the FUSE daemon
/// dispatches the command via `dispatch_control`.
pub fn encode_ioctl_reply(
    out: &mut [u8],
    unique: u64,
    cmd: IocCmd,
    payload_json: &str,
) -> OxideResultEncoded {
    let json_bytes = payload_json.as_bytes();
    let total_payload = 4 + json_bytes.len(); // cmd_num (u32) + json
    if out.len() < OUT_HEADER_SIZE + total_payload {
        return OxideResultEncoded::BufferTooSmall;
    }
    let total = OUT_HEADER_SIZE + total_payload;
    let header = OutHeader {
        len: total as u32,
        error: 0,
        unique,
    };
    header.to_bytes(out);
    let cmd_bytes = cmd.to_u32().to_ne_bytes();
    out[OUT_HEADER_SIZE..OUT_HEADER_SIZE + 4].copy_from_slice(&cmd_bytes);
    let json_off = OUT_HEADER_SIZE + 4;
    out[json_off..json_off + json_bytes.len()].copy_from_slice(json_bytes);
    OxideResultEncoded::Ok(total)
}

// ─────────────────────────────────────────────────────────────────────
// Deserialization helpers (reply payload bytes → value)
// ─────────────────────────────────────────────────────────────────────

impl Stat {
    /// Read a [`Stat`] from the front of `buf`.
    ///
    /// Returns `None` if `buf` is too short.
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::SIZE {
            return None;
        }
        // SAFETY: `Stat` is `#[repr(C)]` with all-simple integer fields,
        // and `buf` is at least `SIZE` bytes, so reading through a
        // reinterpreted pointer is valid.
        unsafe { Some(*(buf.as_ptr() as *const Self)) }
    }
}

impl Statfs {
    /// Read a [`Statfs`] from the front of `buf`.
    ///
    /// Returns `None` if `buf` is too short.
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::SIZE {
            return None;
        }
        // SAFETY: `Statfs` is `#[repr(C)]` with all-simple integer
        // fields, and `buf` is at least `SIZE` bytes.
        unsafe { Some(*(buf.as_ptr() as *const Self)) }
    }
}

impl InitReply {
    /// Read an [`InitReply`] from the front of `buf`.
    ///
    /// Returns `None` if `buf` is too short.
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < std::mem::size_of::<Self>() {
            return None;
        }
        // SAFETY: all fields are simple integers.
        unsafe { Some(*(buf.as_ptr() as *const Self)) }
    }
}

impl OpenReply {
    /// Read an [`OpenReply`] from the front of `buf`.
    ///
    /// Returns `None` if `buf` is too short.
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::SIZE {
            return None;
        }
        // SAFETY: all fields are simple integers.
        unsafe { Some(*(buf.as_ptr() as *const Self)) }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::dataset::DatasetType;
    use oxidefs_core::pool::Pool;
    use oxidefs_core::types::{DatasetId, PoolId};

    // ── InHeader roundtrip ──────────────────────────────────────────

    #[test]
    fn in_header_roundtrip() {
        let h = InHeader {
            len: 80,
            opcode: OP_INIT,
            unique: 1,
            pid: 12345,
            uid: 1000,
            gid: 1000,
        };
        let mut buf = vec![0u8; IN_HEADER_SIZE];
        h.to_bytes(&mut buf);
        let back = InHeader::from_bytes(&buf).unwrap();
        assert_eq!(h, *back);
    }

    #[test]
    fn in_header_too_short() {
        let buf = [0u8; 10];
        assert!(InHeader::from_bytes(&buf).is_none());
    }

    // ── OutHeader roundtrip ─────────────────────────────────────────

    #[test]
    fn out_header_roundtrip() {
        let h = OutHeader {
            len: 16,
            error: -5,
            unique: 42,
        };
        let mut buf = vec![0u8; OUT_HEADER_SIZE];
        h.to_bytes(&mut buf);
        // Manually verify the bytes.

        assert_eq!(&buf[0..4], &16u32.to_ne_bytes());
        assert_eq!(&buf[4..8], &(-5i32).to_ne_bytes());
        assert_eq!(&buf[8..16], &42u64.to_ne_bytes());
    }

    // ── Init parse ──────────────────────────────────────────────────

    #[test]
    fn init_parse() {
        let init = Init {
            major: 7,
            minor: 31,
            max_readahead: 128 * 1024,
            flags: INIT_F_ASYNC_READ,
            max_background: 128,
            congestion_threshold: 128,
            time_gran: 1,
            max_write: 16 * 1024 * 1024,
            max_pages: 4096,
            unused: [0; 9],
        };
        let mut buf = vec![0u8; 56];
        // Encode Init manually (we don't have to_bytes for Init, use the raw layout)
        // SAFETY: Init is repr(C) with simple fields.
        unsafe {
            std::ptr::copy_nonoverlapping(&init as *const Init as *const u8, buf.as_mut_ptr(), 56);
        }
        let parsed = Init::from_bytes(&buf).unwrap();
        assert_eq!(parsed.major, 7);
        assert_eq!(parsed.minor, 31);
        assert_eq!(parsed.max_readahead, 128 * 1024);
    }

    // ── Full FUSE_INIT message parse ────────────────────────────────

    #[test]
    fn fuse_init_message_parse() {
        let mut buf = vec![0u8; IN_HEADER_SIZE + 56];
        let h = InHeader {
            len: (IN_HEADER_SIZE + 56) as u32,
            opcode: OP_INIT,
            unique: 1,
            pid: 1,
            uid: 0,
            gid: 0,
        };
        h.to_bytes(&mut buf);

        let init = Init {
            major: 7,
            minor: 31,
            max_readahead: 128 * 1024,
            flags: INIT_F_ASYNC_READ,
            max_background: 128,
            congestion_threshold: 128,
            time_gran: 1,
            max_write: 16 * 1024 * 1024,
            max_pages: 4096,
            unused: [0; 9],
        };
        // SAFETY: copy Init into buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(
                &init as *const Init as *const u8,
                buf[IN_HEADER_SIZE..].as_mut_ptr(),
                56,
            );
        }

        let msg = InMessage::parse(&buf).unwrap();
        assert_eq!(msg.header.opcode, OP_INIT);
        match msg.payload {
            Some(Message::Init(i)) => {
                assert_eq!(i.major, 7);
                assert_eq!(i.minor, 31);
            }
            other => panic!("expected Init, got {other:?}"),
        }
    }

    // ── encode_reply ────────────────────────────────────────────────

    #[test]
    fn encode_reply_ok() {
        let mut buf = vec![0u8; OUT_HEADER_SIZE + 8];
        let payload = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let result = encode_reply(&mut buf, 42, 0, &payload);
        assert_eq!(result, OxideResultEncoded::Ok(OUT_HEADER_SIZE + 8));
        // Verify header
        let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
        assert_eq!(len, (OUT_HEADER_SIZE + 8) as u32);
        let err = i32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(err, 0);
        let unique = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
        assert_eq!(unique, 42);
        // Verify payload
        assert_eq!(&buf[OUT_HEADER_SIZE..OUT_HEADER_SIZE + 8], &payload);
    }

    #[test]
    fn encode_reply_error() {
        let mut buf = vec![0u8; OUT_HEADER_SIZE];
        let result = encode_reply(&mut buf, 1, -oxidefs_kernel::errno::ENOENT, &[]);
        assert_eq!(result, OxideResultEncoded::Ok(OUT_HEADER_SIZE));
        let err = i32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(err, -oxidefs_kernel::errno::ENOENT);
    }

    #[test]
    fn encode_reply_buffer_too_small() {
        let mut buf = vec![0u8; 10];
        let result = encode_reply(&mut buf, 1, 0, &[1, 2, 3]);
        assert_eq!(result, OxideResultEncoded::BufferTooSmall);
    }

    // ── Stat from Dataset ───────────────────────────────────────────

    #[test]
    fn stat_from_dataset() {
        let ds = Dataset::new(
            DatasetId::from_u64(10),
            "tank/data",
            PoolId::from_u64(1),
            DatasetType::Filesystem,
        );
        let st = Stat::from_dataset(&ds);
        assert_eq!(st.st_ino, 10);
        assert_eq!(st.st_mode & 0o170_000, 0o040_000); // directory
        assert_eq!(st.st_mode & 0o777, 0o755);
    }

    #[test]
    fn stat_from_pool() {
        let pool = Pool::try_new(PoolId::from_u64(1), "tank".into(), 0, vec![]).unwrap();
        let st = Stat::from_pool(&pool);
        assert_eq!(st.st_ino, 1);
        assert_eq!(st.st_mode & 0o170_000, 0o040_000);
    }

    // ── Statfs from Pool ────────────────────────────────────────────

    #[test]
    fn statfs_from_pool() {
        let mut pool = Pool::try_new(PoolId::from_u64(1), "tank".into(), 0, vec![]).unwrap();
        pool.stats.capacity = 1_073_741_824; // 1 GiB
        pool.stats.free = 536_870_912; // 512 MiB
        let sf = Statfs::from_pool(&pool);
        assert_eq!(sf.blocks, 1_073_741_824 / 512);
        assert_eq!(sf.bfree, 536_870_912 / 512);
        assert_eq!(sf.bsize, 512);
    }

    // ── encode_ioctl_reply ──────────────────────────────────────────

    #[test]
    fn encode_ioctl_reply_roundtrip() {
        let cmd = IocCmd::PoolCreate;
        let json = r#"{"name":"tank","vdevs":[]}"#;
        let mut buf = vec![0u8; OUT_HEADER_SIZE + 4 + json.len()];
        let result = encode_ioctl_reply(&mut buf, 7, cmd, json);
        assert_eq!(
            result,
            OxideResultEncoded::Ok(OUT_HEADER_SIZE + 4 + json.len())
        );
        // Verify cmd_num
        let cmd_num = u32::from_ne_bytes(
            buf[OUT_HEADER_SIZE..OUT_HEADER_SIZE + 4]
                .try_into()
                .unwrap(),
        );
        assert_eq!(cmd_num, IocCmd::PoolCreate.to_u32());
        // Verify JSON
        let json_back = std::str::from_utf8(&buf[OUT_HEADER_SIZE + 4..]).unwrap();
        assert_eq!(json_back, json);
    }

    // ── name extraction ─────────────────────────────────────────────

    #[test]
    fn extract_name_basic() {
        let buf = b"hello\0world";
        assert_eq!(extract_name(buf, 0), Some("hello".to_string()));
        // "world" is not NUL-terminated in this buffer, so no name is extracted.
        assert_eq!(extract_name(buf, 6), None);
        assert_eq!(extract_name(buf, 11), None);
    }

    #[test]
    fn extract_name_empty() {
        let buf = b"\0";
        assert_eq!(extract_name(buf, 0), None);
    }

    #[test]
    fn extract_two_names_test() {
        let buf = b"old\0new\0";
        let (old, new) = extract_two_names(buf);
        assert_eq!(old, Some("old".to_string()));
        assert_eq!(new, Some("new".to_string()));
    }

    // ── FUSE_WRITE parse ────────────────────────────────────────────

    #[test]
    fn fuse_write_parse() {
        let mut buf = vec![0u8; IN_HEADER_SIZE + std::mem::size_of::<WriteIn>() + 4];
        let h = InHeader {
            len: buf.len() as u32,
            opcode: OP_WRITE,
            unique: 2,
            pid: 100,
            uid: 1000,
            gid: 1000,
        };
        h.to_bytes(&mut buf);

        let write_in = WriteIn {
            fh: 1,
            offset: 0,
            mode: 0,
            flags: 0,
            total: 4,
            padding: 0,
        };
        // SAFETY: copy WriteIn into buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(
                &write_in as *const WriteIn as *const u8,
                buf[IN_HEADER_SIZE..].as_mut_ptr(),
                std::mem::size_of::<WriteIn>(),
            );
        }
        // Write data: "ABCD"
        let data_offset = IN_HEADER_SIZE + std::mem::size_of::<WriteIn>();
        buf[data_offset..data_offset + 4].copy_from_slice(b"ABCD");

        let msg = InMessage::parse(&buf).unwrap();
        match msg.payload {
            Some(Message::Write(w)) => {
                assert_eq!(w.fh, 1);
                assert_eq!(w.total, 4);
            }
            other => panic!("expected Write, got {other:?}"),
        }
        assert_eq!(msg.raw_payload, b"ABCD".to_vec());
    }

    // ── FUSE_CREATE parse ───────────────────────────────────────────

    #[test]
    fn fuse_create_parse() {
        let name = b"file.txt\0";
        let create_in_size = std::mem::size_of::<CreateIn>();
        let mut buf = vec![0u8; IN_HEADER_SIZE + create_in_size + name.len()];
        let h = InHeader {
            len: buf.len() as u32,
            opcode: OP_CREATE,
            unique: 3,
            pid: 100,
            uid: 1000,
            gid: 1000,
        };
        h.to_bytes(&mut buf);

        let create_in = CreateIn {
            mode: 0o100644,
            flags: 0,
        };
        // SAFETY: copy CreateIn into buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(
                &create_in as *const CreateIn as *const u8,
                buf[IN_HEADER_SIZE..].as_mut_ptr(),
                create_in_size,
            );
        }
        let name_offset = IN_HEADER_SIZE + create_in_size;
        buf[name_offset..name_offset + name.len()].copy_from_slice(name);

        let msg = InMessage::parse(&buf).unwrap();
        match msg.payload {
            Some(Message::Create(c)) => {
                assert_eq!(c.mode, 0o100644);
            }
            other => panic!("expected Create, got {other:?}"),
        }
        assert_eq!(msg.name.as_deref(), Some("file.txt"));
    }

    // ── FUSE_GETATTR parse ──────────────────────────────────────────

    #[test]
    fn fuse_getattr_parse() {
        let mut buf = vec![0u8; IN_HEADER_SIZE];
        let h = InHeader {
            len: IN_HEADER_SIZE as u32,
            opcode: OP_GETATTR,
            unique: 4,
            pid: 100,
            uid: 1000,
            gid: 1000,
        };
        h.to_bytes(&mut buf);

        let msg = InMessage::parse(&buf).unwrap();
        assert!(matches!(msg.payload, Some(Message::Getattr)));
    }

    // ── FUSE_STATFS parse ───────────────────────────────────────────

    #[test]
    fn fuse_statfs_parse() {
        let mut buf = vec![0u8; IN_HEADER_SIZE];
        let h = InHeader {
            len: IN_HEADER_SIZE as u32,
            opcode: OP_STATFS,
            unique: 5,
            pid: 100,
            uid: 1000,
            gid: 1000,
        };
        h.to_bytes(&mut buf);

        let msg = InMessage::parse(&buf).unwrap();
        assert!(matches!(msg.payload, Some(Message::Statfs)));
    }

    // ── unknown opcode ──────────────────────────────────────────────

    #[test]
    fn unknown_opcode() {
        let mut buf = vec![0u8; IN_HEADER_SIZE];
        let h = InHeader {
            len: IN_HEADER_SIZE as u32,
            opcode: 9999,
            unique: 6,
            pid: 100,
            uid: 1000,
            gid: 1000,
        };
        h.to_bytes(&mut buf);

        let msg = InMessage::parse(&buf).unwrap();
        assert!(matches!(
            msg.payload,
            Some(Message::Unknown { opcode: 9999 })
        ));
    }

    // ── buffer too short ────────────────────────────────────────────

    #[test]
    fn buffer_too_short() {
        let buf = [0u8; 10];
        assert!(InMessage::parse(&buf).is_err());
    }
}
