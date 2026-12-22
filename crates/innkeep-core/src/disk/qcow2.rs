// SPDX-License-Identifier: GPL-2.0-or-later
//! qcow2 images (QEMU's format, versions 2 and 3): reading and writing,
//! backing files, zero clusters and compressed (zlib) clusters.
//!
//! The image grows as the guest writes: a guest cluster gets a host cluster
//! on first write, appended at the end of the file. Writes to clusters that
//! come from a backing file or a compressed cluster copy the old contents
//! first (copy-on-write), so a qcow2 overlay on a base image is a snapshot.
//!
//! Not supported: internal snapshots (images holding them open read-only),
//! encryption, external data files, extended L2 entries, zstd compression.
//! Clusters replaced by copy-on-write of a compressed cluster aren't freed
//! (`qemu-img check -r leaks` reclaims them).
//!
//! Layout reference: QEMU's docs/interop/qcow2.txt.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{invalid, open_chain, read_at, write_at, DiskImage, Format};

pub const MAGIC: [u8; 4] = *b"QFI\xfb";

const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
const COPIED: u64 = 1 << 63;
const COMPRESSED: u64 = 1 << 62;
const ZERO: u64 = 1;

const INCOMPAT_DIRTY: u64 = 1 << 0;
const INCOMPAT_CORRUPT: u64 = 1 << 1;
const INCOMPAT_KNOWN: u64 = INCOMPAT_DIRTY | INCOMPAT_CORRUPT;

const EXT_END: u32 = 0;
const EXT_BACKING_FORMAT: u32 = 0xE279_2ACA;

/// L2 tables kept in memory (each is one cluster, 64 KiB by default).
const L2_CACHE: usize = 64;

fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

/// What the header says, plus where the backing file is.
#[derive(Debug)]
pub struct Info {
    pub version: u32,
    pub size: u64,
    pub cluster_bits: u32,
    pub backing_file: Option<String>,
    pub backing_format: Option<String>,
    pub snapshots: u32,
}

pub struct Qcow2 {
    size: u64,
    read_only: bool,
    info: Info,
    inner: Mutex<Inner>,
}

struct Inner {
    file: File,
    cluster_bits: u32,
    l1_offset: u64,
    l1: Vec<u64>,
    refcount_order: u32,
    refcount_table_offset: u64,
    refcount_table: Vec<u64>,
    backing: Option<Box<dyn DiskImage>>,
    l2_cache: HashMap<u64, Vec<u64>>,
    next_free: u64,
}

/// Reads and checks the header.
pub fn info(path: &Path) -> io::Result<Info> {
    let file = File::open(path)?;
    Ok(parse_header(&file, path)?.0)
}

struct Header {
    cluster_bits: u32,
    l1_size: u32,
    l1_offset: u64,
    refcount_table_offset: u64,
    refcount_table_clusters: u32,
    refcount_order: u32,
    incompatible: u64,
}

