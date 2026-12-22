// SPDX-License-Identifier: GPL-2.0-or-later
//! A FUSE server that passes requests through to a host folder (the subset
//! of protocol 7.31 a Linux virtiofs mount uses). Struct layouts follow
//! `include/uapi/linux/fuse.h`; errors are Linux errno values, whatever the
//! host OS.
//!
//! Every file the guest sees is a path under the shared folder. Names
//! can't contain `/` or be `.`/`..`, the final path component is never
//! followed if it's a symlink (the guest kernel resolves symlinks itself,
//! so an absolute link points into the guest's own file tree), and each
//! path's parent must resolve inside the shared folder. A node whose file
//! the guest deleted or replaced stops resolving rather than following
//! whatever later appears at its old path.

use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Largest request accepted (a write of `MAX_WRITE` plus headers).
pub const MAX_REQUEST: usize = MAX_WRITE as usize + 4096;
const MAX_WRITE: u32 = 128 << 10;
const MAX_PAGES: u16 = 32;

const ROOT: u64 = 1;
/// How long the guest may cache names and attributes (the host may change
/// the folder too).
const VALID_SECS: u64 = 1;

// Opcodes.
const LOOKUP: u32 = 1;
const FORGET: u32 = 2;
const GETATTR: u32 = 3;
const SETATTR: u32 = 4;
const READLINK: u32 = 5;
const SYMLINK: u32 = 6;
const MKNOD: u32 = 8;
const MKDIR: u32 = 9;
const UNLINK: u32 = 10;
const RMDIR: u32 = 11;
const RENAME: u32 = 12;
const LINK: u32 = 13;
const OPEN: u32 = 14;
const READ: u32 = 15;
const WRITE: u32 = 16;
const STATFS: u32 = 17;
const RELEASE: u32 = 18;
const FSYNC: u32 = 20;
const FLUSH: u32 = 25;
const INIT: u32 = 26;
const OPENDIR: u32 = 27;
const READDIR: u32 = 28;
const RELEASEDIR: u32 = 29;
const FSYNCDIR: u32 = 30;
const ACCESS: u32 = 34;
const CREATE: u32 = 35;
const INTERRUPT: u32 = 36;
const DESTROY: u32 = 38;
const BATCH_FORGET: u32 = 42;
const RENAME2: u32 = 45;

// Linux errno values.
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EIO: i32 = 5;
const EBADF: i32 = 9;
const EACCES: i32 = 13;
const EEXIST: i32 = 17;
const EXDEV: i32 = 18;
const ENOTDIR: i32 = 20;
const EISDIR: i32 = 21;
const EINVAL: i32 = 22;
const EFBIG: i32 = 27;
const ENOSPC: i32 = 28;
const EROFS: i32 = 30;
const ENAMETOOLONG: i32 = 36;
const ENOSYS: i32 = 38;
const ENOTEMPTY: i32 = 39;
const ELOOP: i32 = 40;
const ESTALE: i32 = 116;

// Linux open flags.
const O_ACCMODE: u32 = 3;
const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_CREAT: u32 = 0o100;
const O_EXCL: u32 = 0o200;
const O_TRUNC: u32 = 0o1000;
const O_APPEND: u32 = 0o2000;

// File types (mode bits) and directory entry types.
#[cfg_attr(unix, allow(dead_code))]
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
#[cfg_attr(unix, allow(dead_code))]
const S_IFLNK: u32 = 0o120000;
const S_IFMT: u32 = 0o170000;
const DT_DIR: u32 = 4;
const DT_REG: u32 = 8;
const DT_LNK: u32 = 10;

// SETATTR `valid` bits.
const FATTR_MODE: u32 = 1 << 0;
const FATTR_UID: u32 = 1 << 1;
const FATTR_GID: u32 = 1 << 2;
const FATTR_SIZE: u32 = 1 << 3;
const FATTR_ATIME: u32 = 1 << 4;
const FATTR_MTIME: u32 = 1 << 5;
const FATTR_FH: u32 = 1 << 6;
const FATTR_ATIME_NOW: u32 = 1 << 7;
const FATTR_MTIME_NOW: u32 = 1 << 8;

