//! Bounded I/O for in-memory guest files.

/// Android and macOS clamp the cursor to EOF on a read after truncation.
pub fn read(file: &[u8], offset: &mut usize, count: usize) -> Vec<u8> {
    let start = (*offset).min(file.len());
    *offset = start.saturating_add(count).min(file.len());
    file[start..*offset].to_vec()
}

/// Even an empty write fills a hole up to the cursor for Windows SetEndOfFile.
/// Preserve the suffix on success and leave both the cursor and data intact on failure.
pub fn write(file: &mut Vec<u8>, offset: &mut usize, bytes: &[u8], limit: usize) -> Option<usize> {
    let end = offset.checked_add(bytes.len()).filter(|n| *n <= limit)?;
    file.resize(file.len().max(end), 0);
    file[*offset..end].copy_from_slice(bytes);
    *offset = end;
    Some(bytes.len())
}