fn parse_header(file: &File, path: &Path) -> io::Result<(Info, Header)> {
    let bad = |what: &str| invalid(format!("{}: {what}", path.display()));
    let mut h = vec![0u8; 104];
    read_at(file, &mut h[..72], 0)?;
    if h[..4] != MAGIC {
        return Err(bad("not a qcow2 image"));
    }
    let version = be32(&h, 4);
    if version != 2 && version != 3 {
        return Err(bad(&format!("qcow2 version {version} isn't supported")));
    }
    let backing_offset = be64(&h, 8);
    let backing_size = be32(&h, 16);
    let cluster_bits = be32(&h, 20);
    let size = be64(&h, 24);
    let crypt = be32(&h, 32);
    let l1_size = be32(&h, 36);
    let l1_offset = be64(&h, 40);
    let refcount_table_offset = be64(&h, 48);
    let refcount_table_clusters = be32(&h, 56);
    let snapshots = be32(&h, 60);
    if !(9..=21).contains(&cluster_bits) {
        return Err(bad("bad cluster size"));
    }
    if crypt != 0 {
        return Err(bad("encrypted qcow2 images aren't supported"));
    }
    let (incompatible, refcount_order, header_length) = if version == 3 {
        read_at(file, &mut h[72..104], 72)?;
        (be64(&h, 72), be32(&h, 96), be32(&h, 100))
    } else {
        (0, 4, 72)
    };
    if incompatible & !INCOMPAT_KNOWN != 0 {
        return Err(bad(&format!(
            "uses qcow2 features Innkeep doesn't support (incompatible bits {incompatible:#x})"
        )));
    }
    if incompatible & INCOMPAT_CORRUPT != 0 {
        return Err(bad(
            "is marked corrupt; repair it with `qemu-img check -r all`",
        ));
    }
    if refcount_order > 6 {
        return Err(bad("bad refcount width"));
    }
    let cluster_size = 1u64 << cluster_bits;
    let l2_entries = cluster_size / 8;
    let needed_l1 = size.div_ceil(cluster_size * l2_entries);
    if u64::from(l1_size) < needed_l1 || l1_size > (32 << 20) {
        return Err(bad("L1 table size doesn't match the disk size"));
    }
    if l1_offset & (cluster_size - 1) != 0 || refcount_table_offset & (cluster_size - 1) != 0 {
        return Err(bad("misaligned metadata"));
    }

    // Header extensions (version 3; version 2 images may have them too).
    let mut backing_format = None;
    let mut at = u64::from(header_length.max(72));
    // Extensions run from the end of the header to the backing file name
    // (or the end of the first cluster).
    let ext_end = if backing_offset != 0 {
        backing_offset.min(cluster_size)
    } else {
        cluster_size
    };
    {
        loop {
            if at + 8 > ext_end {
                break;
            }
            let mut e = [0u8; 8];
            read_at(file, &mut e, at)?;
            let (kind, len) = (be32(&e, 0), u64::from(be32(&e, 4)));
            if kind == EXT_END || at + 8 + len > ext_end {
                break;
            }
            if kind == EXT_BACKING_FORMAT {
                let mut name = vec![0u8; len as usize];
                read_at(file, &mut name, at + 8)?;
                backing_format = Some(String::from_utf8_lossy(&name).into_owned());
            }
            at += 8 + len.div_ceil(8) * 8;
        }
    }
    let backing_file = if backing_offset != 0 && backing_size > 0 {
        if backing_size > 1023 {
            return Err(bad("backing file name too long"));
        }
        let mut name = vec![0u8; backing_size as usize];
        read_at(file, &mut name, backing_offset)?;
        Some(String::from_utf8_lossy(&name).into_owned())
    } else {
        None
    };
    Ok((
        Info {
            version,
            size,
            cluster_bits,
            backing_file,
            backing_format,
            snapshots,
        },
        Header {
            cluster_bits,
            l1_size,
            l1_offset,
            refcount_table_offset,
            refcount_table_clusters,
            refcount_order,
            incompatible,
        },
    ))
}

/// Where a backing file named in `image`'s header is: relative names are
/// relative to the image's folder.
pub fn backing_path(image: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        image.parent().unwrap_or(Path::new(".")).join(p)
    }
}

fn read_table(file: &File, offset: u64, entries: usize) -> io::Result<Vec<u64>> {
    let mut b = vec![0u8; entries * 8];
    read_at(file, &mut b, offset)?;
    Ok(b.chunks_exact(8)
        .map(|c| u64::from_be_bytes(c.try_into().expect("8")))
        .collect())
}

