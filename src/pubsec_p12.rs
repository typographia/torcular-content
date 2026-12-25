//! PKCS#12 (PFX) key-bundle parsing and password-based decryption for PubSec.
//!
//! The parser covers the certificate and private-key bags emitted by OpenSSL's
//! legacy (`pbeWithSHAAnd...`) and modern (PBES2/PBKDF2) encoders, plus
//! unencrypted key/certificate bags and PFX MAC verification.

use aes::cipher::{BlockDecrypt, KeyInit};
use der::asn1::BmpString;
use der::Decode;
use md5::Md5;
use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::{PrivateKey, PublicKey};
use sha1::Sha1;
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
use x509_cert::certificate::Certificate;

const OID_DATA: &str = "1.2.840.113549.1.7.1";
const OID_ENCRYPTED_DATA: &str = "1.2.840.113549.1.7.6";

const OID_PBES1_MD5_DES: &str = "1.2.840.113549.1.5.3";
const OID_PBES1_MD5_RC2: &str = "1.2.840.113549.1.5.6";
const OID_PBES1_SHA1_DES: &str = "1.2.840.113549.1.5.10";
const OID_PBES1_SHA1_RC2: &str = "1.2.840.113549.1.5.11";
const OID_PBKDF2: &str = "1.2.840.113549.1.5.12";
const OID_PBES2: &str = "1.2.840.113549.1.5.13";

const OID_P12_SHA_RC4_128: &str = "1.2.840.113549.1.12.1.1";
const OID_P12_SHA_RC4_40: &str = "1.2.840.113549.1.12.1.2";
const OID_P12_SHA_3DES: &str = "1.2.840.113549.1.12.1.3";
const OID_P12_SHA_2DES: &str = "1.2.840.113549.1.12.1.4";
const OID_P12_SHA_RC2_128: &str = "1.2.840.113549.1.12.1.5";
const OID_P12_SHA_RC2_40: &str = "1.2.840.113549.1.12.1.6";

const OID_HMAC_SHA1: &str = "1.2.840.113549.2.7";
const OID_HMAC_SHA224: &str = "1.2.840.113549.2.8";
const OID_HMAC_SHA256: &str = "1.2.840.113549.2.9";
const OID_HMAC_SHA384: &str = "1.2.840.113549.2.10";
const OID_HMAC_SHA512: &str = "1.2.840.113549.2.11";

const OID_AES128_CBC: &str = "2.16.840.1.101.3.4.1.2";
const OID_AES192_CBC: &str = "2.16.840.1.101.3.4.1.22";
const OID_AES256_CBC: &str = "2.16.840.1.101.3.4.1.42";
const OID_3DES_CBC: &str = "1.2.840.113549.3.7";

const OID_SHA1: &str = "1.3.14.3.2.26";
const OID_SHA224: &str = "2.16.840.1.101.3.4.2.4";
const OID_SHA256: &str = "2.16.840.1.101.3.4.2.1";
const OID_SHA384: &str = "2.16.840.1.101.3.4.2.2";
const OID_SHA512: &str = "2.16.840.1.101.3.4.2.3";

const OID_KEY_BAG: &str = "1.2.840.113549.1.12.10.1.1";
const OID_PKCS8_SHROUDED_KEY_BAG: &str = "1.2.840.113549.1.12.10.1.2";
const OID_CERT_BAG: &str = "1.2.840.113549.1.12.10.1.3";
const OID_SAFE_CONTENTS_BAG: &str = "1.2.840.113549.1.12.10.1.6";
const OID_X509_CERTIFICATE: &str = "1.2.840.113549.1.9.22.1";

const MAX_BAG_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HashAlg {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

impl HashAlg {
    fn from_oid(oid: &str) -> Option<Self> {
        match oid {
            OID_SHA1 => Some(Self::Sha1),
            OID_SHA224 => Some(Self::Sha224),
            OID_SHA256 => Some(Self::Sha256),
            OID_SHA384 => Some(Self::Sha384),
            OID_SHA512 => Some(Self::Sha512),
            _ => None,
        }
    }

    fn from_hmac_oid(oid: &str) -> Option<Self> {
        match oid {
            OID_HMAC_SHA1 => Some(Self::Sha1),
            OID_HMAC_SHA224 => Some(Self::Sha224),
            OID_HMAC_SHA256 => Some(Self::Sha256),
            OID_HMAC_SHA384 => Some(Self::Sha384),
            OID_HMAC_SHA512 => Some(Self::Sha512),
            _ => None,
        }
    }

    fn digest_len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha224 => 28,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    fn block_len(self) -> usize {
        match self {
            Self::Md5 | Self::Sha1 | Self::Sha224 | Self::Sha256 => 64,
            Self::Sha384 | Self::Sha512 => 128,
        }
    }

    fn digest(self, data: &[u8]) -> Vec<u8> {
        self.digest_parts(&[data])
    }

    fn digest_parts(self, parts: &[&[u8]]) -> Vec<u8> {
        macro_rules! run {
            ($ty:ty) => {{
                let mut hasher = <$ty>::new();
                for part in parts {
                    hasher.update(part);
                }
                hasher.finalize().to_vec()
            }};
        }
        match self {
            Self::Md5 => run!(Md5),
            Self::Sha1 => run!(Sha1),
            Self::Sha224 => run!(Sha224),
            Self::Sha256 => run!(Sha256),
            Self::Sha384 => run!(Sha384),
            Self::Sha512 => run!(Sha512),
        }
    }

    fn hmac(self, key: &[u8], data: &[u8]) -> Vec<u8> {
        let block_len = self.block_len();
        let mut key_block = vec![0u8; block_len];
        if key.len() > block_len {
            let digest = self.digest(key);
            key_block[..digest.len()].copy_from_slice(&digest);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut inner_pad = vec![0u8; block_len];
        let mut outer_pad = vec![0u8; block_len];
        for index in 0..block_len {
            inner_pad[index] = key_block[index] ^ 0x36;
            outer_pad[index] = key_block[index] ^ 0x5c;
        }
        let inner = self.digest_parts(&[&inner_pad, data]);
        self.digest_parts(&[&outer_pad, &inner])
    }
}

#[derive(Clone, Copy)]
struct Tlv<'a> {
    tag: u8,
    value: &'a [u8],
    raw: &'a [u8],
}

struct TlvReader<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> TlvReader<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self { input, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn read(&mut self) -> Result<Tlv<'a>, String> {
        let start = self.pos;
        let tag = *self
            .input
            .get(self.pos)
            .ok_or_else(|| "PKCS#12: unexpected end of DER input".to_string())?;
        if tag & 0x1f == 0x1f {
            return Err("PKCS#12: high-tag-number DER tags are not supported".to_string());
        }
        self.pos += 1;
        let first_len = *self
            .input
            .get(self.pos)
            .ok_or_else(|| "PKCS#12: truncated DER length".to_string())?;
        self.pos += 1;
        let len = if first_len & 0x80 == 0 {
            first_len as usize
        } else {
            let count = (first_len & 0x7f) as usize;
            if count == 0 || count > 4 {
                return Err("PKCS#12: unsupported indefinite or oversized DER length".to_string());
            }
            let mut len = 0usize;
            for _ in 0..count {
                let byte = *self
                    .input
                    .get(self.pos)
                    .ok_or_else(|| "PKCS#12: truncated DER length".to_string())?;
                self.pos += 1;
                len = (len << 8) | byte as usize;
            }
            len
        };
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "PKCS#12: DER length overflow".to_string())?;
        if end > self.input.len() {
            return Err("PKCS#12: DER value extends past the end of the bundle".to_string());
        }
        let value = &self.input[self.pos..end];
        self.pos = end;
        Ok(Tlv {
            tag,
            value,
            raw: &self.input[start..end],
        })
    }

    fn read_tagged(&mut self, tag: u8, label: &str) -> Result<Tlv<'a>, String> {
        let tlv = self.read()?;
        if tlv.tag != tag {
            return Err(format!(
                "PKCS#12: expected {label} (tag 0x{tag:02x}), got tag 0x{:02x}",
                tlv.tag
            ));
        }
        Ok(tlv)
    }

    fn finish(&self) -> Result<(), String> {
        if self.is_empty() {
            Ok(())
        } else {
            Err("PKCS#12: unexpected trailing DER fields".to_string())
        }
    }
}

