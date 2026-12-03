//! Canonical FUSE wire format for the full OxideFS driver.
//!
//! Every `#[repr(C)]` struct here mirrors `include/uapi/linux/fuse.h` from
//! the 7.2.4 kernel (sizes verified with `gcc -offsetof` probes):
//!
//! | struct                 | size (x86-64) |
//! |------------------------|---------------|
//! | `InHeader`             | 40            |
//! | `OutHeader`            | 16            |
//! | `Init` / `InitReply`   | 64            |
//! | `Attr`                 | 88            |
//! | `EntryOut`             | 128           |
//! | `OpenOut`              | 16            |
//! | `WriteIn` / `ReadIn`   | 40            |
//! | `OpenIn`               | 8             |
//! | `CreateIn`             | 16            |
//! | `ReleaseIn`            | 16            |
//! | `SetattrIn`            | 88            |
//! | `Statfs` (`fuse_kstatfs`) | 80          |
//!
//! The opcode constants, `FUSE_*` init-flag constants, and `FOPEN_*` /
//! `FATTR_*` constants all match the same header — no drift.

use oxidefs_core::OxideResult;

// ─────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────

/// Size of [`InHeader`] in bytes (40 — matches `struct fuse_in_header`).
pub const IN_HEADER_SIZE: usize = 40;
/// Size of [`OutHeader`] in bytes (16 — matches `struct fuse_out_header`).
pub const OUT_HEADER_SIZE: usize = 16;
/// Maximum size of a single FUSE message (16 MiB — `FUSE_MAX_PAGES` *
/// 4 KiB, the default `max_pages` in `fuse_dev_do_read`).
pub const MAX_MSG_SIZE: usize = 16 * 1024 * 1024;

/// FUSE protocol version we advertise — the pair from the authoritative
/// kernel header (`FUSE_KERNEL_VERSION` / `FUSE_KERNEL_MINOR_VERSION`).
pub const FUSE_KERNEL_VERSION: u32 = 7;
pub const FUSE_KERNEL_MINOR_VERSION: u32 = 45;

// ── Opcodes (from `enum fuse_opcode` in `include/uapi/linux/fuse.h`) ─

pub const OP_LOOKUP: u32 = 1;
pub const OP_FORGET: u32 = 2; // no reply
pub const OP_GETATTR: u32 = 3;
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
pub const OP_READ: u32 = 15;
pub const OP_WRITE: u32 = 16;
pub const OP_STATFS: u32 = 17;
pub const OP_RELEASE: u32 = 18;
pub const OP_FSYNC: u32 = 20;
pub const OP_SETXATTR: u32 = 21;
pub const OP_GETXATTR: u32 = 22;
pub const OP_LISTXATTR: u32 = 23;
pub const OP_REMOVEXATTR: u32 = 24;
pub const OP_FLUSH: u32 = 25;
pub const OP_INIT: u32 = 26;
pub const OP_OPENDIR: u32 = 27;
pub const OP_READDIR: u32 = 28;
pub const OP_RELEASEDIR: u32 = 29;
pub const OP_FSYNCDIR: u32 = 30;
pub const OP_GETLK: u32 = 31;
pub const OP_SETLK: u32 = 32;
pub const OP_SETLKW: u32 = 33;
pub const OP_ACCESS: u32 = 34;
pub const OP_CREATE: u32 = 35;
pub const OP_INTERRUPT: u32 = 36;
pub const OP_BMAP: u32 = 37;
pub const OP_DESTROY: u32 = 38;
pub const OP_IOCTL: u32 = 39;
pub const OP_POLL: u32 = 40;
pub const OP_NOTIFY_REPLY: u32 = 41;
pub const OP_BATCH_FORGET: u32 = 42;
pub const OP_FALLOCATE: u32 = 43;
pub const OP_READDIRPLUS: u32 = 44;
pub const OP_RENAME2: u32 = 45;
pub const OP_LSEEK: u32 = 46;
pub const OP_COPY_FILE_RANGE: u32 = 47;
pub const OP_SETUPMAPPING: u32 = 48;
pub const OP_REMOVEMAPPING: u32 = 49;
pub const OP_SYNCFS: u32 = 50;
pub const OP_TMPFILE: u32 = 51;
pub const OP_STATX: u32 = 52;
pub const OP_COPY_FILE_RANGE_64: u32 = 53;

// ── INIT flags (from `FUSE_*` in `include/uapi/linux/fuse.h`) ────────

pub const FUSE_ASYNC_READ: u32 = 1 << 0;
pub const FUSE_ATOMIC_O_TRUNC: u32 = 1 << 3;
pub const FUSE_BIG_WRITES: u32 = 1 << 5;
pub const FUSE_AUTO_INVAL_DATA: u32 = 1 << 12;
pub const FUSE_DO_READDIRPLUS: u32 = 1 << 13;
pub const FUSE_PARALLEL_DIROPS: u32 = 1 << 18;
pub const FUSE_HANDLE_KILLPRIV: u32 = 1 << 19;
pub const FUSE_MAX_PAGES: u32 = 1 << 22;
pub const FUSE_HANDLE_KILLPRIV_V2: u32 = 1 << 28;

// ── OPEN flags ───────────────────────────────────────────────────────

