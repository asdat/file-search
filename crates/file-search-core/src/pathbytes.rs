//! Conversions between OS paths and the raw bytes stored in the index.
//!
//! Unix names are kept as their exact OS bytes. Windows names are UTF-16 on disk and are kept
//! as UTF-8 here (unpaired surrogates are replaced).

use std::borrow::Cow;
use std::ffi::OsStr;
use std::path::PathBuf;

/// The main path separator as a byte.
pub const SEPARATOR: u8 = std::path::MAIN_SEPARATOR as u8;

#[cfg(unix)]
pub fn os_to_bytes(s: &OsStr) -> Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    Cow::Borrowed(s.as_bytes())
}

#[cfg(not(unix))]
pub fn os_to_bytes(s: &OsStr) -> Cow<'_, [u8]> {
    match s.to_str() {
        Some(text) => Cow::Borrowed(text.as_bytes()),
        None => Cow::Owned(s.to_string_lossy().into_owned().into_bytes()),
    }
}

#[cfg(unix)]
pub fn bytes_to_path(b: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(b))
}

#[cfg(not(unix))]
pub fn bytes_to_path(b: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(b).into_owned())
}