fn parse_uint(tlv: &Tlv<'_>, label: &str) -> Result<u32, String> {
    if tlv.tag != 0x02 {
        return Err(format!("PKCS#12: expected INTEGER for {label}"));
    }
    if tlv.value.is_empty() || tlv.value[0] & 0x80 != 0 {
        return Err(format!("PKCS#12: {label} is not a non-negative INTEGER"));
    }
    let digits = tlv.value.strip_prefix(&[0]).unwrap_or(tlv.value);
    if digits.len() > 4 {
        return Err(format!("PKCS#12: {label} is too large"));
    }
    let mut value = 0u32;
    for &byte in digits {
        value = (value << 8) | byte as u32;
    }
    Ok(value)
}

fn parse_oid(tlv: &Tlv<'_>) -> Result<String, String> {
    if tlv.tag != 0x06 {
        return Err("PKCS#12: expected OBJECT IDENTIFIER".to_string());
    }
    if tlv.value.is_empty() {
        return Err("PKCS#12: OBJECT IDENTIFIER is empty".to_string());
    }
    let mut arcs = Vec::new();
    let mut value = 0u32;
    let mut continued = false;
    for &byte in tlv.value {
        if !continued && byte == 0x80 {
            return Err("PKCS#12: non-canonical OBJECT IDENTIFIER".to_string());
        }
        value = value
            .checked_mul(128)
            .and_then(|current| current.checked_add((byte & 0x7f) as u32))
            .ok_or_else(|| "PKCS#12: OBJECT IDENTIFIER arc is too large".to_string())?;
        continued = byte & 0x80 != 0;
        if !continued {
            arcs.push(value);
            value = 0;
        }
    }
    if continued || arcs.is_empty() {
        return Err("PKCS#12: truncated OBJECT IDENTIFIER".to_string());
    }
    let first = arcs[0];
    let (arc1, arc2) = if first < 40 {
        (0, first)
    } else if first < 80 {
        (1, first - 40)
    } else {
        (2, first - 80)
    };
    let mut out = format!("{arc1}.{arc2}");
    for arc in arcs.iter().skip(1) {
        out.push('.');
        out.push_str(&arc.to_string());
    }
    Ok(out)
}

fn parse_octets<'a>(tlv: Tlv<'a>, label: &str) -> Result<&'a [u8], String> {
    if tlv.tag != 0x04 {
        return Err(format!("PKCS#12: expected OCTET STRING for {label}"));
    }
    Ok(tlv.value)
}

#[derive(Clone)]
struct AlgId<'a> {
    oid: String,
    parameters: Option<Tlv<'a>>,
}

