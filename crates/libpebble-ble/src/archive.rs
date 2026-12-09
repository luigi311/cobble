//! Bounded ZIP entry access shared by the PBW and PBZ parsers.
//!
//! `kind` names the archive type ("PBW", "PBZ") in error messages.

use std::io::{Cursor, Read};

use zip::{ZipArchive, result::ZipError};

use crate::PebbleError;

const MAX_ENTRY_SIZE: u64 = 16 * 1024 * 1024;

/// Read a manifest-listed file next to its manifest, checking its declared size.
pub(crate) fn manifest_entry(
    bytes: &[u8],
    kind: &str,
    prefix: &str,
    name: &str,
    size: u64,
) -> Result<Vec<u8>, PebbleError> {
    if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return Err(PebbleError::Other(format!(
            "invalid {kind} manifest entry name {name:?}"
        )));
    }
    let path = format!("{prefix}{name}");
    let data = required_entry(bytes, kind, &path)?;
    if data.len() as u64 != size {
        return Err(PebbleError::Other(format!(
            "{kind} {path} size mismatch: manifest says {size}, archive contains {}",
            data.len()
        )));
    }
    Ok(data)
}

pub(crate) fn required_entry(bytes: &[u8], kind: &str, name: &str) -> Result<Vec<u8>, PebbleError> {
    optional_entry(bytes, kind, name)?
        .ok_or_else(|| PebbleError::Other(format!("{kind} does not contain required entry {name}")))
}

pub(crate) fn optional_entry(
    bytes: &[u8],
    kind: &str,
    name: &str,
) -> Result<Option<Vec<u8>>, PebbleError> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|error| PebbleError::Other(format!("invalid {kind} ZIP archive: {error}")))?;
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(ZipError::FileNotFound) => return Ok(None),
        Err(error) => {
            return Err(PebbleError::Other(format!(
                "failed to read {kind} entry {name}: {error}"
            )));
        }
    };
    if entry.is_dir() {
        return Err(PebbleError::Other(format!(
            "{kind} entry {name} is a directory"
        )));
    }
    // Bound the decompressed data itself: the size in the ZIP header may be wrong.
    let mut data = Vec::new();
    entry
        .take(MAX_ENTRY_SIZE + 1)
        .read_to_end(&mut data)
        .map_err(|error| {
            PebbleError::Other(format!("failed to decompress {kind} {name}: {error}"))
        })?;
    if data.len() as u64 > MAX_ENTRY_SIZE {
        return Err(PebbleError::Other(format!(
            "{kind} entry {name} is too large (over {MAX_ENTRY_SIZE} bytes)"
        )));
    }
    Ok(Some(data))
}
