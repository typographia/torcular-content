//! Legacy encrypted-PEM (DEK-Info) key derivation helpers.

use md5::{Digest, Md5};

pub(super) fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.is_empty() || !text.len().is_multiple_of(2) {
        return Err("legacy PEM DEK-Info IV is not valid hex".to_string());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for index in (0..bytes.len()).step_by(2) {
        let pair = std::str::from_utf8(&bytes[index..index + 2])
            .map_err(|_| "legacy PEM DEK-Info IV is not valid hex".to_string())?;
        out.push(
            u8::from_str_radix(pair, 16)
                .map_err(|_| "legacy PEM DEK-Info IV is not valid hex".to_string())?,
        );
    }
    Ok(out)
}

pub(super) fn evp_bytes_to_key_md5(password: &[u8], salt: &[u8], key_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(key_len);
    let mut previous = Vec::new();
    while out.len() < key_len {
        let mut hasher = Md5::new();
        hasher.update(&previous);
        hasher.update(password);
        hasher.update(salt);
        previous = hasher.finalize().to_vec();
        out.extend_from_slice(&previous);
    }
    out.truncate(key_len);
    out
}