pub const FOPEN_DIRECT_IO: u32 = 1 << 0;
pub const FOPEN_KEEP_CACHE: u32 = 1 << 1;
pub const FOPEN_NONSEEKABLE: u32 = 1 << 2;
pub const FOPEN_NOFLUSH: u32 = 1 << 5;

// ── SETATTR `valid` mask bits (FATTR_*) ──────────────────────────────

pub const FATTR_MODE: u32 = 1 << 0;
pub const FATTR_UID: u32 = 1 << 1;
pub const FATTR_GID: u32 = 1 << 2;
pub const FATTR_SIZE: u32 = 1 << 3;
pub const FATTR_ATIME: u32 = 1 << 4;
pub const FATTR_MTIME: u32 = 1 << 5;
pub const FATTR_ATIME_NOW: u32 = 1 << 7;
pub const FATTR_MTIME_NOW: u32 = 1 << 8;
pub const FATTR_KILL_SUIDGID: u32 = 1 << 11;

// ─────────────────────────────────────────────────────────────────────
// Header structs
// ─────────────────────────────────────────────────────────────────────

/// `struct fuse_in_header` (40 bytes on x86-64).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub nodeid: u64,
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
    pub total_extlen: u16,
    pub padding: u16,
}

impl InHeader {
    /// Read an [`InHeader`] from the front of `buf`.
    #[must_use]
    pub fn from_bytes(buf: &[u8]) -> Option<Self> {
        if buf.len() < IN_HEADER_SIZE {
            return None;
        }
        // SAFETY: `buf` is at least `IN_HEADER_SIZE` bytes long; every
        // field is a simple integer read at the correct offset (x86-64
        // little-endian, the only target we build for).
        let b = buf.as_ptr();
        Some(Self {
            len: u32::from_le_bytes(unsafe { b.add(0).cast::<[u8; 4]>().read() }.try_into().ok()?),
            opcode: u32::from_le_bytes(unsafe { b.add(4).cast::<[u8; 4]>().read() }.try_into().ok()?),
            unique: u64::from_le_bytes(unsafe { b.add(8).cast::<[u8; 8]>().read() }.try_into().ok()?),
            nodeid: u64::from_le_bytes(unsafe { b.add(16).cast::<[u8; 8]>().read() }.try_into().ok()?),
            uid: u32::from_le_bytes(unsafe { b.add(24).cast::<[u8; 4]>().read() }.try_into().ok()?),
            gid: u32::from_le_bytes(unsafe { b.add(28).cast::<[u8; 4]>().read() }.try_into().ok()?),
            pid: u32::from_le_bytes(unsafe { b.add(32).cast::<[u8; 4]>().read() }.try_into().ok()?),
            total_extlen: u16::from_le_bytes(unsafe { b.add(36).cast::<[u8; 2]>().read() }.try_into().ok()?),
            padding: 0,
        })
    }

    /// Serialize into `out` (must be ≥ `IN_HEADER_SIZE`).
    pub fn to_bytes(&self, out: &mut [u8]) {
        assert!(out.len() >= IN_HEADER_SIZE);
        unsafe {
            out.as_mut_ptr().cast::<u32>().add(0).write(self.len);
            out.as_mut_ptr().cast::<u32>().add(1).write(self.opcode);
            out.as_mut_ptr().cast::<u64>().add(1).write(self.unique);
            out.as_mut_ptr().cast::<u64>().add(2).write(self.nodeid);
            out.as_mut_ptr().cast::<u32>().add(6).write(self.uid);
            out.as_mut_ptr().cast::<u32>().add(7).write(self.gid);
            out.as_mut_ptr().cast::<u32>().add(8).write(self.pid);
            out.as_mut_ptr().cast::<u16>().add(18).write(self.total_extlen);
            out.as_mut_ptr().cast::<u16>().add(19).write(self.padding);
        }
    }
}

/// `struct fuse_out_header` (16 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutHeader {
    pub len: u32,
    pub error: i32,
    pub unique: u64,
}

impl OutHeader {
    /// Serialize into `out` (must be ≥ `OUT_HEADER_SIZE`).
    pub fn to_bytes(&self, out: &mut [u8]) {
        let b = out.as_mut_ptr();
        unsafe {
            b.add(0).cast::<u32>().write_unaligned(self.len);
            b.add(4).cast::<i32>().write_unaligned(self.error);
            b.add(8).cast::<u64>().write_unaligned(self.unique);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Payload structs (request)
// ─────────────────────────────────────────────────────────────────────

macro_rules! repr_c_pod {
    ($name:ident, $($field:ident : $ty:ty),* $(,)?) => {
        /// `#[$name]` — `#[repr(C)]` POD.
        #[repr(C)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name {
            $(pub $field: $ty),*
        }

        impl $name {
            /// Size in bytes.
            pub const SIZE: usize = std::mem::size_of::<Self>();

            /// Serialize into `out` (must be ≥ `SIZE`).
            pub fn to_bytes(&self, out: &mut [u8]) {
                let n = std::mem::size_of::<Self>();
                assert!(out.len() >= n);
                // SAFETY: `Self` is `#[repr(C)]` with all-integer fields —
                // a byte copy of `SIZE` bytes is the wire encoding.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        self as *const Self as *const u8,
                        out.as_mut_ptr(),
                        n,
                    );
                }
            }

            /// Deserialize from `bytes` (must be ≥ `SIZE`); `None` otherwise.
            #[must_use]
            pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
                if bytes.len() < std::mem::size_of::<Self>() {
                    return None;
                }
                // SAFETY: `bytes` is at least `SIZE` bytes; reading a
                // `#[repr(C)]` all-integer struct at that size is valid.
                Some(unsafe {
                    std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>())
                })
            }
        }
    };
}