// INIT flags.
const FUSE_ASYNC_READ: u32 = 1 << 0;
const FUSE_ATOMIC_O_TRUNC: u32 = 1 << 3;
const FUSE_BIG_WRITES: u32 = 1 << 5;
const FUSE_AUTO_INVAL_DATA: u32 = 1 << 12;
const FUSE_MAX_PAGES: u32 = 1 << 22;

const RENAME_NOREPLACE: u32 = 1;

type Reply = Result<Vec<u8>, i32>;

fn errno(e: &io::Error) -> i32 {
    #[cfg(target_os = "linux")]
    if let Some(n) = e.raw_os_error() {
        return n;
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    if let Some(n) = e.raw_os_error() {
        // BSD/macOS numbers that differ from Linux.
        return match n {
            62 => ELOOP,
            63 => ENAMETOOLONG,
            66 => ENOTEMPTY,
            78 => ENOSYS,
            n if n < 35 => n, // the classic values agree
            _ => EIO,
        };
    }
    match e.kind() {
        io::ErrorKind::NotFound => ENOENT,
        io::ErrorKind::PermissionDenied => EACCES,
        io::ErrorKind::AlreadyExists => EEXIST,
        io::ErrorKind::InvalidInput => EINVAL,
        io::ErrorKind::Unsupported => ENOSYS,
        _ => match e.raw_os_error() {
            // Windows: ERROR_DIR_NOT_EMPTY, ERROR_DIRECTORY, ERROR_DISK_FULL.
            Some(145) => ENOTEMPTY,
            Some(267) => ENOTDIR,
            Some(112) => ENOSPC,
            _ => EIO,
        },
    }
}

fn io_err(e: io::Error) -> i32 {
    errno(&e)
}

struct Node {
    /// Path relative to the shared folder; `None` once the guest deleted or
    /// replaced the file.
    path: Option<PathBuf>,
    lookups: u64,
}

enum Handle {
    File(File),
    /// A directory listing taken at OPENDIR: (name, inode, type).
    Dir(Vec<(Vec<u8>, u64, u32)>),
}

pub struct Server {
    root: PathBuf,
    root_canonical: PathBuf,
    read_only: bool,
    nodes: HashMap<u64, Node>,
    by_path: HashMap<PathBuf, u64>,
    next_node: u64,
    handles: HashMap<u64, Handle>,
    next_handle: u64,
}

/// Little-endian reader over a request body.
struct Args<'a>(&'a [u8]);

impl<'a> Args<'a> {
    fn u32(&mut self) -> Result<u32, i32> {
        let (a, rest) = self.0.split_at_checked(4).ok_or(EINVAL)?;
        self.0 = rest;
        Ok(u32::from_le_bytes(a.try_into().expect("4")))
    }

    fn u64(&mut self) -> Result<u64, i32> {
        let (a, rest) = self.0.split_at_checked(8).ok_or(EINVAL)?;
        self.0 = rest;
        Ok(u64::from_le_bytes(a.try_into().expect("8")))
    }

    fn skip(&mut self, n: usize) -> Result<(), i32> {
        self.0 = self.0.get(n..).ok_or(EINVAL)?;
        Ok(())
    }

    /// A NUL-terminated name.
    fn name(&mut self) -> Result<&'a [u8], i32> {
        let end = self.0.iter().position(|&b| b == 0).ok_or(EINVAL)?;
        let (n, rest) = self.0.split_at(end);
        self.0 = &rest[1..];
        Ok(n)
    }

    fn rest(&self) -> &'a [u8] {
        self.0
    }
}

fn name_to_os(name: &[u8]) -> Result<std::ffi::OsString, i32> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(EINVAL);
    }
    if name.len() > 255 {
        return Err(ENAMETOOLONG);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::ffi::OsStr::from_bytes(name).to_os_string())
    }
    #[cfg(not(unix))]
    {
        let s = std::str::from_utf8(name).map_err(|_| EINVAL)?;
        if s.contains(['\\', ':', '*', '?', '"', '<', '>', '|']) {
            return Err(EINVAL);
        }
        Ok(s.into())
    }
}

fn os_to_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().into_owned().into_bytes()
    }
}

fn time_parts(t: io::Result<SystemTime>) -> (u64, u32) {
    t.ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs(), d.subsec_nanos()))
}

