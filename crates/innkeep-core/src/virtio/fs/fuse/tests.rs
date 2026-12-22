// SPDX-License-Identifier: GPL-2.0-or-later
use super::*;

struct T {
    s: Server,
    dir: PathBuf,
    unique: u64,
}

impl T {
    fn new(name: &str, read_only: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("innkeep-fuse-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("share")).unwrap();
        let mut t = Self {
            s: Server::new(&dir.join("share"), read_only).unwrap(),
            dir,
            unique: 0,
        };
        let mut init = Vec::new();
        for v in [7u32, 31, 1 << 17, 0xFFFF_FFFF] {
            init.extend_from_slice(&v.to_le_bytes());
        }
        let r = t.call(INIT, 0, &init).unwrap();
        assert_eq!(r.len(), 64);
        assert_eq!(u32::from_le_bytes(r[20..24].try_into().unwrap()), MAX_WRITE);
        t
    }

    fn share(&self) -> PathBuf {
        self.dir.join("share")
    }

    /// Sends a request; Ok(payload) or Err(errno).
    fn call(&mut self, op: u32, node: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        self.unique += 1;
        let mut req = Vec::new();
        req.extend_from_slice(&(40 + body.len() as u32).to_le_bytes());
        req.extend_from_slice(&op.to_le_bytes());
        req.extend_from_slice(&self.unique.to_le_bytes());
        req.extend_from_slice(&node.to_le_bytes());
        req.extend_from_slice(&[0u8; 16]);
        req.extend_from_slice(body);
        let out = self.s.handle(&req);
        assert_eq!(
            u32::from_le_bytes(out[0..4].try_into().unwrap()) as usize,
            out.len()
        );
        assert_eq!(
            u64::from_le_bytes(out[8..16].try_into().unwrap()),
            self.unique
        );
        let err = i32::from_le_bytes(out[4..8].try_into().unwrap());
        if err == 0 {
            Ok(out[16..].to_vec())
        } else {
            Err(-err)
        }
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<(u64, Vec<u8>), i32> {
        let r = self.call(LOOKUP, parent, &cstr(name))?;
        Ok((
            u64::from_le_bytes(r[0..8].try_into().unwrap()),
            r[40..].to_vec(),
        ))
    }

    fn create(&mut self, parent: u64, name: &str) -> Result<(u64, u64), i32> {
        let mut b = Vec::new();
        for v in [O_RDWR | O_CREAT, 0o644, 0o022, 0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b.extend(cstr(name));
        let r = self.call(CREATE, parent, &b)?;
        Ok((
            u64::from_le_bytes(r[0..8].try_into().unwrap()),
            u64::from_le_bytes(r[128..136].try_into().unwrap()),
        ))
    }

    fn write(&mut self, node: u64, fh: u64, off: u64, data: &[u8]) -> Result<u32, i32> {
        let mut b = Vec::new();
        b.extend_from_slice(&fh.to_le_bytes());
        b.extend_from_slice(&off.to_le_bytes());
        b.extend_from_slice(&(data.len() as u32).to_le_bytes());
        b.extend_from_slice(&[0u8; 20]);
        b.extend_from_slice(data);
        let r = self.call(WRITE, node, &b)?;
        Ok(u32::from_le_bytes(r[0..4].try_into().unwrap()))
    }

    fn open(&mut self, node: u64, flags: u32) -> Result<u64, i32> {
        let mut b = flags.to_le_bytes().to_vec();
        b.extend_from_slice(&0u32.to_le_bytes());
        let r = self.call(OPEN, node, &b)?;
        Ok(u64::from_le_bytes(r[0..8].try_into().unwrap()))
    }

    fn read(&mut self, node: u64, fh: u64, off: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut b = Vec::new();
        b.extend_from_slice(&fh.to_le_bytes());
        b.extend_from_slice(&off.to_le_bytes());
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&[0u8; 20]);
        self.call(READ, node, &b)
    }

    fn readdir(&mut self, node: u64) -> Vec<String> {
        let mut b = 0u32.to_le_bytes().to_vec();
        b.extend_from_slice(&0u32.to_le_bytes());
        let r = self.call(OPENDIR, node, &b).unwrap();
        let fh = u64::from_le_bytes(r[0..8].try_into().unwrap());
        let mut names = Vec::new();
        let mut off = 0u64;
        loop {
            let mut b = Vec::new();
            b.extend_from_slice(&fh.to_le_bytes());
            b.extend_from_slice(&off.to_le_bytes());
            b.extend_from_slice(&80u32.to_le_bytes()); // small: forces several calls
            b.extend_from_slice(&[0u8; 20]);
            let r = self.call(READDIR, node, &b).unwrap();
            if r.is_empty() {
                break;
            }
            let mut at = 0;
            while at < r.len() {
                off = u64::from_le_bytes(r[at + 8..at + 16].try_into().unwrap());
                let n = u32::from_le_bytes(r[at + 16..at + 20].try_into().unwrap()) as usize;
                names.push(String::from_utf8(r[at + 24..at + 24 + n].to_vec()).unwrap());
                at += (24 + n).div_ceil(8) * 8;
            }
        }
        self.call(
            RELEASEDIR,
            node,
            &[fh.to_le_bytes().to_vec(), vec![0; 16]].concat(),
        )
        .unwrap();
        names.sort();
        names
    }
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn cstr(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

fn mode_of(attr: &[u8]) -> u32 {
    u32::from_le_bytes(attr[60..64].try_into().unwrap())
}

fn size_of(attr: &[u8]) -> u64 {
    u64::from_le_bytes(attr[8..16].try_into().unwrap())
}

#[test]
fn create_write_read_list_rename_delete() {
    let mut t = T::new("basic", false);
    std::fs::write(t.share().join("hello.txt"), b"from the host").unwrap();
    let (node, attr) = t.lookup(ROOT, "hello.txt").unwrap();
    assert_eq!(mode_of(&attr) & S_IFMT, S_IFREG);
    assert_eq!(size_of(&attr), 13);
    let fh = t.open(node, 0).unwrap();
    assert_eq!(t.read(node, fh, 5, 100).unwrap(), b"the host");

    let (f, fh) = t.create(ROOT, "new.bin").unwrap();
    let big = vec![0x5A; 200_000];
    assert_eq!(t.write(f, fh, 0, &big[..100_000]).unwrap(), 100_000);
    assert_eq!(t.write(f, fh, 100_000, &big[100_000..]).unwrap(), 100_000);
    assert_eq!(std::fs::read(t.share().join("new.bin")).unwrap(), big);

    let mut mk = 0o755u32.to_le_bytes().to_vec();
    mk.extend_from_slice(&0u32.to_le_bytes());
    mk.extend(cstr("sub"));
    let r = t.call(MKDIR, ROOT, &mk).unwrap();
    let sub = u64::from_le_bytes(r[0..8].try_into().unwrap());
    assert_eq!(mode_of(&r[40..]) & S_IFMT, S_IFDIR);
    assert_eq!(t.readdir(ROOT), [".", "..", "hello.txt", "new.bin", "sub"]);

    // Rename into the subfolder; the node follows.
    let mut rn = sub.to_le_bytes().to_vec();
    rn.extend(cstr("new.bin"));
    rn.extend(cstr("moved.bin"));
    t.call(RENAME, ROOT, &rn).unwrap();
    assert!(t.share().join("sub/moved.bin").is_file());
    let mut ga = vec![0u8; 16];
    ga[0] = 0;
    let r = t.call(GETATTR, f, &ga).unwrap();
    assert_eq!(size_of(&r[16..]), 200_000);
    // Renaming the folder moves nodes inside it too. (Close the file
    // first: Windows won't rename a folder holding an open file.)
    t.call(
        RELEASE,
        f,
        &[fh.to_le_bytes().to_vec(), vec![0; 16]].concat(),
    )
    .unwrap();
    let mut rn = ROOT.to_le_bytes().to_vec();
    rn.extend(cstr("sub"));
    rn.extend(cstr("sub2"));
    t.call(RENAME, ROOT, &rn).unwrap();
    assert!(t.call(GETATTR, f, &ga).is_ok());
    assert_eq!(t.lookup(sub, "moved.bin").unwrap().0, f);

    t.call(UNLINK, sub, &cstr("moved.bin")).unwrap();
    assert_eq!(t.call(GETATTR, f, &ga), Err(ENOENT));
    t.call(RMDIR, ROOT, &cstr("sub2")).unwrap();
    assert_eq!(t.lookup(ROOT, "sub2").unwrap_err(), ENOENT);

    // Truncate through SETATTR.
    let mut sa = vec![0u8; 88];
    sa[0..4].copy_from_slice(&FATTR_SIZE.to_le_bytes());
    sa[16..24].copy_from_slice(&4u64.to_le_bytes());
    let r = t.call(SETATTR, node, &sa).unwrap();
    assert_eq!(size_of(&r[16..]), 4);
    assert_eq!(std::fs::read(t.share().join("hello.txt")).unwrap(), b"from");

    let st = t.call(STATFS, ROOT, &[]).unwrap();
    assert_eq!(st.len(), 80);
    // FORGET gets no reply.
    let mut req = vec![0u8; 48];
    req[0..4].copy_from_slice(&48u32.to_le_bytes());
    req[4..8].copy_from_slice(&FORGET.to_le_bytes());
    req[16..24].copy_from_slice(&node.to_le_bytes());
    req[40..48].copy_from_slice(&1u64.to_le_bytes());
    assert!(t.s.handle(&req).is_empty());
}

#[test]
fn bad_names_are_refused() {
    let mut t = T::new("names", false);
    assert_eq!(t.lookup(ROOT, "..").unwrap_err(), EINVAL);
    assert_eq!(t.lookup(ROOT, "a/b").unwrap_err(), EINVAL);
    assert_eq!(t.lookup(ROOT, "").unwrap_err(), EINVAL);
    assert_eq!(t.call(99, ROOT, &[]), Err(ENOSYS));
}

#[test]
fn read_only_shares_refuse_changes() {
    let mut t = T::new("ro", true);
    std::fs::write(t.share().join("f"), b"x").unwrap();
    assert_eq!(t.create(ROOT, "new").unwrap_err(), EROFS);
    let (node, _) = t.lookup(ROOT, "f").unwrap();
    assert_eq!(t.open(node, O_RDWR).unwrap_err(), EROFS);
    assert!(t.open(node, 0).is_ok());
    assert_eq!(t.call(UNLINK, ROOT, &cstr("f")), Err(EROFS));
}

#[cfg(unix)]
#[test]
fn symlinks_do_not_lead_out_of_the_share() {
    let mut t = T::new("links", false);
    std::fs::write(t.dir.join("secret"), b"host only").unwrap();
    // A symlink the guest makes is stored as is, and reads back as a link.
    let mut b = cstr("link");
    b.extend(cstr(t.dir.join("secret").to_str().unwrap()));
    let r = t.call(SYMLINK, ROOT, &b).unwrap();
    let link = u64::from_le_bytes(r[0..8].try_into().unwrap());
    assert_eq!(mode_of(&r[40..]) & S_IFMT, S_IFLNK);
    // Opening it doesn't follow it to the host file.
    assert!(t.open(link, 0).is_err());
    // A folder swapped for a symlink to outside: lookups below it fail.
    std::fs::create_dir(t.share().join("d")).unwrap();
    let (d, _) = t.lookup(ROOT, "d").unwrap();
    std::fs::remove_dir(t.share().join("d")).unwrap();
    std::os::unix::fs::symlink(&t.dir, t.share().join("d")).unwrap();
    assert_eq!(t.lookup(d, "secret").unwrap_err(), EACCES);
    // Device nodes can't be made.
    let mut mk = Vec::new();
    for v in [0o020644u32, 0, 0, 0] {
        mk.extend_from_slice(&v.to_le_bytes());
    }
    mk.extend(cstr("dev"));
    assert_eq!(t.call(MKNOD, ROOT, &mk), Err(EPERM));
}