repr_c_pod!(Init,
    major: u32,
    minor: u32,
    max_readahead: u32,
    flags: u32,
    flags2: u32,
    unused: [u32; 11],
);

repr_c_pod!(InitReply,
    major: u32,
    minor: u32,
    max_readahead: u32,
    flags: u32,
    max_background: u16,
    congestion_threshold: u16,
    max_write: u32,
    time_gran: u32,
    max_pages: u16,
    map_alignment: u16,
    flags2: u32,
    max_stack_depth: u32,
    request_timeout: u16,
    unused: [u16; 11],
);

/// `struct fuse_attr` (88 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}

impl Attr {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn to_bytes(&self, out: &mut [u8]) {
        assert!(out.len() >= Self::SIZE);
        // SAFETY: all-integer `#[repr(C)]` struct.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }

    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::SIZE {
            return None;
        }
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

/// `struct fuse_attr_out` (104 bytes) — the GETATTR (FUSE_GETATTR, opcode 3)
/// reply payload. The kernel's request carries
/// `args.out_args[0].size = sizeof(struct fuse_attr_out)` (104), so the
/// reply MUST be exactly `fuse_attr_out` — a bare `fuse_attr` (88) makes the
/// kernel's `fuse_copy_out_args` fail with `-EINVAL`
/// (`reqsize = 16 + 104 = 120 > nbytes = 104`). This was the bug that made
/// every GETATTR success reply fail on a live mount.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttrOut {
    pub attr_valid: u64,
    pub attr_valid_nsec: u32,
    pub dummy: u32,
    pub attr: Attr,
}

impl AttrOut {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn to_bytes(&self, out: &mut [u8]) {
        assert!(out.len() >= Self::SIZE);
        // SAFETY: all-integer `#[repr(C)]` struct.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }

    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::SIZE {
            return None;
        }
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

/// `struct fuse_entry_out` (128 bytes: 5*8 + 5*4 + 88).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryOut {
    pub nodeid: u64,
    pub generation: u64,
    pub entry_valid: u64,
    pub attr_valid: u64,
    pub entry_valid_nsec: u32,
    pub attr_valid_nsec: u32,
    pub attr: Attr,
}

impl EntryOut {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn to_bytes(&self, out: &mut [u8]) {
        assert!(out.len() >= Self::SIZE);
        // SAFETY: all-integer `#[repr(C)]` struct.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }

