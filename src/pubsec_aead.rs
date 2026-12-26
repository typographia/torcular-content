use aes::cipher::{BlockEncrypt, KeyInit};
use der::asn1::{OctetString, Uint};
use der::{Any, Decode, Encode, Sequence};

pub(super) const OID_AES128_GCM: &str = "2.16.840.1.101.3.4.1.6";
pub(super) const OID_AES192_GCM: &str = "2.16.840.1.101.3.4.1.26";
pub(super) const OID_AES256_GCM: &str = "2.16.840.1.101.3.4.1.46";
pub(super) const OID_AES128_CCM: &str = "2.16.840.1.101.3.4.1.7";
pub(super) const OID_AES192_CCM: &str = "2.16.840.1.101.3.4.1.27";
pub(super) const OID_AES256_CCM: &str = "2.16.840.1.101.3.4.1.47";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AeadMode {
    Gcm,
    Ccm,
}

pub(super) fn classify(oid: &str) -> Option<(AeadMode, usize)> {
    match oid {
        OID_AES128_GCM => Some((AeadMode::Gcm, 16)),
        OID_AES192_GCM => Some((AeadMode::Gcm, 24)),
        OID_AES256_GCM => Some((AeadMode::Gcm, 32)),
        OID_AES128_CCM => Some((AeadMode::Ccm, 16)),
        OID_AES192_CCM => Some((AeadMode::Ccm, 24)),
        OID_AES256_CCM => Some((AeadMode::Ccm, 32)),
        _ => None,
    }
}

#[derive(Clone, Debug, Sequence)]
struct AeadCmsParameters {
    nonce: OctetString,
    #[asn1(optional = "true")]
    icv_len: Option<Uint>,
}

fn uint_to_usize(value: &Uint, label: &str) -> Result<usize, String> {
    let bytes = value.as_bytes();
    let digits = match bytes {
        [0, rest @ ..] if !rest.is_empty() => rest,
        _ => bytes,
    };
    if digits.is_empty() || digits.len() > 2 {
        return Err(format!("{label} ICV length is invalid"));
    }
    let mut result = 0usize;
    for byte in digits {
        result = (result << 8) | *byte as usize;
    }
    Ok(result)
}

pub(super) fn parse_parameters(
    oid: &str,
    parameters: Option<&Any>,
) -> Result<(Vec<u8>, usize), String> {
    let Some((mode, _)) = classify(oid) else {
        return Err(format!("unsupported AEAD content algorithm {oid}"));
    };
    let label = match mode {
        AeadMode::Gcm => "AES-GCM",
        AeadMode::Ccm => "AES-CCM",
    };
    let parameters =
        parameters.ok_or_else(|| format!("{label} content algorithm is missing parameters"))?;
    let encoded = parameters
        .to_der()
        .map_err(|error| format!("{label} parameters DER: {error}"))?;
    let parsed = AeadCmsParameters::from_der(&encoded)
        .map_err(|error| format!("invalid {label} parameters: {error}"))?;
    let nonce = parsed.nonce.as_bytes().to_vec();
    if nonce.is_empty() || nonce.len() > 1024 {
        return Err(format!(
            "{label} nonce length {} is outside the supported range 1..=1024",
            nonce.len()
        ));
    }
    let tag_len = match parsed.icv_len.as_ref() {
        Some(value) => uint_to_usize(value, label)?,
        None => 12,
    };
    match mode {
        AeadMode::Gcm => {
            if !(12..=16).contains(&tag_len) {
                return Err(format!(
                    "AES-GCM ICV length {tag_len} is outside the supported range 12..=16"
                ));
            }
        }
        AeadMode::Ccm => {
            if !(7..=13).contains(&nonce.len()) {
                return Err(format!(
                    "AES-CCM nonce length {} is outside the supported range 7..=13",
                    nonce.len()
                ));
            }
            if !(4..=16).contains(&tag_len) || tag_len % 2 != 0 {
                return Err(format!(
                    "AES-CCM ICV length {tag_len} is not one of 4, 6, 8, 10, 12, 14 or 16"
                ));
            }
        }
    }
    Ok((nonce, tag_len))
}

enum AesCipher {
    Aes128(aes::Aes128),
    Aes192(aes::Aes192),
    Aes256(aes::Aes256),
}