fn parse_algorithm(tlv: Tlv<'_>) -> Result<AlgId<'_>, String> {
    if tlv.tag != 0x30 {
        return Err("PKCS#12: expected AlgorithmIdentifier SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(tlv.value);
    let oid_tlv = reader.read_tagged(0x06, "algorithm OID")?;
    let oid = parse_oid(&oid_tlv)?;
    let parameters = if reader.is_empty() {
        None
    } else {
        Some(reader.read()?)
    };
    reader.finish()?;
    Ok(AlgId { oid, parameters })
}

fn parse_content_info(tlv: Tlv<'_>) -> Result<(&str, Tlv<'_>), String> {
    if tlv.tag != 0x30 {
        return Err("PKCS#12: expected ContentInfo SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(tlv.value);
    let oid_tlv = reader.read_tagged(0x06, "content type")?;
    let oid = parse_oid(&oid_tlv)?;
    let content_wrapper = reader.read_tagged(0xa0, "[0] EXPLICIT content")?;
    reader.finish()?;
    let oid = match oid.as_str() {
        OID_DATA => OID_DATA,
        OID_ENCRYPTED_DATA => OID_ENCRYPTED_DATA,
        _ => {
            return Err(format!(
                "unsupported PKCS#12 ContentInfo content type {oid}"
            ))
        }
    };
    let mut content_reader = TlvReader::new(content_wrapper.value);
    let content = content_reader.read()?;
    content_reader.finish()?;
    Ok((oid, content))
}

pub(super) fn parse_pkcs12(
    bundle: &[u8],
    password: Option<&str>,
) -> Result<(Certificate, PrivateKey), String> {
    let mut top = TlvReader::new(bundle);
    let outer = top.read()?;
    top.finish()?;
    if outer.tag != 0x30 {
        return Err("key bundle is neither PEM nor a PKCS#12 DER structure".to_string());
    }
    let mut fields = TlvReader::new(outer.value);
    let version_tlv = fields.read_tagged(0x02, "PFX version")?;
    let version = parse_uint(&version_tlv, "PFX version")?;
    if version != 3 {
        return Err(format!("unsupported PKCS#12 PFX version {version}"));
    }
    let auth_safe_tlv = fields.read_tagged(0x30, "authSafe")?;
    let mac_data = if fields.is_empty() {
        None
    } else {
        Some(fields.read_tagged(0x30, "macData")?)
    };
    fields.finish()?;

    let (auth_type, auth_content) = parse_content_info(auth_safe_tlv)?;
    if auth_type != OID_DATA {
        return Err(format!(
            "unsupported PKCS#12 authSafe content type {auth_type}"
        ));
    }
    let authenticated_safe = parse_octets(auth_content, "authSafe content")?;
    if let Some(mac_tlv) = mac_data {
        verify_mac(mac_tlv, authenticated_safe, password)?;
    }

    let mut safe_outer = TlvReader::new(authenticated_safe);
    let authenticated_safe_tlv = safe_outer.read_tagged(0x30, "AuthenticatedSafe")?;
    safe_outer.finish()?;
    let mut authenticated_safe_reader = TlvReader::new(authenticated_safe_tlv.value);
    let mut certificates = Vec::new();
    let mut keys = Vec::new();
    while !authenticated_safe_reader.is_empty() {
        let info_tlv = authenticated_safe_reader.read()?;
        let (content_type, content) = parse_content_info(info_tlv)?;
        if content_type == OID_DATA {
            let safe_contents = parse_octets(content, "data ContentInfo content")?;
            parse_safe_contents(safe_contents, password, &mut certificates, &mut keys, 0)?;
        } else if content_type == OID_ENCRYPTED_DATA {
            let decrypted = decrypt_encrypted_data(content, password)?;
            parse_safe_contents(&decrypted, password, &mut certificates, &mut keys, 0)?;
        } else {
            return Err(format!(
                "unsupported PKCS#12 AuthenticatedSafe content type {content_type}"
            ));
        }
    }
    choose_recipient(certificates, keys)
}

fn verify_mac(
    mac_data: Tlv<'_>,
    authenticated_safe: &[u8],
    password: Option<&str>,
) -> Result<(), String> {
    let mut reader = TlvReader::new(mac_data.value);
    let digest_info_tlv = reader.read_tagged(0x30, "MacData DigestInfo")?;
    let salt_tlv = reader.read_tagged(0x04, "MacData salt")?;
    let iterations = if reader.is_empty() {
        1
    } else {
        let tlv = reader.read_tagged(0x02, "MacData iterations")?;
        parse_uint(&tlv, "MacData iterations")?
    };
    reader.finish()?;
    if iterations == 0 {
        return Err("PKCS#12 MAC iteration count must be at least 1".to_string());
    }

    let mut digest_info = TlvReader::new(digest_info_tlv.value);
    let alg_tlv = digest_info.read_tagged(0x30, "MAC digest algorithm")?;
    let algorithm = parse_algorithm(alg_tlv)?;
    let hash = HashAlg::from_oid(&algorithm.oid)
        .ok_or_else(|| format!("unsupported PKCS#12 MAC digest algorithm {}", algorithm.oid))?;
    let digest_tlv = digest_info.read_tagged(0x04, "MAC digest")?;
    let digest = digest_tlv.value;
    digest_info.finish()?;

    let password = unicode_password(password)?;
    let key = pkcs12_kdf(hash, &password, salt_tlv.value, 3, iterations, digest.len())?;
    let computed = hash.hmac(&key, authenticated_safe);
    if !constant_time_eq(&computed, digest) {
        return Err(
            "PKCS#12 MAC verification failed (incorrect password or corrupted bundle)".to_string(),
        );
    }
    Ok(())
}

fn parse_safe_contents(
    der: &[u8],
    password: Option<&str>,
    certificates: &mut Vec<Certificate>,
    keys: &mut Vec<PrivateKey>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_BAG_DEPTH {
        return Err("PKCS#12: SafeContents nesting is too deep".to_string());
    }
    let mut outer = TlvReader::new(der);
    let sequence = outer.read_tagged(0x30, "SafeContents")?;
    outer.finish()?;
    let mut reader = TlvReader::new(sequence.value);
    while !reader.is_empty() {
        let bag_tlv = reader.read_tagged(0x30, "SafeBag")?;
        let mut bag = TlvReader::new(bag_tlv.value);
        let bag_id_tlv = bag.read_tagged(0x06, "SafeBag id")?;
        let bag_id = parse_oid(&bag_id_tlv)?;
        let bag_value_wrapper = bag.read_tagged(0xa0, "SafeBag value")?;
        let mut value_reader = TlvReader::new(bag_value_wrapper.value);
        let bag_value = value_reader.read()?;
        value_reader.finish()?;
        if !bag.is_empty() {
            let _ = bag.read_tagged(0x31, "SafeBag attributes")?;
            bag.finish()?;
        }
        match bag_id.as_str() {
            OID_KEY_BAG => {
                keys.push(parse_private_key(bag_value.raw)?);
            }
            OID_PKCS8_SHROUDED_KEY_BAG => {
                let encrypted = parse_encrypted_private_key_info(bag_value)?;
                let plain = decrypt_pbe(&encrypted.algorithm, password, encrypted.data)?;
                keys.push(parse_private_key(&plain)?);
            }
            OID_CERT_BAG => {
                if let Some(certificate) = parse_cert_bag(bag_value)? {
                    certificates.push(certificate);
                }
            }
            OID_SAFE_CONTENTS_BAG => {
                parse_safe_contents(bag_value.raw, password, certificates, keys, depth + 1)?;
            }
            _ => {}
        }
    }
    Ok(())
}

struct EncryptedPrivateKeyInfo<'a> {
    algorithm: AlgId<'a>,
    data: &'a [u8],
}

fn parse_encrypted_private_key_info<'a>(
    tlv: Tlv<'a>,
) -> Result<EncryptedPrivateKeyInfo<'a>, String> {
    if tlv.tag != 0x30 {
        return Err("PKCS#12: expected EncryptedPrivateKeyInfo SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(tlv.value);
    let alg_tlv = reader.read_tagged(0x30, "encrypted key algorithm")?;
    let algorithm = parse_algorithm(alg_tlv)?;
    let data_tlv = reader.read_tagged(0x04, "encrypted key data")?;
    reader.finish()?;
    Ok(EncryptedPrivateKeyInfo {
        algorithm,
        data: data_tlv.value,
    })
}

fn parse_cert_bag(tlv: Tlv<'_>) -> Result<Option<Certificate>, String> {
    if tlv.tag != 0x30 {
        return Err("PKCS#12: expected CertBag SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(tlv.value);
    let id_tlv = reader.read_tagged(0x06, "CertBag id")?;
    let cert_id = parse_oid(&id_tlv)?;
    let value_wrapper = reader.read_tagged(0xa0, "CertBag value")?;
    reader.finish()?;
    let mut value_reader = TlvReader::new(value_wrapper.value);
    let value_tlv = value_reader.read()?;
    value_reader.finish()?;
    if cert_id != OID_X509_CERTIFICATE {
        return Ok(None);
    }
    let der = parse_octets(value_tlv, "CertBag value")?;
    let certificate = Certificate::from_der(der)
        .map_err(|error| format!("PKCS#12: invalid X.509 certificate in certBag: {error}"))?;
    Ok(Some(certificate))
}

fn parse_private_key(der: &[u8]) -> Result<PrivateKey, String> {
    PrivateKey::from_pkcs8_der(der).or_else(|pkcs8_error| {
        PrivateKey::from_pkcs1_der(der).map_err(|_| {
            format!("PKCS#12 private key is not a supported RSA PKCS#8/PKCS#1 key: {pkcs8_error}")
        })
    })
}

struct ParsedEncryptedData<'a> {
    algorithm: AlgId<'a>,
    data: Vec<u8>,
}

fn decrypt_encrypted_data(tlv: Tlv<'_>, password: Option<&str>) -> Result<Vec<u8>, String> {
    if tlv.tag != 0x30 {
        return Err("PKCS#12: expected EncryptedData SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(tlv.value);
    let version_tlv = reader.read_tagged(0x02, "EncryptedData version")?;
    let _ = parse_uint(&version_tlv, "EncryptedData version")?;
    let content_info_tlv = reader.read_tagged(0x30, "EncryptedContentInfo")?;
    if !reader.is_empty() {
        let _ = reader.read()?;
        reader.finish()?;
    }
    let parsed = parse_encrypted_content_info(content_info_tlv)?;
    decrypt_pbe(&parsed.algorithm, password, &parsed.data)
}

fn parse_encrypted_content_info<'a>(tlv: Tlv<'a>) -> Result<ParsedEncryptedData<'a>, String> {
    let mut reader = TlvReader::new(tlv.value);
    let content_type_tlv = reader.read_tagged(0x06, "encrypted content type")?;
    let content_type = parse_oid(&content_type_tlv)?;
    if content_type != OID_DATA {
        return Err(format!(
            "unsupported PKCS#12 encrypted content type {content_type}"
        ));
    }
    let alg_tlv = reader.read_tagged(0x30, "content encryption algorithm")?;
    let algorithm = parse_algorithm(alg_tlv)?;
    let encrypted = reader.read()?;
    reader.finish()?;
    let data = if encrypted.tag == 0x80 {
        encrypted.value.to_vec()
    } else if encrypted.tag == 0xa0 {
        let mut chunks = TlvReader::new(encrypted.value);
        let mut out = Vec::new();
        while !chunks.is_empty() {
            let chunk = chunks.read_tagged(0x04, "encrypted content chunk")?;
            out.extend_from_slice(chunk.value);
        }
        out
    } else {
        return Err("PKCS#12: encrypted content is not a context 0 OCTET STRING".to_string());
    };
    Ok(ParsedEncryptedData { algorithm, data })
}

fn parse_pkcs12_pbe_params(alg: &AlgId<'_>) -> Result<(Vec<u8>, u32), String> {
    let params = alg
        .parameters
        .ok_or_else(|| format!("PKCS#12 PBE algorithm {} is missing parameters", alg.oid))?;
    if params.tag != 0x30 {
        return Err("PKCS#12: pkcs-12PbeParams must be a SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(params.value);
    let salt_tlv = reader.read_tagged(0x04, "PBE salt")?;
    let iterations_tlv = reader.read_tagged(0x02, "PBE iterations")?;
    reader.finish()?;
    let iterations = parse_uint(&iterations_tlv, "PBE iterations")?;
    Ok((salt_tlv.value.to_vec(), iterations))
}

fn parse_pbes1_params(alg: &AlgId<'_>) -> Result<(Vec<u8>, u32), String> {
    parse_pkcs12_pbe_params(alg)
}

fn hash_password(password: Option<&str>) -> Result<Vec<u8>, String> {
    unicode_password(password)
}

fn unicode_password(password: Option<&str>) -> Result<Vec<u8>, String> {
    let password = password.unwrap_or("");
    let bmp = BmpString::from_utf8(password)
        .map_err(|_| "PKCS#12 password contains characters outside the BMP".to_string())?;
    let mut bytes = bmp.as_bytes().to_vec();
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

fn decrypt_pbe(
    alg: &AlgId<'_>,
    password: Option<&str>,
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    match alg.oid.as_str() {
        OID_P12_SHA_3DES => {
            let (salt, iterations) = parse_pkcs12_pbe_params(alg)?;
            let password = hash_password(password)?;
            let key = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 1, iterations, 24)?;
            let iv = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 2, iterations, 8)?;
            decrypt_3des_cbc(&key, &iv, ciphertext)
        }
        OID_P12_SHA_2DES => {
            let (salt, iterations) = parse_pkcs12_pbe_params(alg)?;
            let password = hash_password(password)?;
            let key = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 1, iterations, 16)?;
            let iv = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 2, iterations, 8)?;
            decrypt_3des_cbc(&expand_2des_key(&key), &iv, ciphertext)
        }
        OID_P12_SHA_RC2_128 => {
            let (salt, iterations) = parse_pkcs12_pbe_params(alg)?;
            let password = hash_password(password)?;
            let key = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 1, iterations, 16)?;
            let iv = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 2, iterations, 8)?;
            decrypt_rc2_cbc(&key, &iv, ciphertext, 128)
        }
        OID_P12_SHA_RC2_40 => {
            let (salt, iterations) = parse_pkcs12_pbe_params(alg)?;
            let password = hash_password(password)?;
            let key = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 1, iterations, 5)?;
            let iv = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 2, iterations, 8)?;
            decrypt_rc2_cbc(&key, &iv, ciphertext, 40)
        }
        OID_P12_SHA_RC4_128 => {
            let (salt, iterations) = parse_pkcs12_pbe_params(alg)?;
            let password = hash_password(password)?;
            let key = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 1, iterations, 16)?;
            rc4(&key, ciphertext)
        }
        OID_P12_SHA_RC4_40 => {
            let (salt, iterations) = parse_pkcs12_pbe_params(alg)?;
            let password = hash_password(password)?;
            let key = pkcs12_kdf(HashAlg::Sha1, &password, &salt, 1, iterations, 5)?;
            rc4(&key, ciphertext)
        }
        OID_PBES2 => decrypt_pbes2(alg, password, ciphertext),
        OID_PBES1_MD5_DES | OID_PBES1_MD5_RC2 => {
            let (salt, iterations) = parse_pbes1_params(alg)?;
            let derived = pbkdf1(
                HashAlg::Md5,
                password.unwrap_or("").as_bytes(),
                &salt,
                iterations,
                16,
            )?;
            if alg.oid == OID_PBES1_MD5_DES {
                decrypt_des_cbc(&derived[..8], &derived[8..16], ciphertext)
            } else {
                decrypt_rc2_cbc(&derived[..8], &derived[8..16], ciphertext, 64)
            }
        }
        OID_PBES1_SHA1_DES | OID_PBES1_SHA1_RC2 => {
            let (salt, iterations) = parse_pbes1_params(alg)?;
            let derived = pbkdf1(
                HashAlg::Sha1,
                password.unwrap_or("").as_bytes(),
                &salt,
                iterations,
                16,
            )?;
            if alg.oid == OID_PBES1_SHA1_DES {
                decrypt_des_cbc(&derived[..8], &derived[8..16], ciphertext)
            } else {
                decrypt_rc2_cbc(&derived[..8], &derived[8..16], ciphertext, 64)
            }
        }
        other => Err(format!("unsupported PKCS#12 PBE algorithm {other}")),
    }
}