impl Qcow2 {
    pub fn open(path: &Path, read_only: bool, depth: usize) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let (info, h) = parse_header(&file, path)?;
        if !read_only && info.snapshots > 0 {
            return Err(invalid(format!(
                "{} has internal snapshots, which Innkeep can only open read-only",
                path.display()
            )));
        }
        if !read_only && h.incompatible & INCOMPAT_DIRTY != 0 {
            return Err(invalid(format!(
                "{} wasn't closed cleanly by QEMU; repair it with `qemu-img check -r all`",
                path.display()
            )));
        }
        let cluster_size = 1u64 << h.cluster_bits;
        let l1 = read_table(&file, h.l1_offset, h.l1_size as usize)?;
        let rt_entries = (u64::from(h.refcount_table_clusters) * cluster_size / 8) as usize;
        let refcount_table = read_table(&file, h.refcount_table_offset, rt_entries)?;
        let backing = match &info.backing_file {
            None => None,
            Some(name) => {
                let format = match info.backing_format.as_deref() {
                    None => None,
                    Some(f) => Some(Format::parse(f).ok_or_else(|| {
                        invalid(format!(
                            "{}: backing format {f} isn't supported",
                            path.display()
                        ))
                    })?),
                };
                let bp = backing_path(path, name);
                Some(open_chain(&bp, format, true, depth + 1).map_err(|e| {
                    io::Error::new(e.kind(), format!("backing file {}: {e}", bp.display()))
                })?)
            }
        };
        let len = file.metadata()?.len();
        let next_free = len.div_ceil(cluster_size) * cluster_size;
        Ok(Self {
            size: info.size,
            read_only,
            info,
            inner: Mutex::new(Inner {
                file,
                cluster_bits: h.cluster_bits,
                l1_offset: h.l1_offset,
                l1,
                refcount_order: h.refcount_order,
                refcount_table_offset: h.refcount_table_offset,
                refcount_table,
                backing,
                l2_cache: HashMap::new(),
                next_free,
            }),
        })
    }

    pub fn info(&self) -> &Info {
        &self.info
    }

    pub fn cluster_size(&self) -> u64 {
        self.inner.lock().expect("qcow2 lock").cluster_size()
    }

    /// Guest offsets of the clusters this file holds itself (data, zero or
    /// compressed), in order. Everything else comes from the backing file.
    pub fn allocated_clusters(&self) -> io::Result<Vec<u64>> {
        let mut inner = self.inner.lock().expect("qcow2 lock");
        let (bits, per) = (inner.cluster_bits, inner.l2_entries());
        let mut out = Vec::new();
        for i in 0..inner.l1.len() {
            let l2 = inner.l1[i] & OFFSET_MASK;
            if l2 == 0 {
                continue;
            }
            let table = inner.l2_table(l2)?.clone();
            for (j, e) in table.iter().enumerate() {
                let guest = ((i as u64) * per + j as u64) << bits;
                if e & !COPIED != 0 && guest < self.size {
                    out.push(guest);
                }
            }
        }
        Ok(out)
    }

    /// Whether this file holds the cluster at guest offset `off` itself.
    pub fn is_allocated(&self, off: u64) -> io::Result<bool> {
        Ok(self.inner.lock().expect("qcow2 lock").l2_entry(off)? & !COPIED != 0)
    }

    /// Grows the disk to `new_size` bytes (the new space reads as zeros, or
    /// as the backing file where it's larger). Shrinking isn't supported.
    pub fn grow(&mut self, new_size: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if new_size < self.size {
            return Err(invalid("qcow2 images can only grow".into()));
        }
        let mut inner = self.inner.lock().expect("qcow2 lock");
        let cs = inner.cluster_size();
        let needed = new_size.div_ceil(cs * inner.l2_entries()) as usize;
        if needed > inner.l1.len() {
            // Move the L1 table to new, contiguous clusters at the end.
            let clusters = (needed as u64 * 8).div_ceil(cs);
            let start = loop {
                let first = inner.alloc_cluster()?;
                let mut ok = true;
                for i in 1..clusters {
                    if inner.alloc_cluster()? != first + i * cs {
                        ok = false; // a refcount block landed in between
                        break;
                    }
                }
                if ok {
                    break first;
                }
            };
            let mut l1 = inner.l1.clone();
            l1.resize(needed, 0);
            let mut bytes = vec![0u8; (clusters * cs) as usize];
            for (i, e) in l1.iter().enumerate() {
                bytes[i * 8..i * 8 + 8].copy_from_slice(&e.to_be_bytes());
            }
            write_at(&inner.file, &bytes, start)?;
            inner.file.sync_data()?;
            let mut h = [0u8; 12];
            h[..4].copy_from_slice(&(needed as u32).to_be_bytes());
            h[4..].copy_from_slice(&start.to_be_bytes());
            write_at(&inner.file, &h, 36)?;
            inner.file.sync_data()?;
            let old = inner.l1_offset;
            let old_clusters = (inner.l1.len() as u64 * 8).div_ceil(cs);
            for i in 0..old_clusters {
                inner.set_refcount(old + i * cs, 0)?;
            }
            inner.l1 = l1;
            inner.l1_offset = start;
        }
        write_at(&inner.file, &new_size.to_be_bytes(), 24)?;
        inner.file.sync_data()?;
        drop(inner);
        self.size = new_size;
        self.info.size = new_size;
        Ok(())
    }

    /// Bytes of guest data stored in this file (not counting backing files).
    pub fn allocated_bytes(&self) -> io::Result<u64> {
        let mut inner = self.inner.lock().expect("qcow2 lock");
        let cs = inner.cluster_size();
        let mut n = 0;
        for i in 0..inner.l1.len() {
            let l2 = inner.l1[i] & OFFSET_MASK;
            if l2 == 0 {
                continue;
            }
            let table = inner.l2_table(l2)?.clone();
            n += table
                .iter()
                .filter(|&&e| e & !COPIED != 0 && e & ZERO == 0)
                .count() as u64;
        }
        Ok(n * cs)
    }
}