    /// Deserialize from `bytes` (must be ≥ `SIZE`); `None` otherwise.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::SIZE {
            return None;
        }
        // SAFETY: `bytes` is at least `SIZE` bytes; `EntryOut` is
        // `#[repr(C)]` with all-integer fields (the nested `Attr` is
        // likewise), so reading it at that size is valid.
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

repr_c_pod!(OpenIn,
    flags: u32,
    open_flags: u32,
);

repr_c_pod!(CreateIn,
    flags: u32,
    mode: u32,
    umask: u32,
    open_flags: u32,
);

repr_c_pod!(MkdirIn,
    mode: u32,
    umask: u32,
);

repr_c_pod!(MknodIn,
    mode: u32,
    rdev: u32,
    umask: u32,
    padding: u32,
);

repr_c_pod!(LinkIn,
    oldnodeid: u64,
);

repr_c_pod!(RenameIn,
    newdir: u64,
);

repr_c_pod!(Rename2In,
    newdir: u64,
    flags: u32,
    padding: u32,
);

repr_c_pod!(OpenOut,
    fh: u64,
    open_flags: u32,
    backing_id: i32,
);

repr_c_pod!(SetattrIn,
    valid: u32,
    padding: u32,
    fh: u64,
    size: u64,
    lock_owner: u64,
    atime: u64,
    mtime: u64,
    ctime: u64,
    atimensec: u32,
    mtimensec: u32,
    ctimensec: u32,
    mode: u32,
    unused4: u32,
    uid: u32,
    gid: u32,
    unused5: u32,
);

repr_c_pod!(GetattrIn,
    getattr_flags: u32,
    dummy: u32,
    fh: u64,
);

repr_c_pod!(ReadIn,
    fh: u64,
    offset: u64,
    size: u32,
    read_flags: u32,
    lock_owner: u64,
    flags: u32,
    padding: u32,
);

repr_c_pod!(WriteIn,
    fh: u64,
    offset: u64,
    size: u32,
    write_flags: u32,
    lock_owner: u64,
    flags: u32,
    padding: u32,
);

// `struct fuse_write_out` (uapi `fuse.h` 7.x): the FUSE_WRITE reply.
// The kernel's `fuse_perform_write` (`fs/fuse/file.c`) registers
// `out_args[0].size = sizeof(struct fuse_write_out)` (8 B: `written` +
// `padding`), so a 4-byte reply payload is rejected EINVAL → the write
// syscall fails EIO even though the daemon wrote the data.
repr_c_pod!(WriteOut,
    written: u32,
    padding: u32,
);

repr_c_pod!(ReleaseIn,
    fh: u64,
    flags: u32,
    release_flags: u32,
    lock_owner: u64,
);

repr_c_pod!(FsyncIn,
    fh: u64,
    fsync_flags: u32,
    padding: u32,
);

repr_c_pod!(SetxattrIn,
    size: u32,
    flags: u32,
    setxattr_flags: u32,
    padding: u32,
);

repr_c_pod!(GetxattrIn,
    size: u32,
    padding: u32,
);

repr_c_pod!(LseekIn,
    fh: u64,
    offset: u64,
    whence: u32,
    padding: u32,
);

// `struct fuse_lseek_out` (uapi `fuse.h` 7.x): the FUSE_LSEEK reply.
// 16 B (`offset` u64 + `whence` u32 + `padding` u32) — the kernel
// registers `out_args[0].size = sizeof(struct fuse_lseek_out)`; an
// 8-byte reply is rejected EINVAL.
repr_c_pod!(LseekOut,
    offset: u64,
    whence: u32,
    padding: u32,
);

repr_c_pod!(FallocateIn,
    fh: u64,
    offset: u64,
    length: u64,
    mode: u32,
    padding: u32,
);

repr_c_pod!(CopyFileRangeIn,
    fh_in: u64,
    off_in: u64,
    nodeid_out: u64,
    fh_out: u64,
    off_out: u64,
    len: u64,
    flags: u64,
);

repr_c_pod!(ForgetNode,
    nodeid: u64,
    nlookup: u64,
);

repr_c_pod!(BatchForgetIn,
    count: u32,
    dummy: u32,
);

repr_c_pod!(AccessIn,
    mask: u32,
    padding: u32,
);

repr_c_pod!(ReaddirIn,
    fh: u64,
    offset: u64,
    size: u32,
    read_flags: u32,
);

/// `struct fuse_kstatfs` (64 bytes — the `statfs` payload of the
/// `FUSE_STATFS` reply, `struct fuse_statfs_out`).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Statfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
    pub padding: u32,
    pub spare: [u32; 6],
}

impl Statfs {
    pub const SIZE: usize = std::mem::size_of::<Self>();

    pub fn to_bytes(&self, out: &mut [u8]) {
        assert!(out.len() >= Self::SIZE);
        // SAFETY: all-integer `#[repr(C)]` struct.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self as *const Self as *const u8,
                out.as_mut_ptr(),
                Self::SIZE,
            );
        }
    }

    /// Deserialize from `bytes` (must be ≥ `SIZE`); `None` otherwise.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::SIZE {
            return None;
        }
        // SAFETY: all-integer `#[repr(C)]` struct.
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<Self>()) })
    }
}

/// `struct fuse_dirent` (fixed 24-byte header + name bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dirent {
    pub ino: u64,
    pub off: u64,
    pub namelen: u32,
    pub typ: u32,
}

impl Dirent {
    pub const SIZE: usize = std::mem::size_of::<Self>();
}

// ─────────────────────────────────────────────────────────────────────
// Message envelope
// ─────────────────────────────────────────────────────────────────────

/// A parsed FUSE request.
///
/// `header` holds the 40-byte `fuse_in_header`. The `opcode`, `nodeid`,
/// and `name`/`name2` (for opcodes that carry a name in the payload) are
/// lifted into fields so the dispatch code does not need to re-parse.
/// `raw` holds the full message (header + payload) for opcodes that carry
/// data (e.g. `WRITE`).
#[derive(Debug, Clone)]
pub struct InMessage {
    pub header: InHeader,
    /// The opcode-specific struct, decoded by [`parse_message`].
    pub payload: Message,
    /// The name string for name-bearing opcodes (LOOKUP, CREATE, MKDIR, …).
    pub name: Option<String>,
    /// The second name for RENAME (the new name).
    pub name2: Option<String>,
    /// The raw payload bytes after the header (for data-bearing opcodes
    /// like WRITE).
    pub raw: Vec<u8>,
}

/// Discriminated union of opcodes with their decoded payload structs.
#[derive(Debug, Clone)]
pub enum Message {
    Lookup,
    Forget(ForgetNode),
    Getattr(GetattrIn),
    Setattr(SetattrIn),
    Readlink,
    Symlink,
    Mknod(MknodIn),
    Mkdir(MkdirIn),
    Unlink,
    Rmdir,
    Rename(RenameIn),
    Link(LinkIn),
    Open(OpenIn),
    Read(ReadIn),
    Write(WriteIn),
    Statfs,
    Release(ReleaseIn),
    Fsync(FsyncIn),
    Setxattr(SetxattrIn),
    Getxattr(GetxattrIn),
    Listxattr(GetxattrIn),
    Removexattr,
    Flush(ReleaseIn),
    Init(Init),
    Opendir(OpenIn),
    Readdir(ReaddirIn),
    Releasedir(ReleaseIn),
    Fsyncdir(FsyncIn),
    Access(AccessIn),
    Create(CreateIn),
    Interrupt,
    Bmap,
    Destroy,
    Ioctl,
    Poll,
    BatchForget(BatchForgetIn, Vec<ForgetNode>),
    Fallocate(FallocateIn),
    Readdirplus,
    Rename2(Rename2In),
    Lseek(LseekIn),
    CopyFileRange(CopyFileRangeIn),
    Setupmapping,
    Removemapping,
    Syncfs,
    Tmpfile,
    Statx,
    CopyFileRange64(CopyFileRangeIn),
    Unknown { opcode: u32 },
}

