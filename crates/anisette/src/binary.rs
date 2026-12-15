//! Bounded reads of pinned guest binaries.
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

pub const MAX_BINARY_BYTES: u64 = 32 * 1024 * 1024;

/// Reads one extra byte so each loader can report oversized input before parsing.
/// Returns `None` for a non-regular file.
///
/// # Errors
/// Returns the underlying open, metadata or read error.
pub fn read_binary(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_BINARY_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

/// Verifies that `bytes` match an expected lowercase hex SHA-256 digest.
#[must_use]
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        == expected_hex
}