fn decrypt_pbes2(
    alg: &AlgId<'_>,
    password: Option<&str>,
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    let params = alg
        .parameters
        .ok_or_else(|| "PBES2 parameters are missing".to_string())?;
    if params.tag != 0x30 {
        return Err("PBES2 parameters must be a SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(params.value);
    let kdf_tlv = reader.read_tagged(0x30, "PBES2 keyDerivationFunc")?;
    let kdf = parse_algorithm(kdf_tlv)?;
    let scheme_tlv = reader.read_tagged(0x30, "PBES2 encryptionScheme")?;
    let scheme = parse_algorithm(scheme_tlv)?;
    reader.finish()?;
    if kdf.oid != OID_PBKDF2 {
        return Err(format!(
            "unsupported PBES2 key derivation function {}",
            kdf.oid
        ));
    }
    let (salt, iterations, key_length, prf) = parse_pbkdf2_params(&kdf)?;
    let (cipher_oid, iv, key_len, rc2_bits) = parse_pbes2_scheme(&scheme)?;
    if let Some(key_length) = key_length {
        if key_length as usize != key_len {
            return Err(format!(
                "PBKDF2 keyLength {key_length} does not match PBES2 cipher key length {key_len}"
            ));
        }
    }
    let password = password.unwrap_or("");
    let key = pbkdf2(prf, password.as_bytes(), &salt, iterations, key_len)?;
    if cipher_oid == OID_3DES_CBC {
        decrypt_3des_cbc(&key, iv, ciphertext)
    } else if cipher_oid.starts_with("2.16.840.1.101.3.4.1.") {
        decrypt_aes_cbc(&key, iv, ciphertext)
    } else {
        decrypt_rc2_cbc(&key, iv, ciphertext, rc2_bits)
    }
}

fn parse_pbkdf2_params(kdf: &AlgId<'_>) -> Result<(Vec<u8>, u32, Option<u32>, HashAlg), String> {
    let params = kdf
        .parameters
        .ok_or_else(|| "PBKDF2 parameters are missing".to_string())?;
    if params.tag != 0x30 {
        return Err("PBKDF2 parameters must be a SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(params.value);
    let salt_tlv = reader.read()?;
    if salt_tlv.tag != 0x04 {
        return Err("PBKDF2 salt sources other than OCTET STRING are not supported".to_string());
    }
    let iterations_tlv = reader.read_tagged(0x02, "PBKDF2 iterationCount")?;
    let iterations = parse_uint(&iterations_tlv, "PBKDF2 iterationCount")?;
    if iterations == 0 {
        return Err("PBKDF2 iterationCount must be at least 1".to_string());
    }
    let mut key_length = None;
    if !reader.is_empty() {
        let next = reader.read()?;
        if next.tag == 0x02 {
            key_length = Some(parse_uint(&next, "PBKDF2 keyLength")?);
        } else if next.tag == 0x30 {
            let prf = parse_algorithm(next)?;
            let hash = HashAlg::from_hmac_oid(&prf.oid)
                .ok_or_else(|| format!("unsupported PBKDF2 PRF {}", prf.oid))?;
            reader.finish()?;
            return Ok((salt_tlv.value.to_vec(), iterations, key_length, hash));
        } else {
            return Err("PKCS#12: unexpected field in PBKDF2 parameters".to_string());
        }
    }
    if !reader.is_empty() {
        let prf_tlv = reader.read_tagged(0x30, "PBKDF2 PRF")?;
        let prf = parse_algorithm(prf_tlv)?;
        let hash = HashAlg::from_hmac_oid(&prf.oid)
            .ok_or_else(|| format!("unsupported PBKDF2 PRF {}", prf.oid))?;
        reader.finish()?;
        Ok((salt_tlv.value.to_vec(), iterations, key_length, hash))
    } else {
        Ok((
            salt_tlv.value.to_vec(),
            iterations,
            key_length,
            HashAlg::Sha1,
        ))
    }
}

fn parse_pbes2_scheme<'a>(scheme: &AlgId<'a>) -> Result<(String, &'a [u8], usize, usize), String> {
    let params = scheme.parameters.ok_or_else(|| {
        format!(
            "PBES2 encryption scheme {} is missing parameters",
            scheme.oid
        )
    })?;
    match scheme.oid.as_str() {
        OID_AES128_CBC | OID_AES192_CBC | OID_AES256_CBC => {
            if params.tag != 0x04 || params.value.len() != 16 {
                return Err("PBES2 AES-CBC IV must be a 16-byte OCTET STRING".to_string());
            }
            let key_len = match scheme.oid.as_str() {
                OID_AES128_CBC => 16,
                OID_AES192_CBC => 24,
                _ => 32,
            };
            Ok((scheme.oid.clone(), params.value, key_len, 0))
        }
        OID_3DES_CBC => {
            if params.tag != 0x04 || params.value.len() != 8 {
                return Err("PBES2 DES-EDE3-CBC IV must be an 8-byte OCTET STRING".to_string());
            }
            Ok((scheme.oid.clone(), params.value, 24, 0))
        }
        "1.2.840.113549.3.2" => {
            let (iv, bits) = parse_rc2_cbc_parameter(params)?;
            let key_len = bits.div_ceil(8);
            Ok((scheme.oid.clone(), iv, key_len, bits))
        }
        other => Err(format!("unsupported PBES2 encryption scheme {other}")),
    }
}

fn parse_rc2_cbc_parameter(params: Tlv<'_>) -> Result<(&[u8], usize), String> {
    if params.tag != 0x30 {
        return Err("PBES2 RC2-CBC parameters must be a SEQUENCE".to_string());
    }
    let mut reader = TlvReader::new(params.value);
    let first = reader.read()?;
    let (bits, iv_tlv) = if first.tag == 0x02 {
        let version = parse_uint(&first, "RC2 parameter version")?;
        let bits = match version {
            160 => 40,
            120 => 64,
            58 => 128,
            other => {
                return Err(format!(
                    "unsupported RC2 parameter version {other} in PBES2"
                ))
            }
        };
        let iv_tlv = reader.read_tagged(0x04, "RC2 IV")?;
        (bits, iv_tlv)
    } else if first.tag == 0x04 {
        // Some encoders omit rc2ParameterVersion; treat it as 128-bit RC2.
        (128, first)
    } else {
        return Err("PKCS#12: unexpected field in RC2-CBC parameters".to_string());
    };
    reader.finish()?;
    if iv_tlv.value.len() != 8 {
        return Err("PBES2 RC2-CBC IV must be 8 bytes".to_string());
    }
    Ok((iv_tlv.value, bits))
}

fn pkcs12_kdf(
    hash: HashAlg,
    password: &[u8],
    salt: &[u8],
    id: u8,
    iterations: u32,
    out_len: usize,
) -> Result<Vec<u8>, String> {
    if iterations == 0 {
        return Err("PKCS#12 iteration count must be at least 1".to_string());
    }
    let v = hash.block_len();
    let repeat_to_block = |value: &[u8]| -> Vec<u8> {
        if value.is_empty() {
            return Vec::new();
        }
        let len = v * value.len().div_ceil(v);
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let take = (len - out.len()).min(value.len());
            out.extend_from_slice(&value[..take]);
        }
        out
    };
    let d = vec![id; v];
    let s = repeat_to_block(salt);
    let p = repeat_to_block(password);
    let mut i = Vec::with_capacity(s.len() + p.len());
    i.extend_from_slice(&s);
    i.extend_from_slice(&p);
    let mut out = Vec::with_capacity(out_len);
    while out.len() < out_len {
        let mut a = hash.digest_parts(&[&d, &i]);
        for _ in 1..iterations {
            a = hash.digest(&a);
        }
        let take = (out_len - out.len()).min(a.len());
        out.extend_from_slice(&a[..take]);
        if out.len() >= out_len {
            break;
        }
        let mut b = Vec::with_capacity(v);
        while b.len() < v {
            let take = (v - b.len()).min(a.len());
            b.extend_from_slice(&a[..take]);
        }
        for chunk in i.chunks_mut(v) {
            let mut carry = 1u16;
            for (byte, b_byte) in chunk.iter_mut().rev().zip(b.iter().rev()) {
                let sum = carry + *byte as u16 + *b_byte as u16;
                *byte = (sum & 0xff) as u8;
                carry = sum >> 8;
            }
        }
    }
    out.truncate(out_len);
    Ok(out)
}

fn pbkdf2(
    prf: HashAlg,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<Vec<u8>, String> {
    if iterations == 0 {
        return Err("PBKDF2 iteration count must be at least 1".to_string());
    }
    let hlen = prf.digest_len();
    let blocks = out_len.div_ceil(hlen);
    let mut out = Vec::with_capacity(blocks * hlen);
    for block in 1..=blocks {
        let index = u32::try_from(block).map_err(|_| "PBKDF2 output is too large".to_string())?;
        let mut message = Vec::with_capacity(salt.len() + 4);
        message.extend_from_slice(salt);
        message.extend_from_slice(&index.to_be_bytes());
        let mut u = prf.hmac(password, &message);
        let mut t = u.clone();
        for _ in 1..iterations {
            u = prf.hmac(password, &u);
            for (left, right) in t.iter_mut().zip(&u) {
                *left ^= *right;
            }
        }
        out.extend_from_slice(&t);
    }
    out.truncate(out_len);
    Ok(out)
}

fn pbkdf1(
    hash: HashAlg,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Result<Vec<u8>, String> {
    if iterations == 0 {
        return Err("PBES1 iteration count must be at least 1".to_string());
    }
    if out_len > hash.digest_len() {
        return Err("PBES1 derived key is longer than the digest".to_string());
    }
    let mut input = Vec::with_capacity(password.len() + salt.len());
    input.extend_from_slice(password);
    input.extend_from_slice(salt);
    let mut t = hash.digest(&input);
    for _ in 1..iterations {
        t = hash.digest(&t);
    }
    t.truncate(out_len);
    Ok(t)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right) {
        difference |= a ^ b;
    }
    difference == 0
}

fn unpad(data: &mut Vec<u8>, block_size: usize) -> Result<(), String> {
    let Some(&padding) = data.last() else {
        return Err("PKCS#12 ciphertext is empty".to_string());
    };
    let padding = padding as usize;
    if padding == 0 || padding > block_size || padding > data.len() {
        return Err("PKCS#12 decryption failed: incorrect password or corrupted data".to_string());
    }
    if !data[data.len() - padding..]
        .iter()
        .all(|byte| *byte as usize == padding)
    {
        return Err("PKCS#12 decryption failed: incorrect password or corrupted data".to_string());
    }
    data.truncate(data.len() - padding);
    Ok(())
}

fn decrypt_cbc<C>(key: &[u8], iv: &[u8], data: &[u8], block_size: usize) -> Result<Vec<u8>, String>
where
    C: BlockDecrypt + KeyInit,
{
    use des::cipher::Block;
    if iv.len() != block_size || !data.len().is_multiple_of(block_size) {
        return Err(format!(
            "PKCS#12 ciphertext is not aligned to a {block_size}-byte block"
        ));
    }
    let cipher = C::new_from_slice(key)
        .map_err(|_| format!("invalid key length {} for PKCS#12 cipher", key.len()))?;
    let mut out = Vec::with_capacity(data.len());
    let mut previous = iv.to_vec();
    for chunk in data.chunks_exact(block_size) {
        let mut block = Block::<C>::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for (index, byte) in block.iter().enumerate() {
            out.push(byte ^ previous[index]);
        }
        previous.copy_from_slice(chunk);
    }
    unpad(&mut out, block_size)?;
    Ok(out)
}

fn decrypt_aes_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    match key.len() {
        16 => decrypt_cbc::<aes::Aes128>(key, iv, data, 16),
        24 => decrypt_cbc::<aes::Aes192>(key, iv, data, 16),
        32 => decrypt_cbc::<aes::Aes256>(key, iv, data, 16),
        other => Err(format!(
            "AES-CBC key is {other} bytes, expected 16, 24 or 32"
        )),
    }
}

fn decrypt_3des_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    let key = match key.len() {
        16 => expand_2des_key(key),
        24 => key.to_vec(),
        other => {
            return Err(format!(
                "DES-EDE3-CBC key is {other} bytes, expected 16 or 24"
            ))
        }
    };
    decrypt_cbc::<des::TdesEde3>(&key, iv, data, 8)
}

fn expand_2des_key(key: &[u8]) -> Vec<u8> {
    let mut expanded = Vec::with_capacity(24);
    expanded.extend_from_slice(key);
    expanded.extend_from_slice(&key[..8.min(key.len())]);
    expanded
}

fn decrypt_des_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    decrypt_cbc::<des::Des>(key, iv, data, 8)
}

