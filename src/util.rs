//! Small shared helpers.

/// Encode a Rust string as a NUL-terminated UTF-16 buffer for Win32 APIs.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