/// `struct fuse_attr` (88 bytes).
fn attr(meta: &Metadata, nodeid: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(88);
    let (atime, atimens) = time_parts(meta.accessed());
    let (mtime, mtimens) = time_parts(meta.modified());
    #[cfg(unix)]
    let (ino, blocks, ctime, ctimens, mode, nlink, uid, gid, rdev, blksize) = {
        use std::os::unix::fs::MetadataExt;
        (
            meta.ino(),
            meta.blocks(),
            meta.ctime() as u64,
            meta.ctime_nsec() as u32,
            meta.mode(),
            meta.nlink() as u32,
            meta.uid(),
            meta.gid(),
            meta.rdev() as u32,
            meta.blksize() as u32,
        )
    };
    #[cfg(not(unix))]
    let (ino, blocks, ctime, ctimens, mode, nlink, uid, gid, rdev, blksize) = {
        let ft = meta.file_type();
        let perm = if meta.permissions().readonly() {
            0o555
        } else {
            0o777
        };
        let kind = if ft.is_dir() {
            S_IFDIR
        } else if ft.is_symlink() {
            S_IFLNK
        } else {
            S_IFREG
        };
        let mode =
            kind | if ft.is_dir() {
                perm & 0o755
            } else {
                perm & 0o644
            } | (perm & 0o200);
        (
            nodeid,
            meta.len().div_ceil(512),
            mtime,
            mtimens,
            mode,
            1u32,
            0u32,
            0u32,
            0u32,
            4096u32,
        )
    };
    #[cfg(unix)]
    let _ = nodeid;
    for v in [ino, meta.len(), blocks, atime, mtime, ctime] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    for v in [
        atimens, mtimens, ctimens, mode, nlink, uid, gid, rdev, blksize, 0,
    ] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    b
}

fn dirent_type(meta: &Metadata) -> u32 {
    let ft = meta.file_type();
    if ft.is_dir() {
        DT_DIR
    } else if ft.is_symlink() {
        DT_LNK
    } else if ft.is_file() {
        DT_REG
    } else {
        0
    }
}

fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(f, buf, off);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(f, buf, off);
}

/// Opens a file without following a symlink in the last component.
fn open_nofollow(o: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW);
    }
    o
}