impl Inner {
    fn cluster_size(&self) -> u64 {
        1 << self.cluster_bits
    }

    fn l2_entries(&self) -> u64 {
        self.cluster_size() / 8
    }

    fn l2_table(&mut self, offset: u64) -> io::Result<&mut Vec<u64>> {
        if !self.l2_cache.contains_key(&offset) {
            if self.l2_cache.len() >= L2_CACHE {
                self.l2_cache.clear();
            }
            let t = read_table(&self.file, offset, self.l2_entries() as usize)?;
            self.l2_cache.insert(offset, t);
        }
        Ok(self.l2_cache.get_mut(&offset).expect("just inserted"))
    }

    /// The L2 entry for the guest cluster holding `off` (0 if none).
    fn l2_entry(&mut self, off: u64) -> io::Result<u64> {
        let cluster = off >> self.cluster_bits;
        let (l1i, l2i) = (cluster / self.l2_entries(), cluster % self.l2_entries());
        let Some(&l1e) = self.l1.get(l1i as usize) else {
            return Ok(0);
        };
        let l2 = l1e & OFFSET_MASK;
        if l2 == 0 {
            return Ok(0);
        }
        Ok(self.l2_table(l2)?[l2i as usize])
    }

    /// Reads part of one guest cluster.
    fn read_cluster(&mut self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let entry = self.l2_entry(off)?;
        let within = off & (self.cluster_size() - 1);
        if entry & COMPRESSED != 0 {
            let data = self.decompress(entry)?;
            buf.copy_from_slice(&data[within as usize..within as usize + buf.len()]);
            return Ok(());
        }
        let host = entry & OFFSET_MASK;
        if entry & ZERO != 0 {
            buf.fill(0);
        } else if host != 0 {
            read_at(&self.file, buf, host + within)?;
        } else {
            self.read_backing(buf, off)?;
        }
        Ok(())
    }

    fn read_backing(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        buf.fill(0);
        if let Some(b) = &self.backing {
            let size = b.size();
            if off < size {
                let n = buf.len().min((size - off) as usize);
                b.read_at(&mut buf[..n], off)?;
            }
        }
        Ok(())
    }

    fn decompress(&self, entry: u64) -> io::Result<Vec<u8>> {
        let x = 62 - (self.cluster_bits - 8);
        let host = entry & ((1u64 << x) - 1);
        let sectors = ((entry >> x) & ((1u64 << (self.cluster_bits - 8)) - 1)) + 1;
        let len = sectors * 512 - (host & 511);
        let mut data = vec![0u8; len as usize];
        read_at(&self.file, &mut data, host)?;
        let cs = self.cluster_size() as usize;
        let mut out = miniz_oxide::inflate::decompress_to_vec_with_limit(&data, cs)
            .map_err(|e| invalid(format!("bad compressed cluster: {e:?}")))?;
        out.resize(cs, 0);
        Ok(out)
    }

    /// Writes part of one guest cluster, allocating it if needed.
    fn write_cluster(&mut self, data: &[u8], off: u64) -> io::Result<()> {
        let cs = self.cluster_size();
        let within = off & (cs - 1);
        let guest_cluster = off & !(cs - 1);
        let entry = self.l2_entry(off)?;
        let host = entry & OFFSET_MASK;
        if entry & (COMPRESSED | ZERO) == 0 && host != 0 {
            return write_at(&self.file, data, host + within);
        }
        // Build the cluster's new contents: the old contents (unless this
        // write covers all of it) with the write applied.
        let mut cluster = vec![0u8; cs as usize];
        if data.len() as u64 != cs {
            if entry & COMPRESSED != 0 {
                cluster = self.decompress(entry)?;
            } else if entry & ZERO == 0 {
                self.read_backing(&mut cluster, guest_cluster)?;
            }
        }
        cluster[within as usize..within as usize + data.len()].copy_from_slice(data);
        let target = if entry & COMPRESSED == 0 && entry & ZERO != 0 && host != 0 {
            host // a preallocated zero cluster: reuse its space
        } else {
            self.alloc_cluster()?
        };
        write_at(&self.file, &cluster, target)?;
        self.set_l2_entry(off, target | COPIED)
    }