fn rc4(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if key.is_empty() {
        return Err("RC4 key is empty".to_string());
    }
    let mut state = [0u8; 256];
    for (index, byte) in state.iter_mut().enumerate() {
        *byte = index as u8;
    }
    let mut j = 0u8;
    for index in 0..256 {
        j = j
            .wrapping_add(state[index])
            .wrapping_add(key[index % key.len()]);
        state.swap(index, j as usize);
    }
    let mut i = 0u8;
    let mut j = 0u8;
    let mut out = Vec::with_capacity(data.len());
    for &byte in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(state[i as usize]);
        state.swap(i as usize, j as usize);
        let key_byte = state[(state[i as usize] as usize + state[j as usize] as usize) & 0xff];
        out.push(byte ^ key_byte);
    }
    Ok(out)
}

const RC2_PITABLE: [u8; 256] = [
    0xd9, 0x78, 0xf9, 0xc4, 0x19, 0xdd, 0xb5, 0xed, 0x28, 0xe9, 0xfd, 0x79, 0x4a, 0xa0, 0xd8, 0x9d,
    0xc6, 0x7e, 0x37, 0x83, 0x2b, 0x76, 0x53, 0x8e, 0x62, 0x4c, 0x64, 0x88, 0x44, 0x8b, 0xfb, 0xa2,
    0x17, 0x9a, 0x59, 0xf5, 0x87, 0xb3, 0x4f, 0x13, 0x61, 0x45, 0x6d, 0x8d, 0x09, 0x81, 0x7d, 0x32,
    0xbd, 0x8f, 0x40, 0xeb, 0x86, 0xb7, 0x7b, 0x0b, 0xf0, 0x95, 0x21, 0x22, 0x5c, 0x6b, 0x4e, 0x82,
    0x54, 0xd6, 0x65, 0x93, 0xce, 0x60, 0xb2, 0x1c, 0x73, 0x56, 0xc0, 0x14, 0xa7, 0x8c, 0xf1, 0xdc,
    0x12, 0x75, 0xca, 0x1f, 0x3b, 0xbe, 0xe4, 0xd1, 0x42, 0x3d, 0xd4, 0x30, 0xa3, 0x3c, 0xb6, 0x26,
    0x6f, 0xbf, 0x0e, 0xda, 0x46, 0x69, 0x07, 0x57, 0x27, 0xf2, 0x1d, 0x9b, 0xbc, 0x94, 0x43, 0x03,
    0xf8, 0x11, 0xc7, 0xf6, 0x90, 0xef, 0x3e, 0xe7, 0x06, 0xc3, 0xd5, 0x2f, 0xc8, 0x66, 0x1e, 0xd7,
    0x08, 0xe8, 0xea, 0xde, 0x80, 0x52, 0xee, 0xf7, 0x84, 0xaa, 0x72, 0xac, 0x35, 0x4d, 0x6a, 0x2a,
    0x96, 0x1a, 0xd2, 0x71, 0x5a, 0x15, 0x49, 0x74, 0x4b, 0x9f, 0xd0, 0x5e, 0x04, 0x18, 0xa4, 0xec,
    0xc2, 0xe0, 0x41, 0x6e, 0x0f, 0x51, 0xcb, 0xcc, 0x24, 0x91, 0xaf, 0x50, 0xa1, 0xf4, 0x70, 0x39,
    0x99, 0x7c, 0x3a, 0x85, 0x23, 0xb8, 0xb4, 0x7a, 0xfc, 0x02, 0x36, 0x5b, 0x25, 0x55, 0x97, 0x31,
    0x2d, 0x5d, 0xfa, 0x98, 0xe3, 0x8a, 0x92, 0xae, 0x05, 0xdf, 0x29, 0x10, 0x67, 0x6c, 0xba, 0xc9,
    0xd3, 0x00, 0xe6, 0xcf, 0xe1, 0x9e, 0xa8, 0x2c, 0x63, 0x16, 0x01, 0x3f, 0x58, 0xe2, 0x89, 0xa9,
    0x0d, 0x38, 0x34, 0x1b, 0xab, 0x33, 0xff, 0xb0, 0xbb, 0x48, 0x0c, 0x5f, 0xb9, 0xb1, 0xcd, 0x2e,
    0xc5, 0xf3, 0xdb, 0x47, 0xe5, 0xa5, 0x9c, 0x77, 0x0a, 0xa6, 0x20, 0x68, 0xfe, 0x7f, 0xc1, 0xad,
];

