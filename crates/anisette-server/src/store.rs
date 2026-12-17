use anisette::protocol::{
    MAX_HEADER_BYTES, MAX_SERIAL_BYTES, MAX_STATE_BYTES, decode_binary, valid_header_value,
};
use base64::{display::Base64Display, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    fs::{File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
};

const MAX_RECORD: u64 = 5 * 1024 * 1024;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<'a, State, Headers> {
    version: u32,
    #[serde(borrow)]
    backend: Cow<'a, str>,
    identifier: [u8; 16],
    adi_pb: State,
    headers: Headers,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderIdentity {
    pub device_id: String,
    pub local_user_id: String,
    pub serial: String,
    pub client_info: String,
    pub user_agent: String,
}
impl HeaderIdentity {
    pub fn validate(&self) -> io::Result<()> {
        anisette::protocol::Identifier::from_uuid(&self.device_id)
            .map_err(|_| io::Error::other("invalid saved device UUID"))?;
        let local_id = self.local_user_id.as_bytes();
        if local_id.len() != 64 || !local_id.iter().all(u8::is_ascii_hexdigit) {
            return Err(io::Error::other("invalid saved local UUID header"));
        }
        for (value, max) in [
            (&self.serial, MAX_SERIAL_BYTES),
            (&self.client_info, MAX_HEADER_BYTES),
            (&self.user_agent, MAX_HEADER_BYTES),
        ] {
            if !valid_header_value(value, max) {
                return Err(io::Error::other("invalid saved identity header"));
            }
        }
        Ok(())
    }
}
pub type LoadedState = ([u8; 16], Vec<u8>, HeaderIdentity);

#[derive(Debug)]
pub struct Store {
    directory: PathBuf,
    backend: &'static str,
    _lock: File,
}
#[cfg(unix)]
fn private(metadata: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments and has no caller preconditions.
    let uid = unsafe { libc::geteuid() };
    metadata.uid() == uid && metadata.mode() & 0o077 == 0
}

impl Store {
    #[cfg(not(unix))]
    pub fn open(_: &Path, _: &'static str) -> io::Result<Self> {
        Err(io::Error::other(
            "private state storage is not implemented on this host",
        ))
    }

    #[cfg(unix)]
    pub fn open(path: &Path, backend: &'static str) -> io::Result<Self> {
        // Strip trailing slashes so POSIX lstat inspects the final path component itself.
        let path = path.components().as_path();
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let metadata = fs::symlink_metadata(path)?;
        // The private directory prevents another user replacing files between checks.
        if !metadata.is_dir() || !private(&metadata) {
            return Err(io::Error::other(
                "state directory must be owned by this user and mode 0700",
            ));
        }
        let directory = path.canonicalize()?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join("identity.lock"))?;
        Self::check_file(&lock)?;
        lock.try_lock()
            .map_err(|_| io::Error::other("state directory already in use or cannot be locked"))?;
        Ok(Self {
            directory,
            backend,
            _lock: lock,
        })
    }

    fn check_file(file: &File) -> io::Result<u64> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("state must be a regular file"));
        }
        #[cfg(unix)]
        if !private(&metadata) || metadata.nlink() != 1 {
            return Err(io::Error::other(
                "state file must be private, owned, and have one link",
            ));
        }
        Ok(metadata.len())
    }

    pub fn load(&self) -> io::Result<Option<LoadedState>> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = match options.open(self.directory.join("identity.json")) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let size = Self::check_file(&file)?;
        let mut bytes = Vec::with_capacity(size.min(MAX_RECORD) as usize + 1);
        file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD {
            return Err(io::Error::other("state too large"));
        }
        #[derive(Deserialize)]
        struct Encoded<'a>(#[serde(borrow)] Cow<'a, str>);

        let record: Record<'_, Encoded<'_>, HeaderIdentity> =
            serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid state record"))?;
        if record.version != 1 || record.backend != self.backend {
            return Err(io::Error::other("state backend/version mismatch"));
        }
        let bytes = decode_binary(&record.adi_pb.0, MAX_STATE_BYTES)
            .map_err(|_| io::Error::other("invalid state bytes"))?;
        record.headers.validate()?;
        Ok(Some((record.identifier, bytes, record.headers)))
    }

    pub fn save(
        &self,
        identifier: [u8; 16],
        bytes: &[u8],
        headers: &HeaderIdentity,
    ) -> io::Result<()> {
        if bytes.is_empty() || bytes.len() > MAX_STATE_BYTES {
            return Err(io::Error::other("invalid state size"));
        }
        headers.validate()?;
        let record = Record {
            version: 1,
            backend: self.backend.into(),
            identifier,
            // Serde streams the encoded chunks directly to the buffered file.
            adi_pb: format_args!("{}", Base64Display::new(bytes, &STANDARD)),
            headers,
        };
        let file = tempfile::NamedTempFile::new_in(&self.directory)?;
        let mut writer = io::BufWriter::new(file.as_file());
        serde_json::to_writer(&mut writer, &record)?;
        writer.into_inner()?.sync_all()?;
        file.persist(self.directory.join("identity.json"))?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{HeaderIdentity, STANDARD, Store, fs};
    use base64::Engine as _;
    use std::os::unix::fs::{PermissionsExt, symlink};
    fn headers() -> HeaderIdentity {
        HeaderIdentity {
            device_id: anisette::protocol::Identifier::from_bytes([7; 16]).uuid(),
            local_user_id: anisette::provisioning::local_user_id([7; 16]),
            serial: "0".into(),
            client_info: "<Mac> <macOS;26>".into(),
            user_agent: "akd/1.0".into(),
        }
    }

    fn saved_record() -> (tempfile::TempDir, Store, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("device");
        let store = Store::open(&directory, "macos").unwrap();
        store.save([7; 16], b"state", &headers()).unwrap();
        (root, store, directory.join("identity.json"))
    }

    #[test]
    fn restores_escaped_backend_and_base64_from_existing_records() {
        let (_root, store, path) = saved_record();
        let escaped = fs::read_to_string(&path)
            .unwrap()
            .replace("macos", r"mac\u006fs")
            .replace('=', r"\u003d");
        fs::write(path, escaped).unwrap();
        assert_eq!(
            store.load().unwrap().unwrap(),
            ([7; 16], b"state".to_vec(), headers())
        );
    }

    #[test]
    fn maximum_state_survives_a_rejected_larger_save() {
        let (_root, store, _path) = saved_record();
        let data = vec![0xfb; super::MAX_STATE_BYTES + 1];
        let largest = &data[1..];
        store.save([7; 16], largest, &headers()).unwrap();
        assert!(store.save([8; 16], &data, &headers()).is_err());
        let (id, bytes, _) = store.load().unwrap().unwrap();
        assert_eq!(id, [7; 16]);
        assert!(bytes == largest);
    }

    #[test]
    fn rejects_incomplete_records_without_modifying_state() {
        let (_root, store, path) = saved_record();
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let reject = |record: &serde_json::Value| {
            let bytes = serde_json::to_vec(record).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(store.load().is_err());
            assert_eq!(fs::read(&path).unwrap(), bytes);
        };
        record.as_object_mut().unwrap().remove("headers");
        reject(&record);
        record["headers"] = serde_json::Value::Null;
        reject(&record);
    }

    #[test]
    fn invalid_identity_is_rejected_on_load_and_save() {
        let (_root, store, path) = saved_record();
        let original = fs::read(&path).unwrap();
        let reject = |invalid: HeaderIdentity| {
            assert!(store.save([7; 16], b"replacement", &invalid).is_err());
            assert_eq!(fs::read(&path).unwrap(), original);
            let mut record: serde_json::Value = serde_json::from_slice(&original).unwrap();
            record["headers"] = serde_json::to_value(invalid).unwrap();
            fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
            assert!(store.load().is_err());
            fs::write(&path, &original).unwrap();
        };
        reject(HeaderIdentity {
            device_id: "invalid".into(),
            ..headers()
        });
        reject(HeaderIdentity {
            local_user_id: STANDARD.encode("AB".repeat(32)),
            ..headers()
        });
        reject(HeaderIdentity {
            user_agent: "bad\r\nheader".into(),
            ..headers()
        });
    }

    #[test]
    fn locked_private_atomic_state_survives_reopen_and_rejects_corruption() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("device");
        let store = Store::open(&path, "macos").unwrap();
        assert!(store.load().unwrap().is_none());
        assert!(Store::open(&path, "macos").is_err());
        store.save([7; 16], b"first", &headers()).unwrap();
        store.save([7; 16], b"second", &headers()).unwrap();
        assert_eq!(
            fs::metadata(path.join("identity.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(store.save([7; 16], b"", &headers()).is_err());
        drop(store);
        let store = Store::open(&path, "macos").unwrap();
        assert_eq!(
            store.load().unwrap().unwrap(),
            ([7; 16], b"second".to_vec(), headers())
        );
        fs::write(path.join("identity.json"), b"invalid").unwrap();
        assert!(store.load().is_err());
        fs::remove_file(path.join("identity.json")).unwrap();
        symlink(root.path().join("absent"), path.join("identity.json")).unwrap();
        assert!(store.load().is_err());
    }
    #[test]
    fn rejects_public_or_symlink_directory_and_nonprivate_state() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("device");
        let store = Store::open(&path, "macos").unwrap();
        store.save([0; 16], b"test", &headers()).unwrap();
        fs::set_permissions(
            path.join("identity.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(store.load().is_err());
        drop(store);
        let link = root.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(Store::open(&link, "macos").is_err());
        assert!(
            Store::open(
                std::path::Path::new(&format!("{}/", link.display())),
                "macos"
            )
            .is_err()
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Store::open(&path, "macos").is_err());
    }
}