    fn set_l2_entry(&mut self, off: u64, value: u64) -> io::Result<()> {
        let cluster = off >> self.cluster_bits;
        let (l1i, l2i) = (cluster / self.l2_entries(), cluster % self.l2_entries());
        let l1i = l1i as usize;
        if l1i >= self.l1.len() {
            return Err(invalid("write past the end of the L1 table".into()));
        }
        let mut l2 = self.l1[l1i] & OFFSET_MASK;
        if l2 == 0 {
            l2 = self.alloc_cluster()?;
            write_at(&self.file, &vec![0u8; self.cluster_size() as usize], l2)?;
            self.l2_cache
                .insert(l2, vec![0; self.l2_entries() as usize]);
            self.l1[l1i] = l2 | COPIED;
            write_at(
                &self.file,
                &self.l1[l1i].to_be_bytes(),
                self.l1_offset + l1i as u64 * 8,
            )?;
        }
        self.l2_table(l2)?[l2i as usize] = value;
        write_at(&self.file, &value.to_be_bytes(), l2 + l2i * 8)
    }

    /// Takes a new cluster at the end of the file and gives it refcount 1.
    fn alloc_cluster(&mut self) -> io::Result<u64> {
        let c = self.next_free;
        self.next_free += self.cluster_size();
        self.set_refcount(c, 1)?;
        Ok(c)
    }

    fn set_refcount(&mut self, host: u64, value: u64) -> io::Result<()> {
        let cs = self.cluster_size();
        let bits = 1u64 << self.refcount_order;
        let per_block = cs * 8 / bits;
        let index = host >> self.cluster_bits;
        let (ti, bi) = ((index / per_block) as usize, index % per_block);
        if ti >= self.refcount_table.len() {
            return Err(io::Error::other(
                "qcow2 refcount table is full (image too large for its metadata)",
            ));
        }
        let mut block = self.refcount_table[ti] & OFFSET_MASK;
        if block == 0 {
            block = self.next_free;
            self.next_free += cs;
            write_at(&self.file, &vec![0u8; cs as usize], block)?;
            self.refcount_table[ti] = block;
            write_at(
                &self.file,
                &block.to_be_bytes(),
                self.refcount_table_offset + ti as u64 * 8,
            )?;
            // The new block counts itself (it may be the block just made).
            self.set_refcount(block, 1)?;
        }
        let bit = bi * bits;
        let byte = block + bit / 8;
        if bits >= 8 {
            let n = (bits / 8) as usize;
            let b = value.to_be_bytes();
            write_at(&self.file, &b[8 - n..], byte)
        } else {
            let mut cur = [0u8];
            read_at(&self.file, &mut cur, byte)?;
            let shift = bit % 8;
            let mask = (((1u16 << bits) - 1) as u8) << shift;
            cur[0] = (cur[0] & !mask) | (((value as u8) << shift) & mask);
            write_at(&self.file, &cur, byte)
        }
    }
}

/// Splits `[off, off+len)` into pieces that don't cross cluster boundaries.
fn for_each_piece(
    cluster_bits: u32,
    off: u64,
    len: usize,
    mut f: impl FnMut(u64, std::ops::Range<usize>) -> io::Result<()>,
) -> io::Result<()> {
    let cs = 1u64 << cluster_bits;
    let mut done = 0usize;
    while done < len {
        let pos = off + done as u64;
        let n = ((cs - (pos & (cs - 1))) as usize).min(len - done);
        f(pos, done..done + n)?;
        done += n;
    }
    Ok(())
}