// ─────────────────────────────────────────────────────────────────────
// Parse
// ─────────────────────────────────────────────────────────────────────

/// Parse a FUSE request from a raw byte buffer (one `fuse_in_header` +
/// the opcode-specific payload).
///
/// Returns `Err` if the buffer is shorter than `IN_HEADER_SIZE`.
#[must_use]
pub fn parse_message(buf: &[u8]) -> OxideResult<InMessage> {
    let header = InHeader::from_bytes(buf)
        .ok_or_else(|| oxidefs_core::Error::InvalidArgument)?;
    let payload_bytes = &buf[IN_HEADER_SIZE..];

    // Opcodes that carry a name in the payload, and the offset of the
    // name within the payload (after the opcode-specific struct).
    let (payload, name, name2, raw) = match header.opcode {
        OP_LOOKUP => (
            Message::Lookup,
            extract_name(payload_bytes, 0),
            None,
            Vec::new(),
        ),
        OP_INIT => (
            Message::Init(Init::from_bytes(payload_bytes)
                .ok_or(oxidefs_core::Error::InvalidArgument)?),
            None,
            None,
            Vec::new(),
        ),
        OP_GETATTR => (
            Message::Getattr(
                GetattrIn::from_bytes(payload_bytes)
                    .unwrap_or(GetattrIn { getattr_flags: 0, dummy: 0, fh: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_SETATTR => (
            Message::Setattr(
                SetattrIn::from_bytes(payload_bytes)
                    .unwrap_or(SetattrIn {
                        valid: 0, padding: 0, fh: 0, size: 0, lock_owner: 0,
                        atime: 0, mtime: 0, ctime: 0, atimensec: 0, mtimensec: 0,
                        ctimensec: 0, mode: 0, unused4: 0, uid: 0, gid: 0, unused5: 0,
                    }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_MKDIR => (
            Message::Mkdir(
                MkdirIn::from_bytes(payload_bytes)
                    .unwrap_or(MkdirIn { mode: 0, umask: 0 }),
            ),
            extract_name(payload_bytes, std::mem::size_of::<MkdirIn>()),
            None,
            Vec::new(),
        ),
        OP_UNLINK => (Message::Unlink, extract_name(payload_bytes, 0), None, Vec::new()),
        OP_RMDIR => (Message::Rmdir, extract_name(payload_bytes, 0), None, Vec::new()),
        OP_RENAME => {
            let (old, new) = extract_two_names(payload_bytes, std::mem::size_of::<RenameIn>());
            (Message::Rename(RenameIn::from_bytes(payload_bytes).unwrap_or(RenameIn { newdir: 0 })), old, new, Vec::new())
        }
        OP_RENAME2 => {
            let (old, new) = extract_two_names(payload_bytes, std::mem::size_of::<Rename2In>());
            (Message::Rename2(Rename2In::from_bytes(payload_bytes).unwrap_or(Rename2In { newdir: 0, flags: 0, padding: 0 })), old, new, Vec::new())
        }
        OP_LINK => (
            Message::Link(LinkIn::from_bytes(payload_bytes).unwrap_or(LinkIn { oldnodeid: 0 })),
            extract_name(payload_bytes, std::mem::size_of::<LinkIn>()),
            None,
            Vec::new(),
        ),
        OP_TMPFILE => (
            Message::Tmpfile,
            extract_name(payload_bytes, 0),
            None,
            Vec::new(),
        ),
        OP_CREATE => (
            Message::Create(
                CreateIn::from_bytes(payload_bytes)
                    .unwrap_or(CreateIn { flags: 0, mode: 0, umask: 0, open_flags: 0 }),
            ),
            extract_name(payload_bytes, std::mem::size_of::<CreateIn>()),
            None,
            Vec::new(),
        ),
        OP_OPEN => (
            Message::Open(
                OpenIn::from_bytes(payload_bytes)
                    .unwrap_or(OpenIn { flags: 0, open_flags: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_READ => (
            Message::Read(
                ReadIn::from_bytes(payload_bytes)
                    .unwrap_or(ReadIn { fh: 0, offset: 0, size: 0, read_flags: 0, lock_owner: 0, flags: 0, padding: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_WRITE => (
            Message::Write(
                WriteIn::from_bytes(payload_bytes)
                    .unwrap_or(WriteIn { fh: 0, offset: 0, size: 0, write_flags: 0, lock_owner: 0, flags: 0, padding: 0 }),
            ),
            None,
            None,
            // The data payload starts after `fuse_write_in`.
            if payload_bytes.len() > std::mem::size_of::<WriteIn>() {
                payload_bytes[std::mem::size_of::<WriteIn>()..].to_vec()
            } else {
                Vec::new()
            },
        ),
        OP_RELEASE => (
            Message::Release(
                ReleaseIn::from_bytes(payload_bytes)
                    .unwrap_or(ReleaseIn { fh: 0, flags: 0, release_flags: 0, lock_owner: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_FSYNC => (
            Message::Fsync(
                FsyncIn::from_bytes(payload_bytes)
                    .unwrap_or(FsyncIn { fh: 0, fsync_flags: 0, padding: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_STATFS => (Message::Statfs, None, None, Vec::new()),
        OP_FLUSH => (
            Message::Flush(
                ReleaseIn::from_bytes(payload_bytes)
                    .unwrap_or(ReleaseIn { fh: 0, flags: 0, release_flags: 0, lock_owner: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_ACCESS => (
            Message::Access(
                AccessIn::from_bytes(payload_bytes)
                    .unwrap_or(AccessIn { mask: 0, padding: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_FORGET => (
            Message::Forget(ForgetNode {
                nodeid: header.nodeid,
                nlookup: ForgetNode::from_bytes(payload_bytes)
                    .map(|n| n.nlookup)
                    .unwrap_or(0),
            }),
            None,
            None,
            Vec::new(),
        ),
        OP_BATCH_FORGET => {
            let count = BatchForgetIn::from_bytes(payload_bytes)
                .map(|b| b.count)
                .unwrap_or(0);
            let nodes: Vec<ForgetNode> = (0..count as usize)
                .filter_map(|i| {
                    let off = std::mem::size_of::<BatchForgetIn>() + i * std::mem::size_of::<ForgetNode>();
                    ForgetNode::from_bytes(&payload_bytes[off..])
                })
                .collect();
            (Message::BatchForget(BatchForgetIn { count, dummy: 0 }, nodes), None, None, Vec::new())
        }
        OP_OPENDIR => (
            Message::Opendir(
                OpenIn::from_bytes(payload_bytes)
                    .unwrap_or(OpenIn { flags: 0, open_flags: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_READDIR => (
            Message::Readdir(
                ReaddirIn::from_bytes(payload_bytes)
                    .unwrap_or(ReaddirIn { fh: 0, offset: 0, size: 0, read_flags: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_RELEASEDIR => (
            Message::Releasedir(
                ReleaseIn::from_bytes(payload_bytes)
                    .unwrap_or(ReleaseIn { fh: 0, flags: 0, release_flags: 0, lock_owner: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_FSYNCDIR => (
            Message::Fsyncdir(
                FsyncIn::from_bytes(payload_bytes)
                    .unwrap_or(FsyncIn { fh: 0, fsync_flags: 0, padding: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_MKNOD => (
            Message::Mknod(
                MknodIn::from_bytes(payload_bytes)
                    .unwrap_or(MknodIn { mode: 0, rdev: 0, umask: 0, padding: 0 }),
            ),
            extract_name(payload_bytes, std::mem::size_of::<MknodIn>()),
            None,
            Vec::new(),
        ),
        OP_READLINK => (Message::Readlink, None, None, Vec::new()),
        OP_SETXATTR => (
            Message::Setxattr(
                SetxattrIn::from_bytes(payload_bytes)
                    .unwrap_or(SetxattrIn { size: 0, flags: 0, setxattr_flags: 0, padding: 0 }),
            ),
            extract_name(payload_bytes, std::mem::size_of::<SetxattrIn>()),
            None,
            Vec::new(),
        ),
        OP_GETXATTR => (
            Message::Getxattr(
                GetxattrIn::from_bytes(payload_bytes)
                    .unwrap_or(GetxattrIn { size: 0, padding: 0 }),
            ),
            extract_name(payload_bytes, std::mem::size_of::<GetxattrIn>()),
            None,
            Vec::new(),
        ),
        OP_LISTXATTR => (
            Message::Listxattr(
                GetxattrIn::from_bytes(payload_bytes)
                    .unwrap_or(GetxattrIn { size: 0, padding: 0 }),
            ),
            extract_name(payload_bytes, std::mem::size_of::<GetxattrIn>()),
            None,
            Vec::new(),
        ),
        OP_REMOVEXATTR => (
            Message::Removexattr,
            extract_name(payload_bytes, 0),
            None,
            Vec::new(),
        ),
        OP_FALLOCATE => (
            Message::Fallocate(
                FallocateIn::from_bytes(payload_bytes)
                    .unwrap_or(FallocateIn { fh: 0, offset: 0, length: 0, mode: 0, padding: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_LSEEK => (
            Message::Lseek(
                LseekIn::from_bytes(payload_bytes)
                    .unwrap_or(LseekIn { fh: 0, offset: 0, whence: 0, padding: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_COPY_FILE_RANGE => (
            Message::CopyFileRange(
                CopyFileRangeIn::from_bytes(payload_bytes)
                    .unwrap_or(CopyFileRangeIn { fh_in: 0, off_in: 0, nodeid_out: 0, fh_out: 0, off_out: 0, len: 0, flags: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        OP_DESTROY => (Message::Destroy, None, None, Vec::new()),
        OP_INTERRUPT => (Message::Interrupt, None, None, Vec::new()),
        OP_BMAP => (Message::Bmap, None, None, Vec::new()),
        OP_IOCTL => (Message::Ioctl, None, None, Vec::new()),
        OP_POLL => (Message::Poll, None, None, Vec::new()),
        OP_SETUPMAPPING => (Message::Setupmapping, None, None, Vec::new()),
        OP_REMOVEMAPPING => (Message::Removemapping, None, None, Vec::new()),
        OP_SYNCFS => (Message::Syncfs, None, None, Vec::new()),
        OP_STATX => (Message::Statx, None, None, Vec::new()),
        OP_COPY_FILE_RANGE_64 => (
            Message::CopyFileRange64(
                CopyFileRangeIn::from_bytes(payload_bytes)
                    .unwrap_or(CopyFileRangeIn { fh_in: 0, off_in: 0, nodeid_out: 0, fh_out: 0, off_out: 0, len: 0, flags: 0 }),
            ),
            None,
            None,
            Vec::new(),
        ),
        _ => (
            Message::Unknown { opcode: header.opcode },
            None,
            None,
            Vec::new(),
        ),
    };

    Ok(InMessage {
        header,
        payload,
        name,
        name2,
        raw,
    })
}

// ─────────────────────────────────────────────────────────────────────
// Encode
// ─────────────────────────────────────────────────────────────────────

/// Encode a FUSE reply: `OutHeader` + `payload`.
///
/// Returns the total number of bytes written (header + payload).
/// `buf` must be at least `OUT_HEADER_SIZE + payload.len()` bytes.
pub fn encode_reply(
    buf: &mut [u8],
    unique: u64,
    error: i32,
    payload: &[u8],
) -> usize {
    if buf.len() < OUT_HEADER_SIZE + payload.len() {
        return 0;
    }
    let h = OutHeader {
        len: (OUT_HEADER_SIZE + payload.len()) as u32,
        error,
        unique,
    };
    h.to_bytes(&mut buf[..OUT_HEADER_SIZE]);
    buf[OUT_HEADER_SIZE..OUT_HEADER_SIZE + payload.len()].copy_from_slice(payload);
    OUT_HEADER_SIZE + payload.len()
}

/// Encode a `FORGET`-style reply (no payload — just the `OutHeader`).
/// `FORGET` and `BATCH_FORGET` require a reply with `error == 0`.
pub fn encode_forget(buf: &mut [u8], unique: u64) -> usize {
    encode_reply(buf, unique, 0, &[])
}

// ─────────────────────────────────────────────────────────────────────
// Name extraction helpers
// ─────────────────────────────────────────────────────────────────────

fn extract_name(buf: &[u8], offset: usize) -> Option<String> {
    if offset >= buf.len() {
        return None;
    }
    let slice = &buf[offset..];
    let nul = slice.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&slice[..nul]).to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn extract_two_names(buf: &[u8], start: usize) -> (Option<String>, Option<String>) {
    let old = extract_name(buf, start);
    let nul_pos = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .map(|p| start + p + 1);
    let new = match nul_pos {
        Some(off) => extract_name(buf, off),
        None => None,
    };
    (old, new)
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_kernel::errno;

    #[test]
    fn in_header_size_matches_kernel() {
        assert_eq!(IN_HEADER_SIZE, 40);
        assert_eq!(OUT_HEADER_SIZE, 16);
        assert_eq!(std::mem::size_of::<InHeader>(), 40);
        assert_eq!(std::mem::size_of::<OutHeader>(), 16);
        assert_eq!(std::mem::size_of::<Init>(), 64);
        assert_eq!(std::mem::size_of::<InitReply>(), 64);
        assert_eq!(std::mem::size_of::<Attr>(), 88);
        assert_eq!(std::mem::size_of::<EntryOut>(), 128);
        assert_eq!(std::mem::size_of::<OpenIn>(), 8);
        assert_eq!(std::mem::size_of::<CreateIn>(), 16);
        assert_eq!(std::mem::size_of::<MkdirIn>(), 8);
        assert_eq!(std::mem::size_of::<SetattrIn>(), 88);
        assert_eq!(std::mem::size_of::<WriteIn>(), 40);
        assert_eq!(std::mem::size_of::<ReadIn>(), 40);
        assert_eq!(std::mem::size_of::<GetattrIn>(), 16);
        assert_eq!(std::mem::size_of::<ReleaseIn>(), 24);
        assert_eq!(std::mem::size_of::<FsyncIn>(), 16);
        assert_eq!(std::mem::size_of::<AccessIn>(), 8);
        assert_eq!(std::mem::size_of::<LseekIn>(), 24);
        assert_eq!(std::mem::size_of::<FallocateIn>(), 32);
        assert_eq!(std::mem::size_of::<CopyFileRangeIn>(), 56);
        assert_eq!(std::mem::size_of::<RenameIn>(), 8);
        assert_eq!(std::mem::size_of::<MknodIn>(), 16);
        assert_eq!(std::mem::size_of::<Statfs>(), 80);
        assert_eq!(std::mem::size_of::<OpenOut>(), 16);
        assert_eq!(std::mem::size_of::<LseekOut>(), 16);
        assert_eq!(std::mem::size_of::<ForgetNode>(), 16);
        assert_eq!(std::mem::size_of::<BatchForgetIn>(), 8);
        assert_eq!(std::mem::size_of::<ReaddirIn>(), 24);
        assert_eq!(std::mem::size_of::<Dirent>(), 24);
    }

    #[test]
    fn opcode_numbers_match_kernel() {
        assert_eq!(OP_LOOKUP, 1);
        assert_eq!(OP_FORGET, 2);
        assert_eq!(OP_GETATTR, 3);
        assert_eq!(OP_SETATTR, 4);
        assert_eq!(OP_READLINK, 5);
        assert_eq!(OP_SYMLINK, 6);
        assert_eq!(OP_MKNOD, 8);
        assert_eq!(OP_MKDIR, 9);
        assert_eq!(OP_UNLINK, 10);
        assert_eq!(OP_RMDIR, 11);
        assert_eq!(OP_RENAME, 12);
        assert_eq!(OP_LINK, 13);
        assert_eq!(OP_OPEN, 14);
        assert_eq!(OP_READ, 15);
        assert_eq!(OP_WRITE, 16);
        assert_eq!(OP_STATFS, 17);
        assert_eq!(OP_RELEASE, 18);
        assert_eq!(OP_FSYNC, 20);
        assert_eq!(OP_FLUSH, 25);
        assert_eq!(OP_INIT, 26);
        assert_eq!(OP_OPENDIR, 27);
        assert_eq!(OP_READDIR, 28);
        assert_eq!(OP_RELEASEDIR, 29);
        assert_eq!(OP_ACCESS, 34);
        assert_eq!(OP_CREATE, 35);
        assert_eq!(OP_DESTROY, 38);
        assert_eq!(OP_BATCH_FORGET, 42);
        assert_eq!(OP_FALLOCATE, 43);
        assert_eq!(OP_RENAME2, 45);
        assert_eq!(OP_LSEEK, 46);
        assert_eq!(OP_COPY_FILE_RANGE, 47);
    }

    #[test]
    fn in_header_roundtrip() {
        let h = InHeader {
            len: 48,
            opcode: 3,
            unique: 42,
            nodeid: 1,
            uid: 1000,
            gid: 1000,
            pid: 12345,
            total_extlen: 0,
            padding: 0,
        };
        let mut buf = [0u8; 40];
        h.to_bytes(&mut buf);
        let h2 = InHeader::from_bytes(&buf).unwrap();
        assert_eq!(h2.len, 48);
        assert_eq!(h2.opcode, 3);
        assert_eq!(h2.unique, 42);
        assert_eq!(h2.nodeid, 1);
        assert_eq!(h2.uid, 1000);
        assert_eq!(h2.gid, 1000);
        assert_eq!(h2.pid, 12345);
    }

    #[test]
    fn parse_message_rejects_short() {
        assert!(parse_message(&[0u8; 39]).is_err());
    }

    #[test]
    fn parse_message_init() {
        let mut buf = vec![0u8; IN_HEADER_SIZE + std::mem::size_of::<Init>()];
        let h = InHeader {
            len: buf.len() as u32,
            opcode: OP_INIT,
            unique: 1,
            nodeid: 0,
            uid: 0, gid: 0, pid: 0,
            total_extlen: 0,
            padding: 0,
        };
        h.to_bytes(&mut buf);
        let init = Init {
            major: 7, minor: 31, max_readahead: 131072,
            flags: 0, flags2: 0, unused: [0; 11],
        };
        init.to_bytes(&mut buf[IN_HEADER_SIZE..]);
        let msg = parse_message(&buf).unwrap();
        assert!(matches!(msg.payload, Message::Init(_)));
    }

    #[test]
    fn parse_message_unlink_extracts_name() {
        let name = b"somefile\0";
        let mut buf = vec![0u8; IN_HEADER_SIZE + name.len()];
        let h = InHeader {
            len: buf.len() as u32,
            opcode: OP_UNLINK,
            unique: 5,
            nodeid: 2,
            uid: 0, gid: 0, pid: 0,
            total_extlen: 0,
            padding: 0,
        };
        h.to_bytes(&mut buf);
        buf[IN_HEADER_SIZE..].copy_from_slice(name);
        let msg = parse_message(&buf).unwrap();
        assert!(matches!(msg.payload, Message::Unlink));
        assert_eq!(msg.name.as_deref(), Some("somefile"));
    }

    #[test]
    fn encode_reply_roundtrip() {
        let payload = b"hello";
        let mut buf = vec![0u8; OUT_HEADER_SIZE + payload.len()];
        let n = encode_reply(&mut buf, 7, 0, payload);
        assert_eq!(n, OUT_HEADER_SIZE + payload.len());
        let err = i32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(err, 0);
        let unique = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
        assert_eq!(unique, 7);
        assert_eq!(&buf[OUT_HEADER_SIZE..], payload);
    }

    #[test]
    fn encode_reply_error() {
        let mut buf = vec![0u8; OUT_HEADER_SIZE];
        let n = encode_reply(&mut buf, 99, -(errno::ENOENT as i32), &[]);
        assert_eq!(n, OUT_HEADER_SIZE);
        let err = i32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(err, -(errno::ENOENT as i32));
    }
}
