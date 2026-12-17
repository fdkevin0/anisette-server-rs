//! Bounded I/O for in-memory guest files.
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;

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

/// Only ADI files under the platform's state directory belong in the snapshot.
/// Callers must pass a `root` ending with the platform's path separator so sibling
/// directory prefixes cannot match.
#[must_use]
pub fn snapshot(files: &BTreeMap<String, Vec<u8>>, root: &str) -> BTreeMap<String, String> {
    files
        .iter()
        .filter(|(path, _)| path.starts_with(root))
        .map(|(path, bytes)| (path.clone(), STANDARD.encode(bytes)))
        .collect()
}

/// Replay writes through the platform filesystem to enforce its quotas and open semantics.
///
/// # Errors
/// Returns a path, encoding or guest filesystem error without publishing partial state.
pub fn restore<F: Default, E: From<&'static str>>(
    files: BTreeMap<String, String>,
    valid_path: impl Fn(&str) -> bool,
    write: impl Fn(&mut F, String, &[u8]) -> Result<(), E>,
) -> Result<F, E> {
    if files.len() > 64 {
        return Err("too many state files".into());
    }
    let mut fs = F::default();
    for (path, encoded) in files {
        if !valid_path(&path) {
            return Err("invalid state path".into());
        }
        let data = STANDARD
            .decode(encoded)
            .map_err(|_| "invalid state encoding")?;
        write(&mut fs, path, &data)?;
    }
    Ok(fs)
}

#[cfg(test)]
mod tests {
    use super::{read, restore, snapshot, write};
    use std::collections::BTreeMap;

    #[test]
    fn read_clamps_offset_after_truncation() {
        let mut offset = 10;
        assert_eq!(read(b"abc", &mut offset, 4), b"");
        assert_eq!(offset, 3);
        offset = 1;
        assert_eq!(read(b"abc", &mut offset, 10), b"bc");
        assert_eq!(offset, 3);
    }

    #[test]
    fn write_fills_holes_preserves_suffix_and_rolls_back_on_limit() {
        let mut file = b"ab".to_vec();
        let mut offset = 4;
        assert_eq!(write(&mut file, &mut offset, b"", 8), Some(0));
        assert_eq!(file, b"ab\0\0");
        assert_eq!(offset, 4);

        offset = 1;
        assert_eq!(write(&mut file, &mut offset, b"Z", 8), Some(1));
        assert_eq!(file, b"aZ\0\0");
        assert_eq!(offset, 2);

        assert_eq!(write(&mut file, &mut offset, b"1234567", 8), None);
        assert_eq!(file, b"aZ\0\0");
        assert_eq!(offset, 2);

        offset = usize::MAX;
        assert_eq!(write(&mut file, &mut offset, b"x", usize::MAX), None);
        assert_eq!(offset, usize::MAX);
    }

    #[test]
    fn snapshot_filters_prefix_and_restore_rejects_excess_or_bad_base64() {
        let files = BTreeMap::from([
            ("/adi/a".into(), b"hi".to_vec()),
            ("/adi_other/b".into(), b"no".to_vec()),
        ]);
        let encoded = snapshot(&files, "/adi/");
        assert_eq!(encoded, BTreeMap::from([("/adi/a".into(), "aGk=".into())]));

        let restored: BTreeMap<String, Vec<u8>> = restore(
            encoded,
            |p| p.starts_with("/adi/"),
            |fs: &mut BTreeMap<String, Vec<u8>>, path, bytes| -> Result<(), &'static str> {
                fs.insert(path, bytes.to_vec());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            restored,
            BTreeMap::from([("/adi/a".into(), b"hi".to_vec())])
        );

        let bad_encoding = BTreeMap::from([("/adi/a".into(), "!!!".into())]);
        let err = restore::<BTreeMap<String, Vec<u8>>, &'static str>(
            bad_encoding,
            |_| true,
            |_, _, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err, "invalid state encoding");

        let too_many: BTreeMap<String, String> = (0..65)
            .map(|i| (format!("/adi/{i}"), "AA==".into()))
            .collect();
        let err = restore::<BTreeMap<String, Vec<u8>>, &'static str>(
            too_many,
            |_| true,
            |_, _, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err, "too many state files");
    }
}