impl DiskImage for Qcow2 {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let mut inner = self.inner.lock().expect("qcow2 lock");
        let bits = inner.cluster_bits;
        for_each_piece(bits, off, buf.len(), |pos, r| {
            inner.read_cluster(&mut buf[r], pos)
        })
    }

    fn write_at(&self, buf: &[u8], off: u64) -> io::Result<()> {
        if self.read_only {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if off
            .checked_add(buf.len() as u64)
            .map_or(true, |end| end > self.size)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut inner = self.inner.lock().expect("qcow2 lock");
        let bits = inner.cluster_bits;
        for_each_piece(bits, off, buf.len(), |pos, r| {
            inner.write_cluster(&buf[r], pos)
        })
    }

    fn flush(&self) -> io::Result<()> {
        if self.read_only {
            return Ok(());
        }
        self.inner.lock().expect("qcow2 lock").file.sync_data()
    }

    fn format(&self) -> Format {
        Format::Qcow2
    }
}

/// Points an image at a different backing file (or none). The caller must
/// make sure the new backing file holds the same data for every cluster
/// the image doesn't hold itself.
pub fn set_backing(path: &Path, backing: Option<(&str, Format)>) -> io::Result<()> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let (info, _) = parse_header(&file, path)?;
    let cs = 1usize << info.cluster_bits;
    let mut h = vec![0u8; cs];
    read_at(&file, &mut h, 0)?;
    let header_length = if info.version == 3 {
        be32(&h, 100) as usize
    } else {
        72
    };
    let old_backing = be64(&h, 8) as usize;
    let ext_end = if old_backing != 0 {
        old_backing.min(cs)
    } else {
        cs
    };
    // Keep every extension except the backing format.
    let mut exts: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut at = header_length;
    while at + 8 <= ext_end {
        let (kind, len) = (be32(&h, at), be32(&h, at + 4) as usize);
        if kind == EXT_END || at + 8 + len > ext_end {
            break;
        }
        if kind != EXT_BACKING_FORMAT {
            exts.push((kind, h[at + 8..at + 8 + len].to_vec()));
        }
        at += 8 + len.div_ceil(8) * 8;
    }
    if let Some((_, format)) = backing {
        exts.insert(0, (EXT_BACKING_FORMAT, format.name().as_bytes().to_vec()));
    }
    let mut tail = Vec::new();
    for (kind, data) in &exts {
        tail.extend_from_slice(&kind.to_be_bytes());
        tail.extend_from_slice(&(data.len() as u32).to_be_bytes());
        tail.extend_from_slice(data);
        tail.resize(tail.len().div_ceil(8) * 8, 0);
    }
    tail.extend_from_slice(&[0u8; 8]);
    let name_at = header_length + tail.len();
    let name = backing.map_or(&[][..], |(n, _)| n.as_bytes());
    if name.len() > 1023 || name_at + name.len() > cs {
        return Err(invalid("backing file name too long".into()));
    }
    h[header_length..].fill(0);
    h[header_length..name_at].copy_from_slice(&tail);
    h[name_at..name_at + name.len()].copy_from_slice(name);
    let (off, len) = if name.is_empty() {
        (0, 0)
    } else {
        (name_at as u64, name.len() as u32)
    };
    h[8..16].copy_from_slice(&off.to_be_bytes());
    h[16..20].copy_from_slice(&len.to_be_bytes());
    write_at(&file, &h, 0)?;
    file.sync_all()
}

