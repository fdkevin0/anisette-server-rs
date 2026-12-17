//! Pinned Windows `CoreADI` x64 PE execution on Unicorn.
mod filesystem;
mod pe;
mod runtime;
use anisette::binary::{MAX_BINARY_BYTES, read_binary, verify_sha256};
use anisette::protocol::ClientInfo;
pub use runtime::Runtime;
use std::path::Path;

pub const BINARY_SHA256: &str = "1a75abd4891fab507a6fae3ab112f42a43da0c45b9e0fec7cbef45b946c7dcae";
pub const CLIENT_INFO: &str =
    "<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.iTunes/12.12.4.1)>";
pub const USER_AGENT: &str = "akd/1.0 CFNetwork/808.1.4";
pub const PROFILE: ClientInfo<'static> = ClientInfo {
    client_info: CLIENT_INFO,
    user_agent: USER_AGENT,
};
anisette::guest_error!(Error::Invalid);
#[derive(Debug)]
pub struct Binary {
    image: pe::Image,
}
impl Binary {
    /// Loads and verifies the pinned Windows ADI binary.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read, is not regular, exceeds the limit, fails hash verification, or has an unsupported PE image.
    pub fn open(path: &Path) -> Result<Self, Error> {
        Self::verify(read_binary(path)?.ok_or("binary must be regular")?)
    }
    fn verify(bytes: Vec<u8>) -> Result<Self, Error> {
        if bytes.len() as u64 > MAX_BINARY_BYTES || !verify_sha256(&bytes, BINARY_SHA256) {
            return Err("unrecognized Windows binary".into());
        }
        Ok(Self {
            image: pe::Image::parse(bytes)?,
        })
    }
    pub fn imports(&self) -> impl Iterator<Item = &str> {
        self.image.imports.values().map(String::as_str)
    }
}
#[cfg(test)]
mod tests {
    use super::Binary;
    #[test]
    fn unknown_build_is_rejected_before_parsing() {
        assert!(Binary::verify(vec![0; 32]).is_err());
    }
}
