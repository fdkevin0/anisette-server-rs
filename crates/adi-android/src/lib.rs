//! Pinned Apple Music ARM64 libraries executed in a bounded Unicorn instance.
mod elf;
mod runtime;
use anisette::binary::{MAX_BINARY_BYTES, read_binary, verify_sha256};
use anisette::protocol::ClientInfo;
pub use runtime::Runtime;
use std::path::Path;

pub const FILES: [(&str, &str); 2] = [
    (
        "libstoreservicescore.so",
        "bd335e6963ba5ae2f5babca613435ad56d2660a9aee37df35f876c458d105ce4",
    ),
    (
        "libCoreADI.so",
        "9d5b557cf3faf88c34c394ab2cd7fc1a3b4acf3aed51f28cd0bc093858107c22",
    ),
];
// Apple routes provisioning by platform. Use the pinned APK's ABI, Android target and app version.
pub const CLIENT_INFO: &str =
    "<arm64-v8a><Android; 14; 34><com.apple.AuthKit/1 (com.apple.android.music/4.9.6)>";
pub const USER_AGENT: &str = "akd/1.0 CFNetwork/978.0.7 Darwin/18.7.0";
pub const PROFILE: ClientInfo<'static> = ClientInfo {
    client_info: CLIENT_INFO,
    user_agent: USER_AGENT,
};

anisette::guest_error!(Error::Invalid);
#[derive(Debug)]
pub struct Libraries {
    images: [elf::Image; 2],
}
impl Libraries {
    /// Loads and verifies the two pinned Android libraries from a directory.
    ///
    /// # Errors
    /// Returns an error if either library cannot be read, is not regular, exceeds the limit, fails hash verification, or has an unsupported ELF layout or relocation.
    pub fn open(directory: &Path) -> Result<Self, Error> {
        let load = |(name, hash), base, stubs| {
            let bytes =
                read_binary(&directory.join(name))?.ok_or("library must be regular file")?;
            Self::verify(&bytes, hash)?;
            elf::Image::parse(&bytes, base, stubs)
        };
        let images = [
            load(FILES[0], 0x00100000, 0xa0000000)?,
            load(FILES[1], 0x10100000, 0xa1000000)?,
        ];
        Ok(Self { images })
    }
    fn verify(bytes: &[u8], expected: &str) -> Result<(), Error> {
        if bytes.len() as u64 > MAX_BINARY_BYTES {
            return Err("library too large".into());
        }
        if !verify_sha256(bytes, expected) {
            return Err("unrecognized Android library hash".into());
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::{FILES, Libraries};
    #[test]
    fn rejects_unknown_build_before_parsing() {
        assert!(Libraries::verify(&[0; 32], FILES[0].1).is_err());
    }
}