impl Server {
    pub fn new(root: &Path, read_only: bool) -> io::Result<Self> {
        let root_canonical = root.canonicalize()?;
        if !root_canonical.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} isn't a folder", root.display()),
            ));
        }
        let mut s = Self {
            root: root_canonical.clone(),
            root_canonical,
            read_only,
            nodes: HashMap::new(),
            by_path: HashMap::new(),
            next_node: 2,
            handles: HashMap::new(),
            next_handle: 1,
        };
        s.reset();
        Ok(s)
    }

    /// Forgets all nodes and open files (the driver reset the device).
    pub fn reset(&mut self) {
        self.nodes.clear();
        self.by_path.clear();
        self.handles.clear();
        self.nodes.insert(
            ROOT,
            Node {
                path: Some(PathBuf::new()),
                lookups: 1,
            },
        );
        self.by_path.insert(PathBuf::new(), ROOT);
    }

    /// Handles one request; returns the reply (empty for requests that
    /// get none).
    pub fn handle(&mut self, req: &[u8]) -> Vec<u8> {
        if req.len() < 40 {
            return Vec::new();
        }
        let len = (u32::from_le_bytes(req[0..4].try_into().expect("4")) as usize).min(req.len());
        let opcode = u32::from_le_bytes(req[4..8].try_into().expect("4"));
        let unique = u64::from_le_bytes(req[8..16].try_into().expect("8"));
        let nodeid = u64::from_le_bytes(req[16..24].try_into().expect("8"));
        let body = &req[40..len.max(40)];
        let result = match opcode {
            FORGET => {
                let n = Args(body).u64().unwrap_or(0);
                self.forget(nodeid, n);
                return Vec::new();
            }
            BATCH_FORGET => {
                let mut a = Args(body);
                let count = a.u32().unwrap_or(0);
                let _ = a.u32();
                for _ in 0..count {
                    let (Ok(id), Ok(n)) = (a.u64(), a.u64()) else {
                        break;
                    };
                    self.forget(id, n);
                }
                return Vec::new();
            }
            INTERRUPT => return Vec::new(),
            _ => self.dispatch(opcode, nodeid, Args(body)),
        };
        let mut out = Vec::with_capacity(16);
        match result {
            Ok(payload) => {
                out.extend_from_slice(&(16 + payload.len() as u32).to_le_bytes());
                out.extend_from_slice(&0i32.to_le_bytes());
                out.extend_from_slice(&unique.to_le_bytes());
                out.extend_from_slice(&payload);
            }
            Err(e) => {
                out.extend_from_slice(&16u32.to_le_bytes());
                out.extend_from_slice(&(-e).to_le_bytes());
                out.extend_from_slice(&unique.to_le_bytes());
            }
        }
        out
    }

    fn dispatch(&mut self, opcode: u32, nodeid: u64, mut a: Args) -> Reply {
        let writes = matches!(
            opcode,
            SETATTR
                | SYMLINK
                | MKNOD
                | MKDIR
                | UNLINK
                | RMDIR
                | RENAME
                | RENAME2
                | LINK
                | WRITE
                | CREATE
        );
        if writes && self.read_only {
            return Err(EROFS);
        }
        match opcode {
            INIT => self.init(a),
            DESTROY => {
                self.reset();
                Ok(Vec::new())
            }
            LOOKUP => {
                let name = a.name()?;
                self.lookup(nodeid, name)
            }
            GETATTR => {
                let _flags = a.u32()?;
                let _ = a.u32()?;
                let fh = a.u64()?;
                let meta = match self.handles.get(&fh) {
                    Some(Handle::File(f)) if _flags & 1 != 0 => f.metadata().map_err(io_err)?,
                    _ => std::fs::symlink_metadata(self.full(nodeid)?).map_err(io_err)?,
                };
                Ok(attr_out(&meta, nodeid))
            }
            SETATTR => self.setattr(nodeid, a),
            READLINK => {
                let target = std::fs::read_link(self.full(nodeid)?).map_err(io_err)?;
                Ok(os_to_bytes(target.as_os_str()))
            }
            SYMLINK => {
                let name = a.name()?;
                let target = a.name()?;
                let (_, full) = self.child(nodeid, name)?;
                make_symlink(target, &full).map_err(|e| match e.kind() {
                    io::ErrorKind::Unsupported => EPERM,
                    _ => errno(&e),
                })?;
                self.lookup(nodeid, name)
            }
            MKNOD => {
                let mode = a.u32()?;
                let _rdev = a.u32()?;
                let umask = a.u32()?;
                let _ = a.u32()?;
                let name = a.name()?;
                if mode & S_IFMT != S_IFREG {
                    return Err(EPERM); // no device nodes, FIFOs or sockets
                }
                let (_, full) = self.child(nodeid, name)?;
                create_file(&full, mode & !umask).map_err(io_err)?;
                self.lookup(nodeid, name)
            }
            MKDIR => {
                let mode = a.u32()?;
                let umask = a.u32()?;
                let name = a.name()?;
                let (_, full) = self.child(nodeid, name)?;
                #[cfg_attr(not(unix), allow(unused_mut))]
                let mut b = std::fs::DirBuilder::new();
                #[cfg(unix)]
                std::os::unix::fs::DirBuilderExt::mode(&mut b, (mode & !umask) & 0o7777);
                #[cfg(not(unix))]
                let _ = (mode, umask);
                b.create(&full).map_err(io_err)?;
                self.lookup(nodeid, name)
            }
            UNLINK | RMDIR => {
                let name = a.name()?;
                let (rel, full) = self.child(nodeid, name)?;
                if opcode == UNLINK {
                    std::fs::remove_file(&full).map_err(io_err)?;
                } else {
                    std::fs::remove_dir(&full).map_err(io_err)?;
                }
                self.detach(&rel);
                Ok(Vec::new())
            }
            RENAME | RENAME2 => {
                let newdir = a.u64()?;
                let flags = if opcode == RENAME2 {
                    let f = a.u32()?;
                    let _ = a.u32()?;
                    f
                } else {
                    0
                };
                let old = a.name()?;
                let new = a.name()?;
                self.rename(nodeid, old, newdir, new, flags)
            }
            LINK => {
                let old = a.u64()?;
                let name = a.name()?;
                let src = self.full(old)?;
                let (_, full) = self.child(nodeid, name)?;
                std::fs::hard_link(&src, &full).map_err(io_err)?;
                self.lookup(nodeid, name)
            }
            OPEN => {
                let flags = a.u32()?;
                if self.read_only && flags & O_ACCMODE != 0 {
                    return Err(EROFS);
                }
                let full = self.full(nodeid)?;
                let mut o = OpenOptions::new();
                apply_flags(&mut o, flags);
                let f = open_nofollow(&mut o).open(&full).map_err(io_err)?;
                if f.metadata().map_err(io_err)?.is_dir() {
                    return Err(EISDIR);
                }
                Ok(open_out(self.add_handle(Handle::File(f))))
            }
            CREATE => {
                let flags = a.u32()?;
                let mode = a.u32()?;
                let umask = a.u32()?;
                let _ = a.u32()?;
                let name = a.name()?;
                let (_, full) = self.child(nodeid, name)?;
                let mut o = OpenOptions::new();
                apply_flags(&mut o, flags);
                if flags & O_EXCL != 0 {
                    o.create_new(true);
                } else {
                    o.create(true);
                }
                if flags & O_ACCMODE == 0 {
                    o.write(true); // creating needs write access on Windows
                }
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut o, (mode & !umask) & 0o7777);
                #[cfg(not(unix))]
                let _ = (mode, umask);
                let f = open_nofollow(&mut o).open(&full).map_err(io_err)?;
                let mut out = self.lookup(nodeid, name)?;
                out.extend(open_out(self.add_handle(Handle::File(f))));
                Ok(out)
            }
            READ => {
                let fh = a.u64()?;
                let off = a.u64()?;
                let size = a.u32()?.min(MAX_WRITE);
                let Some(Handle::File(f)) = self.handles.get(&fh) else {
                    return Err(EBADF);
                };
                let mut buf = vec![0u8; size as usize];
                let mut done = 0;
                while done < buf.len() {
                    let n = read_at(f, &mut buf[done..], off + done as u64).map_err(io_err)?;
                    if n == 0 {
                        break;
                    }
                    done += n;
                }
                buf.truncate(done);
                Ok(buf)
            }
            WRITE => {
                let fh = a.u64()?;
                let off = a.u64()?;
                let size = a.u32()?;
                a.skip(4 + 8 + 4 + 4)?;
                let data = a.rest().get(..size as usize).ok_or(EINVAL)?;
                let Some(Handle::File(f)) = self.handles.get(&fh) else {
                    return Err(EBADF);
                };
                crate::disk::write_at(f, data, off).map_err(io_err)?;
                let mut out = size.to_le_bytes().to_vec();
                out.extend_from_slice(&0u32.to_le_bytes());
                Ok(out)
            }
            STATFS => Ok(statfs(&self.root)),
            RELEASE | RELEASEDIR => {
                let fh = a.u64()?;
                self.handles.remove(&fh);
                Ok(Vec::new())
            }
            FSYNC | FSYNCDIR => {
                let fh = a.u64()?;
                let datasync = a.u32()? & 1 != 0;
                if let Some(Handle::File(f)) = self.handles.get(&fh) {
                    if datasync {
                        f.sync_data()
                    } else {
                        f.sync_all()
                    }
                    .map_err(io_err)?;
                }
                Ok(Vec::new())
            }
            FLUSH | ACCESS => Ok(Vec::new()),
            OPENDIR => {
                let full = self.full(nodeid)?;
                let meta = std::fs::symlink_metadata(&full).map_err(io_err)?;
                if !meta.is_dir() {
                    return Err(ENOTDIR);
                }
                let mut entries =
                    vec![(b".".to_vec(), nodeid, DT_DIR), (b"..".to_vec(), 1, DT_DIR)];
                for e in std::fs::read_dir(&full).map_err(io_err)? {
                    let e = e.map_err(io_err)?;
                    let Ok(m) = e.path().symlink_metadata() else {
                        continue;
                    };
                    #[cfg(unix)]
                    let ino = std::os::unix::fs::MetadataExt::ino(&m);
                    #[cfg(not(unix))]
                    let ino = 0xFFFF_FFFFu64; // unknown: the guest looks it up
                    entries.push((os_to_bytes(&e.file_name()), ino, dirent_type(&m)));
                }
                Ok(open_out(self.add_handle(Handle::Dir(entries))))
            }
            READDIR => {
                let fh = a.u64()?;
                let off = a.u64()? as usize;
                let size = a.u32()? as usize;
                let Some(Handle::Dir(entries)) = self.handles.get(&fh) else {
                    return Err(EBADF);
                };
                let mut out = Vec::new();
                for (i, (name, ino, kind)) in entries.iter().enumerate().skip(off) {
                    let rec = 24 + name.len();
                    let padded = rec.div_ceil(8) * 8;
                    if out.len() + padded > size {
                        break;
                    }
                    out.extend_from_slice(&ino.to_le_bytes());
                    out.extend_from_slice(&(i as u64 + 1).to_le_bytes());
                    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    out.extend_from_slice(&kind.to_le_bytes());
                    out.extend_from_slice(name);
                    out.resize(out.len() + padded - rec, 0);
                }
                Ok(out)
            }
            _ => Err(ENOSYS),
        }
    }

    fn init(&mut self, mut a: Args) -> Reply {
        let major = a.u32()?;
        let _minor = a.u32()?;
        let max_readahead = a.u32()?;
        let flags = a.u32()?;
        if major < 7 {
            return Err(EPROTO);
        }
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&7u32.to_le_bytes());
        out.extend_from_slice(&31u32.to_le_bytes());
        out.extend_from_slice(&max_readahead.to_le_bytes());
        let ours = FUSE_ASYNC_READ
            | FUSE_ATOMIC_O_TRUNC
            | FUSE_BIG_WRITES
            | FUSE_AUTO_INVAL_DATA
            | FUSE_MAX_PAGES;
        out.extend_from_slice(&(flags & ours).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes()); // max_background
        out.extend_from_slice(&12u16.to_le_bytes()); // congestion_threshold
        out.extend_from_slice(&MAX_WRITE.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // time_gran: 1 ns
        out.extend_from_slice(&MAX_PAGES.to_le_bytes());
        out.resize(64, 0);
        Ok(out)
    }

    fn add_handle(&mut self, h: Handle) -> u64 {
        let fh = self.next_handle;
        self.next_handle += 1;
        self.handles.insert(fh, h);
        fh
    }

    fn rel(&self, nodeid: u64) -> Result<PathBuf, i32> {
        match self.nodes.get(&nodeid) {
            Some(Node { path: Some(p), .. }) => Ok(p.clone()),
            Some(_) => Err(ENOENT),
            None => Err(ESTALE),
        }
    }

    fn full(&self, nodeid: u64) -> Result<PathBuf, i32> {
        let rel = self.rel(nodeid)?;
        let full = self.root.join(&rel);
        self.check_parent(&full, &rel)?;
        Ok(full)
    }

    /// The child `name` of directory `parent`: (relative, full) paths.
    fn child(&self, parent: u64, name: &[u8]) -> Result<(PathBuf, PathBuf), i32> {
        let rel = self.rel(parent)?.join(name_to_os(name)?);
        let full = self.root.join(&rel);
        self.check_parent(&full, &rel)?;
        Ok((rel, full))
    }

    /// The folder holding `full` must resolve inside the shared folder (a
    /// directory on the way may have been swapped for a symlink).
    fn check_parent(&self, full: &Path, rel: &Path) -> Result<(), i32> {
        if rel.as_os_str().is_empty() {
            return Ok(());
        }
        let parent = full.parent().ok_or(EINVAL)?;
        let canon = parent.canonicalize().map_err(io_err)?;
        if canon.starts_with(&self.root_canonical) {
            Ok(())
        } else {
            Err(EACCES)
        }
    }

    fn lookup(&mut self, parent: u64, name: &[u8]) -> Reply {
        let (rel, full) = self.child(parent, name)?;
        let meta = std::fs::symlink_metadata(&full).map_err(io_err)?;
        let id = match self.by_path.get(&rel) {
            Some(&id) => id,
            None => {
                let id = self.next_node;
                self.next_node += 1;
                self.nodes.insert(
                    id,
                    Node {
                        path: Some(rel.clone()),
                        lookups: 0,
                    },
                );
                self.by_path.insert(rel, id);
                id
            }
        };
        if let Some(n) = self.nodes.get_mut(&id) {
            n.lookups += 1;
        }
        Ok(entry_out(&meta, id))
    }

    fn forget(&mut self, nodeid: u64, n: u64) {
        if nodeid == ROOT {
            return;
        }
        let gone = match self.nodes.get_mut(&nodeid) {
            Some(node) => {
                node.lookups = node.lookups.saturating_sub(n);
                node.lookups == 0
            }
            None => false,
        };
        if gone {
            if let Some(Node { path: Some(p), .. }) = self.nodes.remove(&nodeid) {
                if self.by_path.get(&p) == Some(&nodeid) {
                    self.by_path.remove(&p);
                }
            }
        }
    }

    /// The file at `rel` is gone (deleted or replaced): its node stops
    /// resolving.
    fn detach(&mut self, rel: &Path) {
        if let Some(id) = self.by_path.remove(rel) {
            if let Some(n) = self.nodes.get_mut(&id) {
                n.path = None;
            }
        }
    }

    fn rename(&mut self, olddir: u64, old: &[u8], newdir: u64, new: &[u8], flags: u32) -> Reply {
        if flags & !RENAME_NOREPLACE != 0 {
            return Err(EINVAL); // RENAME_EXCHANGE and WHITEOUT aren't supported
        }
        let (from_rel, from) = self.child(olddir, old)?;
        let (to_rel, to) = self.child(newdir, new)?;
        if flags & RENAME_NOREPLACE != 0 && std::fs::symlink_metadata(&to).is_ok() {
            return Err(EEXIST);
        }
        std::fs::rename(&from, &to).map_err(|e| match errno(&e) {
            EXDEV => EXDEV,
            n => n,
        })?;
        if from_rel == to_rel {
            return Ok(Vec::new());
        }
        self.detach(&to_rel);
        // Move the node and everything under it.
        let moved: Vec<(PathBuf, u64)> = self
            .by_path
            .iter()
            .filter(|(p, _)| p.starts_with(&from_rel))
            .map(|(p, &id)| (p.clone(), id))
            .collect();
        for (p, id) in moved {
            let suffix = p.strip_prefix(&from_rel).expect("filtered by prefix");
            let np = if suffix.as_os_str().is_empty() {
                to_rel.clone()
            } else {
                to_rel.join(suffix)
            };
            self.by_path.remove(&p);
            self.detach(&np);
            self.by_path.insert(np.clone(), id);
            if let Some(n) = self.nodes.get_mut(&id) {
                n.path = Some(np);
            }
        }
        Ok(Vec::new())
    }

    fn setattr(&mut self, nodeid: u64, mut a: Args) -> Reply {
        let valid = a.u32()?;
        let _ = a.u32()?;
        let fh = a.u64()?;
        let size = a.u64()?;
        let _lock_owner = a.u64()?;
        let atime = a.u64()?;
        let mtime = a.u64()?;
        let _ctime = a.u64()?;
        let atimens = a.u32()?;
        let mtimens = a.u32()?;
        let _ctimens = a.u32()?;
        let mode = a.u32()?;
        let _ = a.u32()?;
        let uid = a.u32()?;
        let gid = a.u32()?;
        let full = self.full(nodeid)?;
        let handle = match (valid & FATTR_FH != 0, self.handles.get(&fh)) {
            (true, Some(Handle::File(f))) => Some(f),
            _ => None,
        };
        if valid & FATTR_SIZE != 0 {
            if size > i64::MAX as u64 {
                return Err(EFBIG);
            }
            match handle {
                Some(f) => f.set_len(size),
                None => open_nofollow(OpenOptions::new().write(true))
                    .open(&full)
                    .and_then(|f| f.set_len(size)),
            }
            .map_err(io_err)?;
        }
        if valid & FATTR_MODE != 0 {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if !std::fs::symlink_metadata(&full)
                    .map_err(io_err)?
                    .file_type()
                    .is_symlink()
                {
                    std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode & 0o7777))
                        .map_err(io_err)?;
                }
            }
            #[cfg(not(unix))]
            {
                let mut p = std::fs::metadata(&full).map_err(io_err)?.permissions();
                p.set_readonly(mode & 0o222 == 0);
                std::fs::set_permissions(&full, p).map_err(io_err)?;
            }
        }
        if valid & (FATTR_UID | FATTR_GID) != 0 {
            #[cfg(unix)]
            std::os::unix::fs::lchown(
                &full,
                (valid & FATTR_UID != 0).then_some(uid),
                (valid & FATTR_GID != 0).then_some(gid),
            )
            .map_err(io_err)?;
            #[cfg(not(unix))]
            let _ = (uid, gid);
        }
        if valid & (FATTR_ATIME | FATTR_MTIME) != 0 {
            let when = |now: bool, s: u64, ns: u32| {
                if now {
                    SystemTime::now()
                } else {
                    UNIX_EPOCH + Duration::new(s, ns)
                }
            };
            let mut times = std::fs::FileTimes::new();
            if valid & FATTR_ATIME != 0 {
                times = times.set_accessed(when(valid & FATTR_ATIME_NOW != 0, atime, atimens));
            }
            if valid & FATTR_MTIME != 0 {
                times = times.set_modified(when(valid & FATTR_MTIME_NOW != 0, mtime, mtimens));
            }
            let r = match handle {
                Some(f) => f.set_times(times),
                None => open_for_times(&full).and_then(|f| f.set_times(times)),
            };
            // Symlinks can't be opened to set their times: ignore.
            if let Err(e) = r {
                if errno(&e) != ELOOP {
                    return Err(errno(&e));
                }
            }
        }
        let meta = std::fs::symlink_metadata(&full).map_err(io_err)?;
        Ok(attr_out(&meta, nodeid))
    }
}

