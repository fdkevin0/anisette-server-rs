// SPDX-License-Identifier: GPL-2.0-only
// macOS stat layout and virtual FS behavior adapted from os-findmy-e stubs.py.
use anisette::guest::files;
use std::collections::{BTreeMap, BTreeSet};
const MAX_FILES: usize = 64;
pub(crate) const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_BYTES: usize = 4 * 1024 * 1024;
struct Descriptor {
    path: String,
    offset: usize,
    flags: u64,
}
pub(crate) struct FileSystem {
    pub files: BTreeMap<String, Vec<u8>>,
    pub dirs: BTreeSet<String>,
    descriptors: BTreeMap<u64, Descriptor>,
    next_fd: u64,
}
impl Default for FileSystem {
    fn default() -> Self {
        Self {
            files: BTreeMap::from([("/var/db/.AppleSetupUser".into(), vec![])]),
            dirs: [
                "/",
                "/Users",
                "/Users/Shared",
                "/var",
                "/var/db",
                "/var/db/fpsd",
                "/var/db/fpsd/adi",
            ]
            .map(String::from)
            .into(),
            descriptors: BTreeMap::new(),
            next_fd: 3,
        }
    }
}
impl FileSystem {
    pub fn valid_path(path: &str) -> bool {
        path.len() <= 4096
            && !path.contains('\0')
            && path.strip_prefix('/').is_some_and(|rest| {
                rest.is_empty() || rest.split('/').all(|s| !matches!(s, "" | "." | ".."))
            })
    }
    pub fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.dirs.contains(path)
    }
    fn check_create(&self, path: &str, count: usize) -> Result<(), i32> {
        if count >= MAX_FILES {
            return Err(28);
        }
        let (parent, _) = path.rsplit_once('/').ok_or(22)?;
        let parent = if parent.is_empty() { "/" } else { parent };
        self.dirs.contains(parent).then_some(()).ok_or(2)
    }
    pub fn open(&mut self, path: String, flags: u64) -> Result<u64, i32> {
        if !Self::valid_path(&path) {
            return Err(22);
        }
        if self.descriptors.len() >= MAX_FILES {
            return Err(24);
        }
        if self.dirs.contains(&path) {
            return Err(21);
        }
        if flags & 0x400 != 0 && flags & 3 == 0 {
            return Err(9);
        }
        if !self.files.contains_key(&path) {
            if flags & 0x200 == 0 {
                return Err(2);
            }
            self.check_create(&path, self.files.len())?;
            self.files.insert(path.clone(), vec![]);
        }
        if flags & 0x400 != 0 {
            self.files.get_mut(&path).ok_or(2)?.clear();
        }
        let fd = self.next_fd;
        self.next_fd = self.next_fd.checked_add(1).ok_or(24)?;
        let descriptor = Descriptor {
            path,
            offset: 0,
            flags,
        };
        self.descriptors.insert(fd, descriptor);
        Ok(fd)
    }
    pub fn close(&mut self, fd: u64) -> Result<(), i32> {
        self.descriptors.remove(&fd).map(|_| ()).ok_or(9)
    }
    pub fn read(&mut self, fd: u64, n: usize) -> Result<Vec<u8>, i32> {
        let d = self.descriptors.get_mut(&fd).ok_or(9)?;
        if d.flags & 3 == 1 {
            return Err(9);
        }
        let data = self.files.get(&d.path).ok_or(2)?;
        Ok(files::read(data, &mut d.offset, n))
    }
    fn writable(&mut self, fd: u64) -> Result<(&mut Descriptor, &mut Vec<u8>, usize), i32> {
        let d = self.descriptors.get_mut(&fd).ok_or(9)?;
        if d.flags & 3 == 0 {
            return Err(9);
        }
        let total: usize = self.files.values().map(Vec::len).sum();
        let file = self.files.get_mut(&d.path).ok_or(2)?;
        let available = MAX_BYTES.checked_sub(total - file.len()).ok_or(28)?;
        Ok((d, file, available.min(MAX_FILE_BYTES)))
    }
    pub fn write(&mut self, fd: u64, bytes: &[u8]) -> Result<usize, i32> {
        let (d, file, limit) = self.writable(fd)?;
        files::write(file, &mut d.offset, bytes, limit).ok_or(28)
    }
    pub fn truncate(&mut self, fd: u64, size: usize) -> Result<(), i32> {
        let (_, file, limit) = self.writable(fd)?;
        if size > limit {
            return Err(28);
        }
        file.resize(size, 0);
        Ok(())
    }
    pub fn mkdir(&mut self, path: String) -> Result<(), i32> {
        if !Self::valid_path(&path) {
            return Err(22);
        }
        if self.exists(&path) {
            return Err(17);
        }
        self.check_create(&path, self.dirs.len())?;
        self.dirs.insert(path);
        Ok(())
    }
    pub fn unlink(&mut self, path: &str) -> Result<(), i32> {
        if self.descriptors.values().any(|d| d.path == path) {
            return Err(16);
        }
        self.files.remove(path).map(|_| ()).ok_or(2)
    }
    pub fn stat_fd(&self, fd: u64) -> Result<[u8; 144], i32> {
        self.stat(&self.descriptors.get(&fd).ok_or(9)?.path)
    }
    pub fn stat(&self, path: &str) -> Result<[u8; 144], i32> {
        if !Self::valid_path(path) {
            return Err(22);
        }
        let dir = self.dirs.contains(path);
        let size = if dir {
            0
        } else {
            self.files.get(path).ok_or(2)?.len()
        };
        let inode = 0x10000 + u64::from(crc32fast::hash(path.as_bytes()) & 0xfffff);
        let mut raw = [0u8; 144];
        raw[..4].copy_from_slice(&0x1000003u32.to_le_bytes());
        raw[4..6]
            .copy_from_slice(&((if dir { 0o040000u16 } else { 0o100000 }) | 0o755).to_le_bytes());
        raw[6..8].copy_from_slice(&(if dir { 2u16 } else { 1 }).to_le_bytes());
        raw[8..16].copy_from_slice(&inode.to_le_bytes());
        raw[16..20].copy_from_slice(&501u32.to_le_bytes());
        raw[20..24].copy_from_slice(&20u32.to_le_bytes());
        raw[96..104].copy_from_slice(&(size as u64).to_le_bytes());
        raw[104..112].copy_from_slice(&(size.div_ceil(512) as u64).to_le_bytes());
        raw[112..116].copy_from_slice(&4096u32.to_le_bytes());
        Ok(raw)
    }
}
#[cfg(test)]
mod tests {
    use super::{FileSystem, MAX_BYTES};
    #[test]
    fn file_lifecycle_permissions_and_limits() {
        let mut fs = FileSystem::default();
        let path = "/var/db/fpsd/adi/test".to_owned();
        assert_eq!(fs.open(path.clone(), 0), Err(2));
        let fd = fs.open(path.clone(), 0x202).unwrap();
        fs.write(fd, b"abc").unwrap();
        fs.truncate(fd, 6).unwrap();
        fs.close(fd).unwrap();
        let fd = fs.open(path.clone(), 0).unwrap();
        assert_eq!(fs.read(fd, 100).unwrap(), b"abc\0\0\0");
        assert_eq!(fs.write(fd, b"x"), Err(9));
        assert_eq!(fs.truncate(fd, 0), Err(9));
        fs.close(fd).unwrap();
        assert_eq!(fs.close(fd), Err(9));
        let fd = fs.open(path.clone(), 2).unwrap();
        assert_eq!(fs.truncate(fd, MAX_BYTES), Err(28));
        fs.close(fd).unwrap();
        fs.unlink(&path).unwrap();
        assert!(!fs.exists(&path));
    }
    #[test]
    fn mutation_preserves_offsets_and_parent_checks() {
        let mut fs = FileSystem::default();
        let path = "/cache/state";
        assert_eq!(fs.open(path.into(), 0x202), Err(2));
        assert_eq!(fs.mkdir("/cache/sub".into()), Err(2));
        fs.mkdir("/cache".into()).unwrap();
        let fd = fs.open(path.into(), 0x202).unwrap();
        fs.write(fd, b"abc").unwrap();
        fs.truncate(fd, 1).unwrap();
        fs.write(fd, b"z").unwrap();
        assert_eq!(fs.files[path], b"a\0\0z");
        let second = fs.open(path.into(), 2).unwrap();
        fs.write(second, b"b").unwrap();
        assert_eq!(fs.files[path], b"b\0\0z");
        fs.truncate(second, 1).unwrap();
        assert!(fs.read(fd, 1).unwrap().is_empty());
        fs.write(fd, b"c").unwrap();
        assert_eq!(fs.files[path], b"bc");
    }
    #[test]
    fn stat_uses_the_guest_inode_for_files_and_directories() {
        let mut fs = FileSystem::default();
        assert_eq!(fs.open("/var/db/fpsd/adi/phantom".into(), 0x600), Err(9));
        assert!(!fs.exists("/var/db/fpsd/adi/phantom"));
        assert_eq!(
            fs.stat("/var/db/.AppleSetupUser").unwrap()[8..16],
            0xd4bc5u64.to_le_bytes()
        );
        assert_eq!(
            fs.stat("/var/db/fpsd/adi").unwrap()[8..16],
            0x47805u64.to_le_bytes()
        );
    }
    #[test]
    fn paths_never_escape_or_alias() {
        for p in ["../a", "/var/../a", "/var//a", "/var/./a", "/a\0b"] {
            assert!(!FileSystem::valid_path(p));
        }
        let fs = FileSystem::default();
        assert!(fs.stat("/var/db/.AppleSetupUser").is_ok());
        assert_ne!(
            fs.stat("/var").unwrap()[8..16],
            fs.stat("/var/db").unwrap()[8..16]
        );
    }
}