fn rc2_expand_key(key: &[u8], effective_bits: usize) -> Result<[u16; 64], String> {
    if key.is_empty() || key.len() > 128 {
        return Err("RC2 key length must be between 1 and 128 bytes".to_string());
    }
    if !(1..=1024).contains(&effective_bits) {
        return Err("RC2 effective key length must be between 1 and 1024 bits".to_string());
    }
    let key_len = key.len();
    let effective_bytes = effective_bits.div_ceil(8);
    let mask = 0xffu8 >> (8 * effective_bytes - effective_bits);
    let mut l = [0u8; 128];
    l[..key_len].copy_from_slice(key);
    for index in key_len..128 {
        l[index] = RC2_PITABLE[l[index - 1].wrapping_add(l[index - key_len]) as usize];
    }
    l[128 - effective_bytes] = RC2_PITABLE[(l[128 - effective_bytes] & mask) as usize];
    for index in (0..(128 - effective_bytes)).rev() {
        l[index] = RC2_PITABLE[(l[index + 1] ^ l[index + effective_bytes]) as usize];
    }
    let mut schedule = [0u16; 64];
    for (word, bytes) in schedule.iter_mut().zip(l.chunks_exact(2)) {
        *word = u16::from_le_bytes([bytes[0], bytes[1]]);
    }
    Ok(schedule)
}