/// Creates an empty qcow2 (version 3, 64 KiB clusters) image of `size`
/// bytes, optionally on a backing file (`(name as stored, format)`; a
/// relative name is relative to the new image's folder).
pub fn create(path: &Path, size: u64, backing: Option<(&str, Format)>) -> io::Result<()> {
    const BITS: u32 = 16;
    let cs = 1u64 << BITS;
    let l2_cover = cs * (cs / 8);
    let l1_size = size.div_ceil(l2_cover).max(1);
    let l1_clusters = (l1_size * 8).div_ceil(cs);
    // Cluster 0: header; 1: refcount table; 2: refcount block; 3..: L1.
    let total_clusters = 3 + l1_clusters;

    let mut h = vec![0u8; cs as usize];
    h[..4].copy_from_slice(&MAGIC);
    h[4..8].copy_from_slice(&3u32.to_be_bytes());
    h[20..24].copy_from_slice(&BITS.to_be_bytes());
    h[24..32].copy_from_slice(&size.to_be_bytes());
    h[36..40].copy_from_slice(&(l1_size as u32).to_be_bytes());
    h[40..48].copy_from_slice(&(3 * cs).to_be_bytes());
    h[48..56].copy_from_slice(&cs.to_be_bytes());
    h[56..60].copy_from_slice(&1u32.to_be_bytes());
    h[96..100].copy_from_slice(&4u32.to_be_bytes()); // 16-bit refcounts
    h[100..104].copy_from_slice(&104u32.to_be_bytes());
    let mut at = 104usize;
    if let Some((_, format)) = backing {
        let f = format.name().as_bytes();
        h[at..at + 4].copy_from_slice(&EXT_BACKING_FORMAT.to_be_bytes());
        h[at + 4..at + 8].copy_from_slice(&(f.len() as u32).to_be_bytes());
        h[at + 8..at + 8 + f.len()].copy_from_slice(f);
        at += 8 + f.len().div_ceil(8) * 8;
    }
    at += 8; // end-of-extensions marker (zeros)
    if let Some((name, _)) = backing {
        let n = name.as_bytes();
        if n.len() > 1023 || at + n.len() > h.len() {
            return Err(invalid("backing file name too long".into()));
        }
        h[8..16].copy_from_slice(&(at as u64).to_be_bytes());
        h[16..20].copy_from_slice(&(n.len() as u32).to_be_bytes());
        h[at..at + n.len()].copy_from_slice(n);
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)?;
    write_at(&file, &h, 0)?;
    let mut table = vec![0u8; cs as usize];
    table[..8].copy_from_slice(&(2 * cs).to_be_bytes());
    write_at(&file, &table, cs)?;
    let mut block = vec![0u8; cs as usize];
    for i in 0..total_clusters as usize {
        block[2 * i..2 * i + 2].copy_from_slice(&1u16.to_be_bytes());
    }
    write_at(&file, &block, 2 * cs)?;
    file.set_len(total_clusters * cs)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{open, RawDisk};

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("innkeep-q-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn create_write_reopen_read() {
        let p = tmp("a.qcow2");
        create(&p, 3 << 30, None).unwrap();
        let start = std::fs::metadata(&p).unwrap().len();
        {
            let d = open(&p, false).unwrap();
            assert_eq!(d.format(), Format::Qcow2);
            assert_eq!(d.size(), 3 << 30);
            // Crosses a cluster boundary and an L2 boundary far up the disk.
            d.write_at(&[0xAA; 1000], (64 << 10) - 500).unwrap();
            d.write_at(&[0x55; 4096], (2 << 30) + 12345).unwrap();
            d.flush().unwrap();
        }
        let d = open(&p, false).unwrap();
        let mut b = vec![0u8; 1100];
        d.read_at(&mut b, (64 << 10) - 550).unwrap();
        assert!(b[..50].iter().all(|&x| x == 0));
        assert!(b[50..1050].iter().all(|&x| x == 0xAA));
        assert!(b[1050..].iter().all(|&x| x == 0));
        let mut c = vec![0u8; 4096];
        d.read_at(&mut c, (2 << 30) + 12345).unwrap();
        assert!(c.iter().all(|&x| x == 0x55));
        // 3 data clusters + 2 L2 tables, and nothing for the rest.
        let grown = std::fs::metadata(&p).unwrap().len() - start;
        assert_eq!(grown, 5 * (64 << 10));
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn overlay_copies_on_write() {
        let base = tmp("base.raw");
        std::fs::write(&base, vec![0x11u8; 1 << 20]).unwrap();
        let top = tmp("top.qcow2");
        let base_name = base.file_name().unwrap().to_str().unwrap();
        create(&top, 1 << 20, Some((base_name, Format::Raw))).unwrap();
        let d = open(&top, false).unwrap();
        d.write_at(&[0x22; 10], 100).unwrap();
        let mut b = vec![0u8; 200];
        d.read_at(&mut b, 0).unwrap();
        assert!(b[..100].iter().all(|&x| x == 0x11));
        assert!(b[100..110].iter().all(|&x| x == 0x22));
        assert!(b[110..].iter().all(|&x| x == 0x11));
        // The base is untouched.
        let raw = RawDisk::open(&base, true).unwrap();
        raw.read_at(&mut b, 0).unwrap();
        assert!(b.iter().all(|&x| x == 0x11));
        std::fs::remove_file(top).unwrap();
        std::fs::remove_file(base).unwrap();
    }

    #[test]
    fn grow_moves_the_l1_table_when_needed() {
        let p = tmp("grow.qcow2");
        create(&p, 1 << 30, None).unwrap();
        {
            let d = open(&p, false).unwrap();
            d.write_at(&[7; 10], 5).unwrap();
        }
        let mut q = Qcow2::open(&p, false, 0).unwrap();
        q.grow(2 << 30).unwrap(); // fits the existing L1 cluster
        q.grow(8 << 40).unwrap(); // 8 TiB: 16384 L1 entries, 2 clusters
        drop(q);
        let d = open(&p, false).unwrap();
        assert_eq!(d.size(), 8 << 40);
        let mut b = [0u8; 10];
        d.read_at(&mut b, 5).unwrap();
        assert_eq!(b, [7; 10]);
        d.write_at(&[9; 4], (8 << 40) - 4).unwrap();
        d.read_at(&mut b[..4], (8 << 40) - 4).unwrap();
        assert_eq!(&b[..4], &[9; 4]);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn rebase_after_copying_up() {
        // base <- mid <- top; copy mid's clusters into top, then point top
        // at base: top reads the same.
        let base = tmp("rb-base.qcow2");
        let mid = tmp("rb-mid.qcow2");
        let top = tmp("rb-top.qcow2");
        let name = |p: &PathBuf| p.file_name().unwrap().to_str().unwrap().to_string();
        create(&base, 1 << 20, None).unwrap();
        create(&mid, 1 << 20, Some((&name(&base), Format::Qcow2))).unwrap();
        create(&top, 1 << 20, Some((&name(&mid), Format::Qcow2))).unwrap();
        open(&base, false)
            .unwrap()
            .write_at(&[1; 300_000], 0)
            .unwrap();
        open(&mid, false)
            .unwrap()
            .write_at(&[2; 100], 70_000)
            .unwrap();
        open(&top, false)
            .unwrap()
            .write_at(&[3; 100], 200_000)
            .unwrap();
        let before = {
            let d = open(&top, true).unwrap();
            let mut b = vec![0u8; 1 << 20];
            d.read_at(&mut b, 0).unwrap();
            b
        };
        let m = Qcow2::open(&mid, true, 0).unwrap();
        let t = Qcow2::open(&top, false, 0).unwrap();
        assert_eq!(m.allocated_clusters().unwrap(), vec![65536]);
        let mut c = vec![0u8; m.cluster_size() as usize];
        for off in m.allocated_clusters().unwrap() {
            if !t.is_allocated(off).unwrap() {
                m.read_at(&mut c, off).unwrap();
                t.write_at(&c, off).unwrap();
            }
        }
        drop(t);
        set_backing(&top, Some((&name(&base), Format::Qcow2))).unwrap();
        assert_eq!(
            info(&top).unwrap().backing_file.as_deref(),
            Some(name(&base).as_str())
        );
        let d = open(&top, true).unwrap();
        let mut after = vec![0u8; 1 << 20];
        d.read_at(&mut after, 0).unwrap();
        assert!(before == after);
        set_backing(&top, None).unwrap();
        assert!(info(&top).unwrap().backing_file.is_none());
        for p in [base, mid, top] {
            std::fs::remove_file(p).unwrap();
        }
    }

    #[test]
    fn refcount_blocks_are_added_as_the_file_grows() {
        // 16-bit refcounts in a 64 KiB block cover 2 GiB of file; filling
        // past that needs a second block. Simulate by jumping next_free.
        let p = tmp("big.qcow2");
        create(&p, 8 << 30, None).unwrap();
        let d = Qcow2::open(&p, false, 0).unwrap();
        d.inner.lock().unwrap().next_free = (2u64 << 30) - (64 << 10);
        d.write_at(&[1; 1], 0).unwrap(); // takes the last cluster block 0 covers
        d.write_at(&[2; 1], 1 << 30).unwrap(); // L2 + data: needs block 1
        let rt = d.inner.lock().unwrap().refcount_table.clone();
        assert_ne!(rt[1], 0);
        drop(d);
        let d = open(&p, true).unwrap();
        let mut b = [0u8; 1];
        d.read_at(&mut b, 1 << 30).unwrap();
        assert_eq!(b[0], 2);
        std::fs::remove_file(p).unwrap();
    }
}
