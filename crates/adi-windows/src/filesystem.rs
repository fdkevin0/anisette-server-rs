use crate::Error;
use anisette::guest::files;
use std::collections::BTreeMap;
pub(crate) const ROOT: &str = "c:\\programdata\\apple computer\\itunes\\adi\\";
pub(crate) const MAX_FILE: usize = 1024 * 1024;
const READ: u32 = 1;
const WRITE: u32 = 2;
#[derive(Default)]
pub(crate) struct FileSystem {
    pub files: BTreeMap<String, Vec<u8>>,
    handles: BTreeMap<u64, Handle>,
}
struct Handle {
    path: String,
    offset: usize,
    access: u32,
    share: u32,
}
pub(crate) fn valid_path(path: &str) -> bool {
    path.strip_prefix(ROOT).is_some_and(|name| {
        name.len() <= 100
            && name.ends_with(".pb")
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
            && !name.contains("..")
    })
}
impl FileSystem {
    pub fn open(
        &mut self,
        path: String,
        access: u32,
        share: u32,
        creation: u32,
    ) -> Result<(u64, u32), u32> {
        if !valid_path(&path)
            || access & !0xc0000080 != 0
            || share & !7 != 0
            || !(1..=5).contains(&creation)
        {
            return Err(87);
        }
        let id = (0x9000..0x9040)
            .find(|id| !self.handles.contains_key(id))
            .ok_or(4u32)?;
        // GENERIC_READ/WRITE use bits 31/30, FILE_SHARE_READ/WRITE use bits 0/1.
        let access = (access & 0xc000_0000).reverse_bits();
        let exists = self.files.contains_key(&path);
        let status = match (creation, exists) {
            (1, true) => return Err(80),
            (3 | 5, false) => return Err(2),
            (5, _) if access & WRITE == 0 => return Err(5),
            (2 | 4, true) => 183,
            _ => 0,
        };
        for h in self.handles.values().filter(|h| h.path == path) {
            if access & !h.share != 0 || h.access & !share != 0 {
                return Err(32);
            }
        }
        if !exists && self.files.len() >= 32 {
            return Err(112);
        }
        if matches!(creation, 2 | 5) || !exists {
            self.files.insert(path.clone(), vec![]);
        }
        let handle = Handle {
            path,
            offset: 0,
            access,
            share,
        };
        self.handles.insert(id, handle);
        Ok((id, status))
    }
    pub fn close(&mut self, id: u64) -> bool {
        self.handles.remove(&id).is_some()
    }
    pub fn contains(&self, id: u64) -> bool {
        self.handles.contains_key(&id)
    }
    pub fn info(&self, id: u64) -> Result<(u32, u64), Error> {
        use sha2::{Digest, Sha256};
        let h = self.handles.get(&id).ok_or("invalid file handle")?;
        let digest = Sha256::digest(h.path.as_bytes());
        let bytes: [u8; 8] = digest[..8].try_into().expect("SHA-256 has 32 bytes");
        Ok((self.files[&h.path].len() as u32, u64::from_le_bytes(bytes)))
    }
    pub fn read(&mut self, id: u64, count: usize) -> Result<Vec<u8>, Error> {
        if count > MAX_FILE {
            return Err("file read exceeds limit".into());
        }
        let h = self.handles.get_mut(&id).ok_or("invalid file handle")?;
        if h.access & READ == 0 {
            return Err("file not readable".into());
        }
        let file = &self.files[&h.path];
        // Reading beyond EOF must not undo a seek.
        if h.offset > file.len() {
            return Ok(Vec::new());
        }
        Ok(files::read(file, &mut h.offset, count))
    }
    fn write_at_cursor(&mut self, id: u64, bytes: &[u8]) -> Result<(&mut Vec<u8>, usize), Error> {
        let h = self.handles.get_mut(&id).ok_or("invalid file handle")?;
        if h.access & WRITE == 0 {
            return Err("file not writable".into());
        }
        if h.offset.saturating_add(bytes.len()) > MAX_FILE {
            return Err("file too large".into());
        }
        let total: usize = self.files.values().map(Vec::len).sum();
        let file = self.files.get_mut(&h.path).ok_or("invalid file handle")?;
        let quota = "file aggregate limit";
        let limit = file.len() + (4 * MAX_FILE).checked_sub(total).ok_or(quota)?;
        files::write(file, &mut h.offset, bytes, limit).ok_or(quota)?;
        Ok((file, h.offset))
    }
    pub fn write(&mut self, id: u64, bytes: &[u8]) -> Result<(), Error> {
        self.write_at_cursor(id, bytes).map(|_| ())
    }
    pub fn truncate(&mut self, id: u64) -> Result<(), Error> {
        let (file, end) = self.write_at_cursor(id, &[])?;
        file.truncate(end);
        Ok(())
    }
    pub fn seek(&mut self, id: u64, distance: i64, origin: u32) -> Result<usize, Error> {
        let h = self.handles.get_mut(&id).ok_or("invalid file handle")?;
        let base = match origin {
            0 => 0,
            1 => h.offset,
            2 => self.files[&h.path].len(),
            _ => return Err("invalid seek origin".into()),
        };
        h.offset = (base as i64)
            .checked_add(distance)
            .filter(|n| *n >= 0 && *n <= MAX_FILE as i64)
            .ok_or("invalid seek offset")? as usize;
        Ok(h.offset)
    }
    pub fn delete(&mut self, path: &str) -> Result<(), u32> {
        if !valid_path(path) {
            return Err(87);
        }
        if self.handles.values().any(|h| h.path == path) {
            return Err(32);
        }
        self.files.remove(path).map(|_| ()).ok_or(2)
    }
}
#[cfg(test)]
mod tests {
    use super::{FileSystem, MAX_FILE, ROOT};
    #[test]
    fn eof_read_preserves_a_seek_beyond_the_file() {
        let mut fs = FileSystem::default();
        let (id, _) = fs
            .open(format!("{ROOT}seek.pb"), 0xc000_0000, 0, 2)
            .unwrap();
        fs.seek(id, 3, 0).unwrap();
        assert!(fs.read(id, 1).unwrap().is_empty());
        fs.write(id, b"x").unwrap();
        fs.seek(id, 0, 0).unwrap();
        assert_eq!(fs.read(id, 8).unwrap(), b"\0\0\0x");
    }
    #[test]
    fn full_volume_allows_overwrite_and_rejects_growth_without_advancing() {
        let mut fs = FileSystem::default();
        let mut create = |name| {
            fs.open(format!("{ROOT}{name}.pb"), 0xc000_0000, 0, 2)
                .unwrap()
                .0
        };
        let first = create(1);
        let second = create(2);
        let third = create(3);
        let fourth = create(4);
        let extra = create(5);
        let block = vec![0; MAX_FILE];
        fs.write(first, &block).unwrap();
        fs.write(second, &block).unwrap();
        fs.write(third, &block).unwrap();
        fs.write(fourth, &block).unwrap();
        fs.seek(first, 0, 0).unwrap();
        fs.write(first, b"ok").unwrap();
        assert!(matches!(
            fs.write(extra, b"x"),
            Err(crate::Error::Invalid("file aggregate limit"))
        ));
        assert_eq!(fs.seek(extra, 0, 1).unwrap(), 0);
        assert_eq!(fs.info(extra).unwrap().0, 0);
        fs.truncate(first).unwrap();
        fs.write(extra, b"x").unwrap();
    }
    #[test]
    fn sharing_is_symmetric_and_truncation_can_extend() {
        let mut fs = FileSystem::default();
        let path = format!("{ROOT}share.pb");
        let (writer, created) = fs.open(path.clone(), 0x40000000, 1, 2).unwrap();
        assert_eq!(created, 0);
        assert_eq!(fs.open(path.clone(), 0x80000000, 1, 3), Err(32));
        let (reader, status) = fs.open(path, 0x80000000, 2, 3).unwrap();
        assert_eq!(status, 0);
        assert!(fs.truncate(reader).is_err());
        fs.write(writer, b"ab").unwrap();
        fs.seek(writer, 1, 0).unwrap();
        fs.truncate(writer).unwrap();
        fs.seek(writer, 3, 0).unwrap();
        fs.truncate(writer).unwrap();
        assert_eq!(fs.read(reader, 5).unwrap(), b"a\0\0");
    }
    #[test]
    fn private_paths_handles_offsets_sharing_and_limits() {
        let mut fs = FileSystem::default();
        let path = format!("{ROOT}adi-test.pb");
        assert!(
            fs.open(format!("{ROOT}..\\test.pb"), 0xc0000000, 3, 2)
                .is_err()
        );
        assert_eq!(fs.open(path.clone(), 0x80000000, 3, 3), Err(2));
        let (h, _) = fs.open(path.clone(), 0xc0000000, 0, 2).unwrap();
        assert_eq!(fs.open(path.clone(), 0x80000000, 3, 3), Err(32));
        fs.write(h, b"test").unwrap();
        fs.seek(h, -2, 1).unwrap();
        fs.write(h, b"!").unwrap();
        fs.seek(h, 0, 0).unwrap();
        assert_eq!(fs.read(h, 100).unwrap(), b"te!t");
        assert!(fs.seek(h, -5, 0).is_err());
        assert!(fs.write(h, &vec![0; MAX_FILE + 1]).is_err());
        assert_eq!(fs.delete(&path), Err(32));
        assert!(fs.close(h));
        assert!(!fs.close(h));
        assert!(fs.read(h, 1).is_err());
        let (reopened, status) = fs.open(path.clone(), 0x80000000, 0, 4).unwrap();
        assert_eq!(status, 183);
        assert_eq!(fs.read(reopened, 4).unwrap(), b"te!t");
        assert!(fs.close(reopened));
        fs.delete(&path).unwrap();
    }
}