fn rc2_rotate_right(value: u16, bits: u32) -> u16 {
    value.rotate_right(bits)
}

fn rc2_mix_function(a: u16, b: u16, c: u16) -> u32 {
    ((a & b) | (!a & c)) as u32
}

fn rc2_mix_decrypt_round(r: &mut [u16; 4], schedule: &[u16; 64], index: &mut usize) {
    *index -= 4;
    let base = *index;
    r[3] = rc2_rotate_right(r[3], 5).wrapping_sub(
        ((schedule[base + 3] as u32 + rc2_mix_function(r[2], r[1], r[0])) & 0xffff) as u16,
    );
    r[2] = rc2_rotate_right(r[2], 3).wrapping_sub(
        ((schedule[base + 2] as u32 + rc2_mix_function(r[1], r[0], r[3])) & 0xffff) as u16,
    );
    r[1] = rc2_rotate_right(r[1], 2).wrapping_sub(
        ((schedule[base + 1] as u32 + rc2_mix_function(r[0], r[3], r[2])) & 0xffff) as u16,
    );
    r[0] = rc2_rotate_right(r[0], 1).wrapping_sub(
        ((schedule[base] as u32 + rc2_mix_function(r[3], r[2], r[1])) & 0xffff) as u16,
    );
}

fn rc2_mash_decrypt(r: &mut [u16; 4], schedule: &[u16; 64]) {
    r[3] = r[3].wrapping_sub(schedule[(r[2] & 63) as usize]);
    r[2] = r[2].wrapping_sub(schedule[(r[1] & 63) as usize]);
    r[1] = r[1].wrapping_sub(schedule[(r[0] & 63) as usize]);
    r[0] = r[0].wrapping_sub(schedule[(r[3] & 63) as usize]);
}

