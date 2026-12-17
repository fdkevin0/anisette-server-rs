use crate::{BINARY_SHA256, Binary, Error, Runtime, filesystem::FileSystem};
use anisette::{guest::files, protocol::StateSnapshot};
use std::collections::BTreeMap;

const PROVIDER: &str = "macos-adid";
const ROOT: &str = "/var/db/fpsd/adi/";

fn filesystem(files: BTreeMap<String, String>) -> Result<FileSystem, Error> {
    let valid_path = |p: &str| FileSystem::valid_path(p) && p.starts_with(ROOT);
    files::restore(files, valid_path, |fs: &mut FileSystem, path, bytes| {
        let fd = fs.open(path, 0x202).map_err(|_| "invalid state file")?;
        fs.write(fd, bytes)
            .map_err(|_| "state file exceeds limit")?;
        fs.close(fd).map_err(|_| "state close failed".into())
    })
}

impl Runtime {
    /// Exports the device state for later restoration.
    ///
    /// # Errors
    /// Returns an error if the runtime is poisoned, serialization fails, or the snapshot exceeds the state limit.
    pub fn export_state(&self, identifier: [u8; 16]) -> Result<Vec<u8>, Error> {
        self.cpu.get_data().ensure_usable()?;
        let data = &self.cpu.get_data().os;
        let files = files::snapshot(&data.fs.files, ROOT);
        StateSnapshot::encode(PROVIDER, BINARY_SHA256, identifier, data.host_uuid, files)
            .map_err(Error::Execution)
    }
    /// Restores a device from a backend-specific state snapshot.
    ///
    /// # Errors
    /// Returns an error for invalid state size, identity, version, binary hash, or files, or if backend initialization fails.
    pub fn restore(binary: &Binary, identifier: [u8; 16], bytes: &[u8]) -> Result<Self, Error> {
        let state = StateSnapshot::decode(bytes, PROVIDER, BINARY_SHA256, identifier)?;
        let fs = filesystem(state.files)?;
        let mut runtime = Self::new(binary)?;
        runtime.cpu.get_data_mut().os.host_uuid = state.host_uuid;
        runtime.cpu.get_data_mut().os.fs = fs;
        runtime.boot()?;
        Ok(runtime)
    }
}
#[cfg(test)]
mod tests {
    use super::{BINARY_SHA256, BTreeMap, PROVIDER, StateSnapshot, filesystem};
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    #[test]
    fn rejects_wrong_identity_backend_version_and_paths() {
        let bytes =
            StateSnapshot::encode(PROVIDER, BINARY_SHA256, [1; 16], [2; 16], BTreeMap::new())
                .unwrap();
        assert!(StateSnapshot::decode(&bytes, PROVIDER, BINARY_SHA256, [0; 16]).is_err());
        assert!(StateSnapshot::decode(&bytes, "android", BINARY_SHA256, [1; 16]).is_err());
        let mut state: StateSnapshot = serde_json::from_slice(&bytes).unwrap();
        state.version = 2;
        assert!(
            StateSnapshot::decode(
                &serde_json::to_vec(&state).unwrap(),
                PROVIDER,
                BINARY_SHA256,
                [1; 16],
            )
            .is_err()
        );
        let reject_path = |path: &str| {
            let files = BTreeMap::from([(path.into(), "AA==".into())]);
            assert!(matches!(
                filesystem(files),
                Err(super::Error::Execution("invalid state path"))
            ));
        };
        reject_path("/etc/passwd");
        reject_path("/var/db/fpsd/adi/../x");
        reject_path("/var/db/fpsd/adi//x");
    }
    #[test]
    fn opaque_bytes_roundtrip_and_file_limits() {
        let mut files = BTreeMap::from([(
            "/var/db/fpsd/adi/test".into(),
            STANDARD.encode([0, 255, 0, 128]),
        )]);
        let encoded =
            StateSnapshot::encode(PROVIDER, BINARY_SHA256, [1; 16], [2; 16], files.clone())
                .unwrap();
        let parsed = StateSnapshot::decode(&encoded, PROVIDER, BINARY_SHA256, [1; 16]).unwrap();
        let restored = filesystem(parsed.files).unwrap();
        assert_eq!(restored.files["/var/db/fpsd/adi/test"], [0, 255, 0, 128]);
        // The virtual setup marker outside the ADI directory must stay out of the snapshot.
        assert_eq!(super::files::snapshot(&restored.files, super::ROOT), files);
        files.insert(
            "/var/db/fpsd/adi/large".into(),
            STANDARD.encode(vec![0; 1024 * 1024 + 1]),
        );
        assert!(filesystem(files).is_err());
    }
}