impl AesCipher {
    fn new(key: &[u8], expected: usize, label: &str) -> Result<Self, String> {
        if key.len() != expected {
            return Err(format!(
                "{label} content key is {} bytes, expected {expected}",
                key.len()
            ));
        }
        let cipher = match key.len() {
            16 => aes::Aes128::new_from_slice(key)
                .map(Self::Aes128)
                .map_err(|error| error.to_string())?,
            24 => aes::Aes192::new_from_slice(key)
                .map(Self::Aes192)
                .map_err(|error| error.to_string())?,
            32 => aes::Aes256::new_from_slice(key)
                .map(Self::Aes256)
                .map_err(|error| error.to_string())?,
            _ => return Err(format!("invalid AES key length {}", key.len())),
        };
        Ok(cipher)
    }

    fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut output = aes::Block::clone_from_slice(block);
        match self {
            Self::Aes128(cipher) => cipher.encrypt_block(&mut output),
            Self::Aes192(cipher) => cipher.encrypt_block(&mut output),
            Self::Aes256(cipher) => cipher.encrypt_block(&mut output),
        }
        let mut output_bytes = [0u8; 16];
        output_bytes.copy_from_slice(&output);
        output_bytes
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

pub(super) fn decrypt(
    oid: &str,
    key: &[u8],
    nonce: &[u8],
    tag_len: usize,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let Some((mode, key_len)) = classify(oid) else {
        return Err(format!("unsupported AEAD content algorithm {oid}"));
    };
    let label = match mode {
        AeadMode::Gcm => "AES-GCM",
        AeadMode::Ccm => "AES-CCM",
    };
    let cipher = AesCipher::new(key, key_len, label)?;
    match mode {
        AeadMode::Gcm => decrypt_gcm(&cipher, nonce, tag_len, payload),
        AeadMode::Ccm => decrypt_ccm(&cipher, nonce, tag_len, payload),
    }
}

fn ghash_mul(x: u128, y: u128) -> u128 {
    let mut result = 0u128;
    let mut value = y;
    for shift in (0..128).rev() {
        if (x >> shift) & 1 != 0 {
            result ^= value;
        }
        let lowest = value & 1;
        value >>= 1;
        if lowest != 0 {
            value ^= 0xe100_0000_0000_0000_0000_0000_0000_0000u128;
        }
    }
    result
}

fn ghash_blocks(hash_key: u128, blocks: &[u8]) -> u128 {
    let mut state = 0u128;
    for chunk in blocks.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        state = ghash_mul(state ^ u128::from_be_bytes(block), hash_key);
    }
    state
}

fn increment_counter(block: &mut [u8; 16]) {
    let counter = u32::from_be_bytes([block[12], block[13], block[14], block[15]]);
    block[12..].copy_from_slice(&counter.wrapping_add(1).to_be_bytes());
}

fn gcm_tag_material(cipher: &AesCipher, nonce: &[u8], ciphertext: &[u8]) -> ([u8; 16], u128) {
    let hash_key = u128::from_be_bytes(cipher.encrypt_block(&[0u8; 16]));
    let j0 = if nonce.len() == 12 {
        let mut initial = [0u8; 16];
        initial[..12].copy_from_slice(nonce);
        initial[15] = 1;
        u128::from_be_bytes(initial)
    } else {
        let mut data = nonce.to_vec();
        let padding = (16 - (data.len() % 16)) % 16;
        data.resize(data.len() + padding, 0);
        data.extend_from_slice(&[0u8; 8]);
        data.extend_from_slice(&((nonce.len() as u64) * 8).to_be_bytes());
        ghash_blocks(hash_key, &data)
    };
    let mut ghash_input = Vec::with_capacity(ciphertext.len() + 32);
    ghash_input.extend_from_slice(ciphertext);
    let padding = (16 - (ghash_input.len() % 16)) % 16;
    ghash_input.resize(ghash_input.len() + padding, 0);
    ghash_input.extend_from_slice(&[0u8; 8]);
    ghash_input.extend_from_slice(&((ciphertext.len() as u64) * 8).to_be_bytes());
    let state = ghash_blocks(hash_key, &ghash_input);
    let j0_bytes = j0.to_be_bytes();
    let mut mask = cipher.encrypt_block(&j0_bytes);
    for (byte, state_byte) in mask.iter_mut().zip(state.to_be_bytes()) {
        *byte ^= state_byte;
    }
    (mask, j0)
}

fn decrypt_gcm(
    cipher: &AesCipher,
    nonce: &[u8],
    tag_len: usize,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    if !(12..=16).contains(&tag_len) {
        return Err(format!(
            "AES-GCM ICV length {tag_len} is outside the supported range 12..=16"
        ));
    }
    if payload.len() < tag_len {
        return Err("AES-GCM payload is shorter than its authentication tag".to_string());
    }
    let split = payload.len() - tag_len;
    let (ciphertext, tag) = payload.split_at(split);
    let (mask, j0) = gcm_tag_material(cipher, nonce, ciphertext);
    if !constant_time_eq(&mask[..tag_len], tag) {
        return Err("AES-GCM authentication tag mismatch".to_string());
    }
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    let mut counter = j0.to_be_bytes();
    for chunk in ciphertext.chunks(16) {
        increment_counter(&mut counter);
        let keystream = cipher.encrypt_block(&counter);
        for (cipher_byte, key_byte) in chunk.iter().zip(keystream) {
            plaintext.push(cipher_byte ^ key_byte);
        }
    }
    Ok(plaintext)
}