const EPROTO: i32 = 71;

fn make_symlink(target: &[u8], at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), at)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, at);
        Err(io::ErrorKind::Unsupported.into())
    }
}

fn open_for_times(full: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.write(true).custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS (folders)
    }
    #[cfg(not(windows))]
    o.read(true);
    open_nofollow(&mut o).open(full)
}

fn apply_flags(o: &mut OpenOptions, flags: u32) {
    match flags & O_ACCMODE {
        O_WRONLY => o.write(true),
        O_RDWR => o.read(true).write(true),
        _ => o.read(true),
    };
    if flags & O_APPEND != 0 {
        o.append(true);
    }
    if flags & O_TRUNC != 0 && flags & O_ACCMODE != 0 {
        o.truncate(true);
    }
    let _ = O_CREAT;
}

fn create_file(full: &Path, mode: u32) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, mode & 0o7777);
    #[cfg(not(unix))]
    let _ = mode;
    open_nofollow(&mut o).open(full)
}

fn entry_out(meta: &Metadata, nodeid: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(128);
    b.extend_from_slice(&nodeid.to_le_bytes());
    b.extend_from_slice(&0u64.to_le_bytes()); // generation
    b.extend_from_slice(&VALID_SECS.to_le_bytes());
    b.extend_from_slice(&VALID_SECS.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend(attr(meta, nodeid));
    b
}

fn attr_out(meta: &Metadata, nodeid: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(104);
    b.extend_from_slice(&VALID_SECS.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend(attr(meta, nodeid));
    b
}

fn open_out(fh: u64) -> Vec<u8> {
    let mut b = fh.to_le_bytes().to_vec();
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b
}

/// `struct fuse_kstatfs` (80 bytes).
fn statfs(root: &Path) -> Vec<u8> {
    #[allow(unused_mut)]
    let mut v: (u64, u64, u64, u64, u64, u32, u32) =
        (1 << 30, 1 << 29, 1 << 29, 1 << 20, 1 << 19, 4096, 255);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if let Ok(c) = std::ffi::CString::new(root.as_os_str().as_bytes()) {
            let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: valid C string and output struct.
            if unsafe { libc::statvfs(c.as_ptr(), &mut s) } == 0 {
                v = (
                    s.f_blocks as u64,
                    s.f_bfree as u64,
                    s.f_bavail as u64,
                    s.f_files as u64,
                    s.f_ffree as u64,
                    s.f_frsize as u32,
                    s.f_namemax as u32,
                );
            }
        }
    }
    #[cfg(not(unix))]
    let _ = root;
    let mut b = Vec::with_capacity(80);
    for x in [v.0, v.1, v.2, v.3, v.4] {
        b.extend_from_slice(&x.to_le_bytes());
    }
    for x in [v.5, v.6, v.5, 0] {
        b.extend_from_slice(&x.to_le_bytes());
    }
    b.resize(80, 0);
    b
}

#[cfg(test)]
mod tests;
