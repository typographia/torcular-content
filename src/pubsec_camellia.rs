//! Camellia-CBC helpers shared by CMS content and PKCS#12 PBES2 decryption.

pub(super) fn decrypt_cbc_camellia(
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    key_len: usize,
) -> Result<Vec<u8>, String> {
    use camellia::cipher::{BlockDecrypt, KeyInit};
    if iv.len() != 16 {
        return Err(format!(
            "Camellia-CBC content IV is {} bytes, expected 16",
            iv.len()
        ));
    }
    if key.len() != key_len {
        return Err(format!(
            "Camellia-{}-CBC content key is {} bytes, expected {}",
            key_len * 8,
            key.len(),
            key_len
        ));
    }
    if data.len() % 16 != 0 {
        return Err("Camellia-CBC input is not block aligned".to_string());
    }
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(data.len());
    let mut previous = [0u8; 16];
    previous.copy_from_slice(iv);
    let mut decrypt_block = |block: &mut [u8; 16]| -> Result<(), String> {
        match key_len {
            16 => {
                let cipher = camellia::Camellia128::new_from_slice(key)
                    .map_err(|_| "invalid Camellia-128 key length".to_string())?;
                cipher.decrypt_block(block.into());
            }
            24 => {
                let cipher = camellia::Camellia192::new_from_slice(key)
                    .map_err(|_| "invalid Camellia-192 key length".to_string())?;
                cipher.decrypt_block(block.into());
            }
            _ => {
                let cipher = camellia::Camellia256::new_from_slice(key)
                    .map_err(|_| "invalid Camellia-256 key length".to_string())?;
                cipher.decrypt_block(block.into());
            }
        }
        Ok(())
    };
    for chunk in data.chunks_exact(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        decrypt_block(&mut block)?;
        for (index, byte) in block.iter().enumerate() {
            out.push(byte ^ previous[index]);
        }
        previous.copy_from_slice(chunk);
    }
    let pad = *out.last().ok_or("empty Camellia-CBC payload")? as usize;
    if pad == 0
        || pad > 16
        || out.len() < pad
        || !out[out.len() - pad..].iter().all(|b| *b as usize == pad)
    {
        return Err("invalid Camellia-CBC padding".to_string());
    }
    out.truncate(out.len() - pad);
    Ok(out)
}


pub(super) fn is_pbes2(oid: &str) -> bool {
    matches!(
        oid,
        "1.2.392.200011.61.1.1.1.2"
            | "1.2.392.200011.61.1.1.1.3"
            | "1.2.392.200011.61.1.1.1.4"
    )
}

pub(super) fn pbes2_key_len(oid: &str) -> Option<usize> {
    match oid {
        "1.2.392.200011.61.1.1.1.2" => Some(16),
        "1.2.392.200011.61.1.1.1.3" => Some(24),
        "1.2.392.200011.61.1.1.1.4" => Some(32),
        _ => None,
    }
}
