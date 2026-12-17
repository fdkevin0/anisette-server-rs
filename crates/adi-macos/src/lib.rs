//! Build-specific macOS 26 ADI loader and bounded execution runtime.
mod adi;
mod filesystem;
mod macho;
pub mod provisioning;
mod runtime;
mod state;
mod stubs;
mod xpc;
pub use runtime::Runtime;

use anisette::binary::{read_binary, verify_sha256};
use std::path::Path;

pub use macho::{Bind, Image, Segment};
pub use provisioning::PROFILE;
pub const BINARY_SHA256: &str = "4b6b320f08edcf5d65ed1141399b76a8d9323fee2045c577c5d2f30f35a5dae1";
pub use anisette::binary::MAX_BINARY_BYTES;

anisette::guest_error! {
    Error::Execution,
    #[error("ADI binary exceeds size limit")]
    TooLarge,
    #[error("unrecognized ADI binary SHA-256")]
    UnknownBuild,
    #[error("{0}")]
    InvalidImage(&'static str),
}

#[derive(Debug)]
pub struct Binary {
    bytes: Vec<u8>,
    image: Image,
}
impl Binary {
    /// Reads once, verifies those exact bytes, then parses. Execution must use these bytes too.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read, is not regular, exceeds the limit, fails hash verification, or has an unsupported Mach-O image.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let bytes =
            read_binary(path)?.ok_or(Error::InvalidImage("binary must be a regular file"))?;
        Self::from_bytes(bytes)
    }
    /// Verifies the pinned binary hash before parsing its Mach-O image.
    ///
    /// # Errors
    /// Returns an error for oversized input, a hash mismatch, or an unsupported or invalid image.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        if bytes.len() as u64 > MAX_BINARY_BYTES {
            return Err(Error::TooLarge);
        }
        if !verify_sha256(&bytes, BINARY_SHA256) {
            return Err(Error::UnknownBuild);
        }
        let image = Image::parse(&bytes)?;
        Ok(Self { bytes, image })
    }
    #[must_use]
    pub fn image(&self) -> &Image {
        &self.image
    }
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::{Binary, Error, MAX_BINARY_BYTES};
    #[test]
    fn unknown_build_never_reaches_parser() {
        assert!(matches!(
            Binary::from_bytes(vec![0; 32]),
            Err(Error::UnknownBuild)
        ));
        assert!(matches!(
            Binary::from_bytes(vec![0; MAX_BINARY_BYTES as usize + 1]),
            Err(Error::TooLarge)
        ));
    }
}
