//! Pinned Windows `CoreADI` x64 PE execution on Unicorn.
mod filesystem;
mod pe;
mod runtime;
use anisette::binary::{MAX_BINARY_BYTES, read_binary, verify_sha256};
pub use runtime::Runtime;
use std::path::Path;

pub const BINARY_SHA256: &str = "1a75abd4891fab507a6fae3ab112f42a43da0c45b9e0fec7cbef45b946c7dcae";
pub const CLIENT_INFO: &str =
    "<PC> <Windows;6.2(0,0);9200> <com.apple.AuthKit/1 (com.apple.iTunes/12.12.4.1)>";
pub const USER_AGENT: &str = "akd/1.0 CFNetwork/808.1.4";
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("could not read ADI binary: {0}")]
    Io(#[from] std::io::Error),
    #[error("emulation failed: {0}")]
    Unicorn(#[from] unicorn_engine::uc_error),
    #[error("unsupported import: {0}")]
    UnsupportedImport(String),
    #[error("ADI operation failed: {0}")]
    Adi(i32),
}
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
    use super::{Binary, Error};
    #[test]
    fn errors_preserve_causes_and_diagnostics() {
        use std::error::Error as _;
        let error = Error::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "test permission denied",
        ));
        assert_eq!(
            error.source().unwrap().to_string(),
            "test permission denied"
        );
        assert!(error.to_string().contains("test permission denied"));
        assert!(Error::Adi(-45061).to_string().contains("-45061"));
        assert!(
            Error::UnsupportedImport("test_symbol".into())
                .to_string()
                .contains("test_symbol")
        );
        let error = Error::Unicorn(unicorn_engine::unicorn_const::uc_error::ARG);
        assert!(error.source().is_some());
    }
    #[test]
    fn unknown_build_is_rejected_before_parsing() {
        assert!(Binary::verify(vec![0; 32]).is_err());
    }
}