fn rc2_decrypt_block(block: &[u8; 8], schedule: &[u16; 64]) -> [u8; 8] {
    let mut r = [0u16; 4];
    for (word, bytes) in r.iter_mut().zip(block.chunks_exact(2)) {
        *word = u16::from_le_bytes([bytes[0], bytes[1]]);
    }
    let mut index = 64usize;
    for _ in 0..5 {
        rc2_mix_decrypt_round(&mut r, schedule, &mut index);
    }
    rc2_mash_decrypt(&mut r, schedule);
    for _ in 0..6 {
        rc2_mix_decrypt_round(&mut r, schedule, &mut index);
    }
    rc2_mash_decrypt(&mut r, schedule);
    for _ in 0..5 {
        rc2_mix_decrypt_round(&mut r, schedule, &mut index);
    }
    let mut out = [0u8; 8];
    for (word, bytes) in r.iter().zip(out.chunks_exact_mut(2)) {
        let encoded = word.to_le_bytes();
        bytes[0] = encoded[0];
        bytes[1] = encoded[1];
    }
    out
}

fn decrypt_rc2_cbc(
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    effective_bits: usize,
) -> Result<Vec<u8>, String> {
    if iv.len() != 8 || !data.len().is_multiple_of(8) {
        return Err("RC2-CBC input is not 8-byte block aligned".to_string());
    }
    let schedule = rc2_expand_key(key, effective_bits)?;
    let mut out = Vec::with_capacity(data.len());
    let mut previous = [0u8; 8];
    previous.copy_from_slice(iv);
    for chunk in data.chunks_exact(8) {
        let mut block = [0u8; 8];
        block.copy_from_slice(chunk);
        let decrypted = rc2_decrypt_block(&block, &schedule);
        for (index, byte) in decrypted.iter().enumerate() {
            out.push(byte ^ previous[index]);
        }
        previous.copy_from_slice(chunk);
    }
    unpad(&mut out, 8)?;
    Ok(out)
}

fn choose_recipient(
    certificates: Vec<Certificate>,
    keys: Vec<PrivateKey>,
) -> Result<(Certificate, PrivateKey), String> {
    if keys.is_empty() {
        return Err(
            "PKCS#12 bundle has no private key (keyBag or pkcs8ShroudedKeyBag)".to_string(),
        );
    }
    if certificates.is_empty() {
        return Err("PKCS#12 bundle has no X.509 certificate (certBag)".to_string());
    }
    for key in keys {
        let public = key.to_public_key();
        for certificate in &certificates {
            let spki = certificate.tbs_certificate().subject_public_key_info();
            let Ok(cert_public) = PublicKey::from_pkcs1_der(spki.subject_public_key.raw_bytes())
            else {
                continue;
            };
            if cert_public == public {
                return Ok((certificate.clone(), key));
            }
        }
    }
    Err("PKCS#12 private key does not match any certificate in the bundle".to_string())
}

#[cfg(test)]
pub(super) fn unsupported_pbe_for_test(der: &[u8]) -> Result<Vec<u8>, String> {
    let mut reader = TlvReader::new(der);
    let tlv = reader.read()?;
    let alg = parse_algorithm(tlv)?;
    decrypt_pbe(&alg, None, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        let bytes = text.as_bytes();
        (0..bytes.len())
            .step_by(2)
            .map(|index| {
                u8::from_str_radix(std::str::from_utf8(&bytes[index..index + 2]).unwrap(), 16)
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn rc4_matches_classic_vectors() {
        let cases = [
            (
                b"Key".as_slice(),
                b"Plaintext".as_slice(),
                "bbf316e8d940af0ad3",
            ),
            (b"Wiki".as_slice(), b"pedia".as_slice(), "1021bf0420"),
            (
                b"Secret".as_slice(),
                b"Attack at dawn".as_slice(),
                "45a01f645fc35b383552544b9bf5",
            ),
        ];
        for (key, plaintext, ciphertext) in cases {
            assert_eq!(rc4(key, plaintext).expect("rc4"), hex(ciphertext));
        }
    }

    #[test]
    fn pbkdf2_hmac_sha1_matches_rfc_6070_vectors() {
        assert_eq!(
            pbkdf2(HashAlg::Sha1, b"password", b"salt", 1, 20).expect("pbkdf2"),
            hex("0c60c80f961f0e71f3a9b524af6012062fe037a6")
        );
        assert_eq!(
            pbkdf2(HashAlg::Sha1, b"password", b"salt", 2, 20).expect("pbkdf2"),
            hex("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957")
        );
    }

    #[test]
    fn rc2_decrypts_rfc_2268_vectors() {
        let vectors = [
            (
                "0000000000000000",
                "ebb773f993278eff",
                "0000000000000000",
                63,
            ),
            (
                "ffffffffffffffff",
                "278b27e42e2f0d49",
                "ffffffffffffffff",
                64,
            ),
            (
                "88bca90e90875a7f0f79c384627bafb2",
                "2269552ab0f85ca6",
                "0000000000000000",
                128,
            ),
            (
                "88bca90e90875a7f0f79c384627bafb216f80a6f85920584c42fceb0be255daf1e",
                "5b78d3a43dfff1f1",
                "0000000000000000",
                129,
            ),
        ];
        for (key, ciphertext, plaintext, bits) in vectors {
            let key = hex(key);
            let schedule = rc2_expand_key(&key, bits).expect("schedule");
            let mut block = [0u8; 8];
            block.copy_from_slice(&hex(ciphertext));
            let plain = rc2_decrypt_block(&block, &schedule);
            assert_eq!(plain, hex(plaintext).as_slice(), "RC2-{bits} vector failed");
        }
    }
}