fn ccm_counter_block(nonce: &[u8], length_bytes: usize, value: u64) -> Result<[u8; 16], String> {
    if length_bytes < 2 || length_bytes > 8 {
        return Err(format!("AES-CCM L length {length_bytes} is invalid"));
    }
    if length_bytes < 8 && value >= (1u64 << (8 * length_bytes)) {
        return Err("AES-CCM counter exceeds the nonce's counter space".to_string());
    }
    let mut block = [0u8; 16];
    block[0] = (length_bytes as u8) - 1;
    block[1..1 + nonce.len()].copy_from_slice(nonce);
    let counter = value.to_be_bytes();
    block[16 - length_bytes..16].copy_from_slice(&counter[8 - length_bytes..8]);
    Ok(block)
}

fn decrypt_ccm(
    cipher: &AesCipher,
    nonce: &[u8],
    tag_len: usize,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    if !(7..=13).contains(&nonce.len()) {
        return Err(format!(
            "AES-CCM nonce length {} is outside the supported range 7..=13",
            nonce.len()
        ));
    }
    if tag_len < 4 || tag_len > 16 || tag_len % 2 != 0 {
        return Err(format!(
            "AES-CCM ICV length {tag_len} is not one of 4, 6, 8, 10, 12, 14 or 16"
        ));
    }
    if payload.len() < tag_len {
        return Err("AES-CCM payload is shorter than its authentication tag".to_string());
    }
    let split = payload.len() - tag_len;
    let (ciphertext, tag) = payload.split_at(split);
    let length_bytes = 15 - nonce.len();
    if length_bytes < 8 && ciphertext.len() as u64 >= (1u64 << (8 * length_bytes)) {
        return Err("AES-CCM plaintext length exceeds the nonce's counter space".to_string());
    }
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    let mut counter_value = 1u64;
    for chunk in ciphertext.chunks(16) {
        let counter = ccm_counter_block(nonce, length_bytes, counter_value)?;
        let keystream = cipher.encrypt_block(&counter);
        for (cipher_byte, key_byte) in chunk.iter().zip(keystream) {
            plaintext.push(cipher_byte ^ key_byte);
        }
        counter_value = counter_value
            .checked_add(1)
            .ok_or("AES-CCM counter overflow")?;
    }
    let mut b0 = [0u8; 16];
    b0[0] = (((tag_len - 2) / 2) as u8) << 3 | (length_bytes as u8 - 1);
    b0[1..1 + nonce.len()].copy_from_slice(nonce);
    let message_length = (plaintext.len() as u64).to_be_bytes();
    b0[16 - length_bytes..16].copy_from_slice(&message_length[8 - length_bytes..8]);
    let mut mac = cipher.encrypt_block(&b0);
    for chunk in plaintext.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        for (byte, mac_byte) in block.iter_mut().zip(mac) {
            *byte ^= mac_byte;
        }
        mac = cipher.encrypt_block(&block);
    }
    let s0 = cipher.encrypt_block(&ccm_counter_block(nonce, length_bytes, 0)?);
    let mut expected_tag = [0u8; 16];
    for (index, byte) in expected_tag.iter_mut().take(tag_len).enumerate() {
        *byte = mac[index] ^ s0[index];
    }
    if !constant_time_eq(&expected_tag[..tag_len], tag) {
        return Err("AES-CCM authentication tag mismatch".to_string());
    }
    Ok(plaintext)
}

pub(super) fn unsupported_content_cipher_name(oid: &str) -> Option<&'static str> {
    match oid {
        "1.2.392.200011.61.1.1.1.2" => Some("Camellia-128-CBC"),
        "1.2.392.200011.61.1.1.1.3" => Some("Camellia-192-CBC"),
        "1.2.392.200011.61.1.1.1.4" => Some("Camellia-256-CBC"),
        _ => None,
    }
}

pub(super) fn unsupported_content_algorithm_error(oid: &str) -> String {
    match unsupported_content_cipher_name(oid) {
        Some(name) => format!("unsupported enveloped content algorithm {oid} ({name})"),
        None => format!("unsupported enveloped content algorithm {oid}"),
    }
}
