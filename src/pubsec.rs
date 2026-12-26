//! Adobe.PubSec CMS EnvelopedData unwrapping.
//!
//! A PDF that uses the public-key security handler stores one CMS
//! EnvelopedData blob per recipient in the /CF /Recipients array.  This module
//! parses that blob, matches a recipientInfo against a certificate and
//! decrypts the content-encryption key with the matching RSA private key.
//! Object/string decryption with the unwrapped key is the caller's job.

use cms::cert::CertificateChoices;
use cms::content_info::ContentInfo;
use cms::enveloped_data::{
    EnvelopedData, KeyAgreeRecipientIdentifier, KeyAgreeRecipientInfo, KeyTransRecipientInfo,
    OriginatorIdentifierOrKey, RecipientIdentifier, RecipientInfo,
};
use cms::spki::AlgorithmIdentifierOwned;
use der::asn1::{ObjectIdentifier, OctetString};
use der::{Any, Decode, Encode, EncodingRules, Sequence, SliceReader};
use p256::pkcs8::DecodePublicKey as _;
use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Oaep, PrivateKey};
use sha1::Sha1;
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};
use x509_cert::certificate::Certificate;

#[path = "pubsec_aead.rs"]
mod aead;
#[path = "pubsec_cms.rs"]
mod cms_extra;
#[cfg(test)]
#[path = "pubsec_crypto_tests.rs"]
mod crypto_tests;
#[path = "pubsec_p12.rs"]
mod p12;
#[path = "pubsec_recipients.rs"]
mod recipients;
pub use recipients::{
    unlock_pubsec_with_kek, unlock_pubsec_with_kek_id, unlock_pubsec_with_password_recipient,
    unwrap_enveloped_with_kek, unwrap_enveloped_with_kek_id,
    unwrap_enveloped_with_password_recipient,
};

/// id-envelopedData
const ID_ENVELOPED_DATA: &str = "1.2.840.113549.1.7.3";
/// rsaEncryption
const ID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const ID_RSAES_OAEP: &str = "1.2.840.113549.1.1.7";
const ID_MGF1: &str = "1.2.840.113549.1.1.8";
const ID_PSPECIFIED: &str = "1.2.840.113549.1.1.9";
const ID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const CURVE_P256: &str = "1.2.840.10045.3.1.7";
const CURVE_P384: &str = "1.3.132.0.34";
const CURVE_P521: &str = "1.3.132.0.35";
const OID_SHA1: &str = "1.3.14.3.2.26";
const OID_SHA224: &str = "2.16.840.1.101.3.4.2.4";
const OID_SHA256: &str = "2.16.840.1.101.3.4.2.1";
const OID_SHA384: &str = "2.16.840.1.101.3.4.2.2";
const OID_SHA512: &str = "2.16.840.1.101.3.4.2.3";
const OID_AES128_WRAP: &str = "2.16.840.1.101.3.4.1.5";
const OID_AES192_WRAP: &str = "2.16.840.1.101.3.4.1.25";
const OID_AES256_WRAP: &str = "2.16.840.1.101.3.4.1.45";
const OID_AES128_WRAP_PAD: &str = "2.16.840.1.101.3.4.1.8";
const OID_AES192_WRAP_PAD: &str = "2.16.840.1.101.3.4.1.28";
const OID_AES256_WRAP_PAD: &str = "2.16.840.1.101.3.4.1.48";
const OID_CMS3DES_WRAP: &str = "1.2.840.113549.1.9.16.3.6";
const OID_CMS_RC2_WRAP: &str = "1.2.840.113549.1.9.16.3.7";

/// The private key held by one PubSec recipient.
#[derive(Clone, Debug)]
pub(crate) enum RecipientKey {
    Rsa(PrivateKey),
    P256(p256::SecretKey),
    P384(p384::SecretKey),
    P521(p521::SecretKey),
}

impl RecipientKey {
    fn matches_certificate(&self, certificate: &Certificate) -> bool {
        let spki = certificate.tbs_certificate().subject_public_key_info();
        let raw = spki.subject_public_key.raw_bytes();
        match self {
            Self::Rsa(key) => rsa::PublicKey::from_pkcs1_der(raw)
                .is_ok_and(|candidate| candidate == key.to_public_key()),
            Self::P256(key) => spki
                .to_der()
                .ok()
                .and_then(|der| p256::PublicKey::from_public_key_der(&der).ok())
                .is_some_and(|public| public == key.public_key()),
            Self::P384(key) => spki
                .to_der()
                .ok()
                .and_then(|der| p384::PublicKey::from_public_key_der(&der).ok())
                .is_some_and(|public| public == key.public_key()),
            Self::P521(key) => spki
                .to_der()
                .ok()
                .and_then(|der| p521::PublicKey::from_public_key_der(&der).ok())
                .is_some_and(|public| public == key.public_key()),
        }
    }
}

/// One recipient certificate and its RSA or EC private key.
#[derive(Clone, Debug)]
pub struct PubSecRecipient {
    certificate: Certificate,
    key: RecipientKey,
}

/// The content-encryption key recovered from one EnvelopedData blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvelopedContent {
    /// The unwrapped file/content-encryption key.
    pub key: Vec<u8>,
    /// OID of the content-encryption algorithm (for example aes128-CBC).
    pub algorithm: String,
    /// CBC IV from the content-encryption AlgorithmIdentifier parameters.
    pub iv: Option<Vec<u8>>,
    /// Enveloped payload when the blob carries one (some generators wrap the
    /// file key inside a second symmetric layer instead of using the unwrapped
    /// key directly).
    pub encrypted_content: Option<Vec<u8>>,
    /// Effective RC2 key bits for RC2-CBC, or the ICV length for AES-GCM/AES-CCM.
    pub rc2_bits: Option<usize>,
}

impl EnvelopedContent {
    /// Decrypt the enveloped payload with this blob's own content key and IV.
    /// The FRC fixture wraps the AESV2 file key in DES-EDE3-CBC, so the result
    /// is the 16-byte key the security handler needs.
    pub fn decrypt_payload(&self) -> Result<Option<Vec<u8>>, String> {
        let Some(payload) = &self.encrypted_content else {
            return Ok(None);
        };
        if aead::classify(&self.algorithm).is_some() {
            let nonce = self
                .iv
                .as_deref()
                .ok_or_else(|| "AEAD content nonce is missing".to_string())?;
            return aead::decrypt(
                &self.algorithm,
                &self.key,
                nonce,
                self.rc2_bits.unwrap_or(12),
                payload,
            )
            .map(Some);
        }
        let iv = if self.algorithm == "1.2.840.113549.3.4" {
            &[][..]
        } else {
            self.iv
                .as_deref()
                .ok_or_else(|| "content encryption IV is missing".to_string())?
        };
        match self.algorithm.as_str() {
            "1.2.840.113549.3.7" => decrypt_cbc_3des(&self.key, iv, payload).map(Some),
            "2.16.840.1.101.3.4.1.2" => decrypt_cbc_aes(&self.key, iv, payload, 16).map(Some),
            "2.16.840.1.101.3.4.1.22" => decrypt_cbc_aes(&self.key, iv, payload, 24).map(Some),
            "2.16.840.1.101.3.4.1.42" => decrypt_cbc_aes(&self.key, iv, payload, 32).map(Some),
            "1.2.392.200011.61.1.1.1.2" => decrypt_cbc_camellia(&self.key, iv, payload, 16).map(Some),
            "1.2.392.200011.61.1.1.1.3" => decrypt_cbc_camellia(&self.key, iv, payload, 24).map(Some),
            "1.2.392.200011.61.1.1.1.4" => decrypt_cbc_camellia(&self.key, iv, payload, 32).map(Some),
            "1.2.840.113549.3.2" => {
                p12::decrypt_rc2_cbc(&self.key, iv, payload, self.rc2_bits.unwrap_or(128)).map(Some)
            }
            "1.2.840.113549.3.4" => p12::rc4(&self.key, payload).map(Some),
            other => Err(aead::unsupported_content_algorithm_error(other)),
        }
    }
}

fn decrypt_cbc_3des(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    use des::cipher::{BlockDecrypt, KeyInit};
    if iv.len() != 8 || data.len() % 8 != 0 {
        return Err("DES-EDE3 input is not block aligned".to_string());
    }
    let cipher = des::TdesEde3::new_from_slice(key).map_err(|error| error.to_string())?;
    let mut previous = [0u8; 8];
    previous.copy_from_slice(iv);
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(8) {
        let mut block = [0u8; 8];
        block.copy_from_slice(chunk);
        cipher.decrypt_block((&mut block).into());
        for (index, byte) in block.iter().enumerate() {
            out.push(byte ^ previous[index]);
        }
        previous.copy_from_slice(chunk);
    }
    let pad = *out.last().ok_or("empty DES-EDE3 payload")? as usize;
    if pad == 0
        || pad > 8
        || out.len() < pad
        || !out[out.len() - pad..].iter().all(|b| *b as usize == pad)
    {
        return Err("invalid DES-EDE3 padding".to_string());
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

fn decrypt_cbc_camellia(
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

fn decrypt_cbc_aes(key: &[u8], iv: &[u8], data: &[u8], key_len: usize) -> Result<Vec<u8>, String> {
    use torcular_syntax::lopdf::encryption::crypt_filters::{
        Aes128CryptFilter, Aes256CryptFilter, CryptFilter,
    };
    if iv.len() != 16 {
        return Err(format!(
            "AES-CBC content IV is {} bytes, expected 16",
            iv.len()
        ));
    }
    if key.len() != key_len {
        return Err(format!(
            "AES-{}-CBC content key is {} bytes, expected {}",
            key_len * 8,
            key.len(),
            key_len
        ));
    }
    if data.len() % 16 != 0 {
        return Err("AES-CBC input is not block aligned".to_string());
    }
    if data.is_empty() {
        return Ok(Vec::new());
    }
    // lopdf's AES crypt filters expect the IV prefixed to the CBC ciphertext
    // and remove PKCS#7 padding, matching the CMS content-encryption layout.
    let mut ciphertext = Vec::with_capacity(16 + data.len());
    ciphertext.extend_from_slice(iv);
    ciphertext.extend_from_slice(data);
    if key_len == 24 {
        return p12::decrypt_aes_cbc(key, iv, data)
            .map_err(|error| format!("AES-CBC payload decryption failed: {error}"));
    }
    let filter: &dyn CryptFilter = if key_len == 16 {
        &Aes128CryptFilter
    } else {
        &Aes256CryptFilter
    };
    filter
        .decrypt(key, &ciphertext)
        .map_err(|error| format!("AES-CBC payload decryption failed: {error}"))
}

/// Unwrap the file key of a PDF from its /Recipients blobs using the PEM
/// bundle supplied by the host.
pub fn unlock_pubsec(file: &torcular_syntax::PdfFile, pem: &str) -> Result<Vec<u8>, String> {
    let recipient = PubSecRecipient::from_pem(pem)?;
    recipient.unlock(file)
}

/// Unwrap the file key of a PDF using a PEM or PKCS#12 bundle read as bytes.
/// `password` applies to password-protected PKCS#12 bundles and is ignored
/// for PEM bundles.
pub fn unlock_pubsec_with_password(
    file: &torcular_syntax::PdfFile,
    bundle: &[u8],
    password: Option<&str>,
) -> Result<Vec<u8>, String> {
    let recipient = PubSecRecipient::from_bundle_with_password(bundle, password)?;
    recipient.unlock(file)
}

/// Unwrap a PDF file key from a PEM or PKCS#12 bundle, supplying the external
/// recipient key material needed when the PKCS#12 authSafe is id-envelopedData.
pub fn unlock_pubsec_with_recipient(
    file: &torcular_syntax::PdfFile,
    bundle: &[u8],
    password: Option<&str>,
    recipient: &PubSecRecipient,
) -> Result<Vec<u8>, String> {
    let recipient = PubSecRecipient::from_bundle_with_recipient(bundle, password, recipient)?;
    recipient.unlock(file)
}

impl PubSecRecipient {
    /// Parse a PEM bundle containing one certificate and one private key
    /// (PKCS#8, PKCS#1, SEC1 or an encrypted PEM key).
    pub fn from_pem(pem: &str) -> Result<Self, String> {
        Self::from_pem_with_password(pem, None)
    }

    /// Parse a PEM bundle.  `password` decrypts a PKCS#8 EncryptedPrivateKeyInfo
    /// (`ENCRYPTED PRIVATE KEY`) or a legacy `Proc-Type: 4,ENCRYPTED` /
    /// `DEK-Info` PEM key.
    pub fn from_pem_with_password(pem: &str, password: Option<&str>) -> Result<Self, String> {
        use x509_cert::der::DecodePem;

        if !pem.contains("-----BEGIN ") {
            return Err(
                "key bundle is not PEM; pass PKCS#12/PFX data as bytes, or convert it to PEM with `openssl pkcs12 -legacy -nodes -in bundle.pfx -out bundle.pem`"
                    .to_string(),
            );
        }
        let mut certificate = None;
        let mut key_block: Option<(String, String)> = None;
        let mut rest = pem;
        while let Some(begin) = rest.find("-----BEGIN ") {
            let block = &rest[begin..];
            let label_text = &block["-----BEGIN ".len()..];
            let Some(label_end) = label_text.find("-----") else {
                rest = &block["-----BEGIN ".len()..];
                continue;
            };
            let label = &label_text[..label_end];
            if label == "CERTIFICATE" {
                let marker = "-----END CERTIFICATE-----";
                let end = block.find(marker).ok_or("unterminated certificate")? + marker.len();
                certificate = Some(
                    Certificate::from_pem(block[..end].as_bytes())
                        .map_err(|error| error.to_string())?,
                );
                rest = &block[end..];
                continue;
            }
            if matches!(
                label,
                "PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY" | "ENCRYPTED PRIVATE KEY"
            ) {
                let marker = match label {
                    "PRIVATE KEY" => "-----END PRIVATE KEY-----",
                    "RSA PRIVATE KEY" => "-----END RSA PRIVATE KEY-----",
                    "EC PRIVATE KEY" => "-----END EC PRIVATE KEY-----",
                    _ => "-----END ENCRYPTED PRIVATE KEY-----",
                };
                let end =
                    block.find(marker).ok_or("unterminated private key block")? + marker.len();
                key_block = Some((label.to_string(), block[..end].to_string()));
                rest = &block[end..];
                continue;
            }
            rest = &block["-----BEGIN ".len()..];
        }
        let certificate = certificate.ok_or("PEM bundle has no certificate")?;
        let (label, raw) = key_block
            .ok_or("PEM bundle has no private key (PKCS#8, PKCS#1, SEC1 or encrypted PEM)")?;
        let (headers, der) = parse_pem_content(&label, &raw)?;
        let key = decode_key_pem_block(&label, &headers, &der, password)?;
        if !key.matches_certificate(&certificate) {
            return Err("PEM private key does not match the certificate".to_string());
        }
        Ok(Self { certificate, key })
    }

    /// Parse a PEM or PKCS#12 bundle encoded as bytes.  PKCS#12 bundles are
    /// treated as unencrypted or protected by an empty password.
    pub fn from_bundle(bundle: &[u8]) -> Result<Self, String> {
        Self::from_bundle_with_password(bundle, None)
    }

    /// Parse a PEM or PKCS#12 bundle encoded as bytes.  `password` protects a
    /// PKCS#12 bundle or an encrypted PEM private key; `None` tries the empty
    /// password for PKCS#12 and requires an explicit password for encrypted
    /// PEM keys.
    pub fn from_bundle_with_password(
        bundle: &[u8],
        password: Option<&str>,
    ) -> Result<Self, String> {
        if bundle.first() == Some(&0x30) {
            return Self::from_pkcs12(bundle, password);
        }
        if let Ok(text) = std::str::from_utf8(bundle) {
            if text.contains("-----BEGIN ") {
                return Self::from_pem_with_password(text, password);
            }
            if text.trim().is_empty() {
                return Err("key bundle is empty".to_string());
            }
            return Err(
                "key bundle is not PEM or PKCS#12 (expected a PEM block or a DER PFX SEQUENCE)"
                    .to_string(),
            );
        }
        Err("key bundle is not PEM or PKCS#12 (DER PFX must start with a SEQUENCE tag)".to_string())
    }

    /// Parse a password-protected or unencrypted PKCS#12/PFX bundle.
    pub fn from_pkcs12(bytes: &[u8], password: Option<&str>) -> Result<Self, String> {
        let (certificate, key) = p12::parse_pkcs12(bytes, password, None)?;
        Ok(Self { certificate, key })
    }

    /// Parse a PKCS#12/PFX bundle whose authSafe may be id-envelopedData,
    /// using `recipient` to decrypt the outer recipient envelope.
    pub fn from_bundle_with_recipient(
        bundle: &[u8],
        password: Option<&str>,
        recipient: &PubSecRecipient,
    ) -> Result<Self, String> {
        if bundle.first() == Some(&0x30) {
            return Self::from_pkcs12_with_recipient(bundle, password, recipient);
        }
        if let Ok(text) = std::str::from_utf8(bundle) {
            if text.contains("-----BEGIN ") {
                return Self::from_pem_with_password(text, password);
            }
            if text.trim().is_empty() {
                return Err("key bundle is empty".to_string());
            }
            return Err(
                "key bundle is not PEM or PKCS#12 (expected a PEM block or a DER PFX SEQUENCE)"
                    .to_string(),
            );
        }
        Err("key bundle is not PEM or PKCS#12 (DER PFX must start with a SEQUENCE tag)".to_string())
    }

    /// Parse a password-protected or unencrypted PKCS#12/PFX bundle whose
    /// authSafe may be id-envelopedData, using `recipient` for the outer envelope.
    pub fn from_pkcs12_with_recipient(
        bytes: &[u8],
        password: Option<&str>,
        recipient: &PubSecRecipient,
    ) -> Result<Self, String> {
        let (certificate, key) = p12::parse_pkcs12(bytes, password, Some(recipient))?;
        Ok(Self { certificate, key })
    }

    /// Unwrap the file key of a PDF from its /Recipients blobs using this
    /// recipient.
    pub fn unlock(&self, file: &torcular_syntax::PdfFile) -> Result<Vec<u8>, String> {
        recipients::unlock_pubsec_with_blobs(
            file,
            |cms| self.unwrap(cms),
            "no /Recipients entry matches the supplied key",
        )
    }

    pub fn certificate(&self) -> &Certificate {
        &self.certificate
    }

    /// Parse `cms` as CMS EnvelopedData and unwrap the content key for this
    /// recipient.
    pub fn unwrap(&self, cms: &[u8]) -> Result<EnvelopedContent, String> {
        let info = parse_content_info(cms)?;
        if info.content_type.to_string() != ID_ENVELOPED_DATA {
            return Err(format!("CMS content type {}", info.content_type));
        }
        let enveloped = parse_enveloped_data(&info.content)?;
        let mut unsupported_recipient_kind: Option<String> = None;
        for recipient in enveloped.recip_infos.0.iter() {
            match recipient {
                RecipientInfo::Ktri(info) => {
                    if !self.matches(&info.rid) {
                        continue;
                    }
                    let key = self.unwrap_ktri(info)?;
                    return enveloped_content(&enveloped, key);
                }
                RecipientInfo::Kari(kari) => {
                    if let Some(key) = self.unwrap_kari(kari, &enveloped)? {
                        return enveloped_content(&enveloped, key);
                    }
                }
                RecipientInfo::Kekri(_) => {
                    unsupported_recipient_kind
                        .get_or_insert_with(|| "KEKRecipientInfo".to_string());
                }
                RecipientInfo::Pwri(_) => {
                    unsupported_recipient_kind
                        .get_or_insert_with(|| "PasswordRecipientInfo".to_string());
                }
                RecipientInfo::Ori(ori) => {
                    unsupported_recipient_kind.get_or_insert_with(|| {
                        format!("OtherRecipientInfo (oriType {})", ori.ori_type)
                    });
                }
            }
        }
        if let Some(kind) = unsupported_recipient_kind {
            return Err(format!(
                "no recipientInfo matches the supplied certificate (encountered unsupported {kind})"
            ));
        }
        Err("no recipientInfo matches the supplied certificate".to_string())
    }

    fn unwrap_ktri(&self, info: &KeyTransRecipientInfo) -> Result<Vec<u8>, String> {
        let oid = info.key_enc_alg.oid.to_string();
        if oid == ID_RSA_ENCRYPTION {
            return match &self.key {
                RecipientKey::Rsa(key) => key
                    .pkcs1v15_decrypt(info.enc_key.as_bytes())
                    .map_err(|error| format!("RSA unwrap failed: {error}")),
                _ => Err("rsaEncryption recipientInfo requires an RSA private key".to_string()),
            };
        }
        if oid == ID_RSAES_OAEP {
            return match &self.key {
                RecipientKey::Rsa(key) => {
                    decrypt_rsa_oaep(key, &info.key_enc_alg, info.enc_key.as_bytes())
                }
                _ => Err("rsaesOaep recipientInfo requires an RSA private key".to_string()),
            };
        }
        if oid == cms_extra::ID_RSA_KEM {
            return match &self.key {
                RecipientKey::Rsa(key) => cms_extra::unwrap_rsa_kem(key, info),
                _ => Err("id-rsa-kem recipientInfo requires an RSA private key".to_string()),
            };
        }
        Err(format!("unsupported key transport algorithm {oid}"))
    }

    fn unwrap_kari(
        &self,
        kari: &KeyAgreeRecipientInfo,
        enveloped: &EnvelopedData,
    ) -> Result<Option<Vec<u8>>, String> {
        for recipient_key in &kari.recipient_enc_keys {
            if !self.matches_key_agree_rid(&recipient_key.rid) {
                continue;
            }
            let algorithm_oid = kari.key_enc_alg.oid.to_string();
            let Some(scheme) = cms_extra::key_agreement_scheme(&algorithm_oid) else {
                return Err(unsupported_key_agreement_error(&algorithm_oid));
            };
            let curve = match &self.key {
                RecipientKey::P256(_) => EcCurve::P256,
                RecipientKey::P384(_) => EcCurve::P384,
                RecipientKey::P521(_) => EcCurve::P521,
                RecipientKey::Rsa(_) => {
                    return Err(key_agreement_requires_ec_error(&algorithm_oid));
                }
            };
            let parameters = kari
                .key_enc_alg
                .parameters
                .as_ref()
                .ok_or_else(|| missing_key_wrap_parameters_error(&algorithm_oid))?;
            let wrap_der = parameters.to_der().map_err(|error| error.to_string())?;
            let wrap_algorithm = AlgorithmIdentifierOwned::from_der(&wrap_der)
                .map_err(invalid_key_wrap_parameters_error)?;
            let (wrap_kind, kek_bits) = parse_key_wrap_algorithm(&wrap_algorithm)?;
            let originator = resolve_originator_public_key(&kari.originator, enveloped, curve)?;
            let (hash, shared, ukm_bytes) = match scheme {
                cms_extra::KeyAgreementScheme::Ecdh(hash) => {
                    let shared = ecdh_shared_secret(&self.key, &originator)?;
                    let ukm = kari.ukm.as_ref().map(|value| value.as_bytes().to_vec());
                    (hash, shared, ukm)
                }
                cms_extra::KeyAgreementScheme::Mqv(hash) => {
                    let ukm = kari
                        .ukm
                        .as_ref()
                        .ok_or("MQV key agreement requires ukm containing MQVuserKeyingMaterial")?;
                    let (ephemeral, added) = cms_extra::parse_mqv_ukm(curve, ukm.as_bytes())?;
                    let shared = cms_extra::mqv_shared_secret(&self.key, &originator, &ephemeral)?;
                    (hash, shared, added)
                }
            };
            let wrap_encoded = wrap_algorithm.to_der().map_err(|error| error.to_string())?;
            let shared_info = ecc_cms_shared_info(&wrap_encoded, ukm_bytes.as_deref(), kek_bits)?;
            let kek = x963_kdf(hash, &shared, (kek_bits / 8) as usize, &shared_info);
            let cek = unwrap_cek(&wrap_kind, &kek, recipient_key.enc_key.as_bytes())?;
            return Ok(Some(cek));
        }
        Ok(None)
    }

    fn matches(&self, rid: &RecipientIdentifier) -> bool {
        let tbs = self.certificate.tbs_certificate();
        match rid {
            RecipientIdentifier::IssuerAndSerialNumber(ias) => {
                ias.serial_number == *tbs.serial_number() && ias.issuer == *tbs.issuer()
            }
            RecipientIdentifier::SubjectKeyIdentifier(ski) => {
                subject_key_identifier(&self.certificate)
                    .is_some_and(|value| value == ski.0.as_bytes())
            }
        }
    }

    fn matches_key_agree_rid(&self, rid: &KeyAgreeRecipientIdentifier) -> bool {
        let tbs = self.certificate.tbs_certificate();
        match rid {
            KeyAgreeRecipientIdentifier::IssuerAndSerialNumber(ias) => {
                ias.serial_number == *tbs.serial_number() && ias.issuer == *tbs.issuer()
            }
            KeyAgreeRecipientIdentifier::RKeyId(rkey) => subject_key_identifier(&self.certificate)
                .is_some_and(|value| value == rkey.subject_key_identifier.0.as_bytes()),
        }
    }
}
fn parse_recipient_key_der(der: &[u8]) -> Result<RecipientKey, String> {
    if let Ok(key) = PrivateKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::Rsa(key));
    }
    if let Ok(key) = PrivateKey::from_pkcs1_der(der) {
        return Ok(RecipientKey::Rsa(key));
    }
    if let Ok(key) = p256::SecretKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::P256(key));
    }
    if let Ok(key) = p384::SecretKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::P384(key));
    }
    if let Ok(key) = p521::SecretKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::P521(key));
    }
    if let Ok(key) = p256::SecretKey::from_sec1_der(der) {
        return Ok(RecipientKey::P256(key));
    }
    if let Ok(key) = p384::SecretKey::from_sec1_der(der) {
        return Ok(RecipientKey::P384(key));
    }
    if let Ok(key) = p521::SecretKey::from_sec1_der(der) {
        return Ok(RecipientKey::P521(key));
    }
    if let Some(curve) = cms_extra::ec_private_key_curve_oid(der) {
        return Err(format!(
            "unsupported EC curve {}; supported curves are P-256, P-384 and P-521",
            cms_extra::curve_label(&curve)
        ));
    }
    Err(
        "private key is not a supported RSA, P-256, P-384 or P-521 key (PKCS#8, PKCS#1 or SEC1)"
            .to_string(),
    )
}

#[cold]
fn invalid_key_wrap_parameters_error(error: der::Error) -> String {
    format!("invalid KeyWrapAlgorithm parameters: {error}")
}

fn parse_pem_content(label: &str, raw: &str) -> Result<(Vec<(String, String)>, Vec<u8>), String> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let start = raw
        .find(&begin)
        .ok_or_else(|| format!("missing {label} PEM header"))?
        + begin.len();
    let stop = raw
        .rfind(&end)
        .ok_or_else(|| format!("missing {label} PEM footer"))?;
    if stop < start {
        return Err(format!("malformed {label} PEM block"));
    }
    let mut headers = Vec::new();
    let mut body = String::new();
    let mut in_headers = true;
    let inner = raw[start..stop].trim_start_matches(['\r', '\n']);
    for line in inner.lines() {
        let line = line.trim_end_matches('\r');
        if in_headers {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                in_headers = false;
                continue;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
                continue;
            }
            in_headers = false;
        }
        body.push_str(line.trim());
    }
    let der = decode_pem_base64(&body)?;
    Ok((headers, der))
}

fn decode_pem_base64(body: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut padding = 0usize;
    let mut count = 0usize;
    for byte in body.bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padding += 1;
            count += 1;
            continue;
        }
        if padding > 0 {
            return Err("invalid PEM base64 padding".to_string());
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("invalid PEM base64 character".to_string()),
        };
        count += 1;
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1u32 << bits) - 1;
        }
    }
    if !count.is_multiple_of(4) || padding > 2 {
        return Err("invalid PEM base64 length or padding".to_string());
    }
    if bits >= 6 || (bits > 0 && buffer != 0) {
        return Err("invalid PEM base64 padding bits".to_string());
    }
    Ok(out)
}

fn decode_key_pem_block(
    label: &str,
    headers: &[(String, String)],
    der: &[u8],
    password: Option<&str>,
) -> Result<RecipientKey, String> {
    if label == "ENCRYPTED PRIVATE KEY" {
        let plain = p12::decrypt_encrypted_private_key_info_der(der, password)?;
        return parse_recipient_key_der(&plain);
    }
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let proc_type = header("proc-type");
    let dek_info = header("dek-info");
    let proc_encrypted = match proc_type {
        Some(value) => {
            let upper = value.trim().to_ascii_uppercase();
            if upper.is_empty() {
                false
            } else if upper.starts_with("4,")
                && upper.split(',').nth(1).map(str::trim) == Some("ENCRYPTED")
            {
                true
            } else {
                return Err(format!("unsupported PEM Proc-Type header {value}"));
            }
        }
        None => false,
    };
    if proc_encrypted || dek_info.is_some() {
        if !proc_encrypted {
            return Err("PEM DEK-Info header requires Proc-Type: 4,ENCRYPTED".to_string());
        }
        let dek = dek_info.ok_or("encrypted PEM private key is missing DEK-Info header")?;
        let (cipher, iv_hex) = dek.split_once(',').ok_or("malformed PEM DEK-Info header")?;
        let plain = p12::decrypt_legacy_pem_der(cipher.trim(), iv_hex.trim(), der, password)?;
        return parse_recipient_key_der(&plain);
    }
    parse_recipient_key_der(der)
}

#[cold]
fn unsupported_key_agreement_error(algorithm_oid: &str) -> String {
    format!("unsupported key agreement algorithm {algorithm_oid}")
}

#[cold]
fn key_agreement_requires_ec_error(algorithm_oid: &str) -> String {
    format!("key agreement algorithm {algorithm_oid} requires an EC private key")
}

#[cold]
fn missing_key_wrap_parameters_error(algorithm_oid: &str) -> String {
    format!("key agreement algorithm {algorithm_oid} is missing KeyWrapAlgorithm parameters")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DigestAlgorithm {
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

impl DigestAlgorithm {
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
            Self::Sha1 => run!(Sha1),
            Self::Sha224 => run!(Sha224),
            Self::Sha256 => run!(Sha256),
            Self::Sha384 => run!(Sha384),
            Self::Sha512 => run!(Sha512),
        }
    }
}

#[derive(Clone, Debug, Sequence)]
struct RsaesOaepParams {
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    hash_func: Option<AlgorithmIdentifierOwned>,
    #[asn1(context_specific = "1", tag_mode = "EXPLICIT", optional = "true")]
    mask_gen_func: Option<AlgorithmIdentifierOwned>,
    #[asn1(context_specific = "2", tag_mode = "EXPLICIT", optional = "true")]
    p_source_func: Option<AlgorithmIdentifierOwned>,
}

fn digest_from_algorithm(
    algorithm: &AlgorithmIdentifierOwned,
    label: &str,
) -> Result<DigestAlgorithm, String> {
    let oid = algorithm.oid.to_string();
    DigestAlgorithm::from_oid(&oid)
        .ok_or_else(|| format!("unsupported RSAES-OAEP {label} hash algorithm {oid}"))
}

fn parse_rsa_oaep_parameters(
    algorithm: &AlgorithmIdentifierOwned,
) -> Result<(DigestAlgorithm, DigestAlgorithm, Vec<u8>), String> {
    let mut hash = DigestAlgorithm::Sha1;
    let mut mgf_hash = DigestAlgorithm::Sha1;
    let mut label = Vec::new();
    let Some(parameters) = algorithm.parameters.as_ref() else {
        return Ok((hash, mgf_hash, label));
    };
    if parameters.is_null() {
        return Ok((hash, mgf_hash, label));
    }
    let encoded = parameters
        .to_der()
        .map_err(|error| format!("RSAES-OAEP parameters DER: {error}"))?;
    let parsed = RsaesOaepParams::from_der(&encoded)
        .map_err(|error| format!("RSAES-OAEP parameters: {error}"))?;
    if let Some(algorithm) = parsed.hash_func {
        hash = digest_from_algorithm(&algorithm, "hash")?;
    }
    if let Some(algorithm) = parsed.mask_gen_func {
        if algorithm.oid.to_string() != ID_MGF1 {
            return Err(format!(
                "unsupported RSAES-OAEP mask generation function {}",
                algorithm.oid
            ));
        }
        let parameters = algorithm
            .parameters
            .as_ref()
            .ok_or("RSAES-OAEP MGF1 hash parameters are missing")?;
        let encoded = parameters
            .to_der()
            .map_err(|error| format!("RSAES-OAEP MGF1 parameters DER: {error}"))?;
        let hash_algorithm = AlgorithmIdentifierOwned::from_der(&encoded)
            .map_err(|error| format!("RSAES-OAEP MGF1 hash parameters: {error}"))?;
        mgf_hash = digest_from_algorithm(&hash_algorithm, "MGF1")?;
    }
    if let Some(algorithm) = parsed.p_source_func {
        if algorithm.oid.to_string() != ID_PSPECIFIED {
            return Err(format!(
                "unsupported RSAES-OAEP pSourceAlgorithm {}",
                algorithm.oid
            ));
        }
        let parameters = algorithm
            .parameters
            .as_ref()
            .ok_or("RSAES-OAEP pSpecified parameters are missing")?;
        let value = parameters
            .decode_as::<OctetString>()
            .map_err(|error| format!("RSAES-OAEP pSpecified label: {error}"))?;
        label = value.as_bytes().to_vec();
    }
    Ok((hash, mgf_hash, label))
}

fn oaep_decrypt_typed<D, M>(
    key: &PrivateKey,
    label: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String>
where
    D: Digest + sha2::digest::FixedOutputReset,
    M: Digest + sha2::digest::FixedOutputReset,
{
    let padding = if label.is_empty() {
        Oaep::<D, M>::new_with_mgf_hash()
    } else {
        Oaep::<D, M>::new_with_mgf_hash_and_label(label.to_vec())
    };
    key.decrypt(padding, ciphertext)
        .map_err(|error| format!("RSA-OAEP unwrap failed: {error}"))
}

fn decrypt_rsa_oaep(
    key: &PrivateKey,
    algorithm: &AlgorithmIdentifierOwned,
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    let (hash, mgf_hash, label) = parse_rsa_oaep_parameters(algorithm)?;
    macro_rules! with_mgf {
        ($digest:ty) => {
            match mgf_hash {
                DigestAlgorithm::Sha1 => {
                    oaep_decrypt_typed::<$digest, Sha1>(key, &label, ciphertext)
                }
                DigestAlgorithm::Sha224 => {
                    oaep_decrypt_typed::<$digest, Sha224>(key, &label, ciphertext)
                }
                DigestAlgorithm::Sha256 => {
                    oaep_decrypt_typed::<$digest, Sha256>(key, &label, ciphertext)
                }
                DigestAlgorithm::Sha384 => {
                    oaep_decrypt_typed::<$digest, Sha384>(key, &label, ciphertext)
                }
                DigestAlgorithm::Sha512 => {
                    oaep_decrypt_typed::<$digest, Sha512>(key, &label, ciphertext)
                }
            }
        };
    }
    match hash {
        DigestAlgorithm::Sha1 => with_mgf!(Sha1),
        DigestAlgorithm::Sha224 => with_mgf!(Sha224),
        DigestAlgorithm::Sha256 => with_mgf!(Sha256),
        DigestAlgorithm::Sha384 => with_mgf!(Sha384),
        DigestAlgorithm::Sha512 => with_mgf!(Sha512),
    }
}

fn enveloped_content(enveloped: &EnvelopedData, key: Vec<u8>) -> Result<EnvelopedContent, String> {
    let algorithm = &enveloped.encrypted_content.content_enc_alg;
    let oid = algorithm.oid.to_string();
    let mut rc2_bits = None;
    let iv = if aead::classify(&oid).is_some() {
        let (nonce, tag_len) = aead::parse_parameters(&oid, algorithm.parameters.as_ref())?;
        rc2_bits = Some(tag_len);
        Some(nonce)
    } else if oid == "1.2.840.113549.3.2" {
        let parameters = algorithm
            .parameters
            .as_ref()
            .ok_or("RC2-CBC content algorithm is missing parameters")?;
        let encoded = parameters
            .to_der()
            .map_err(|error| format!("RC2-CBC parameters DER: {error}"))?;
        let (iv, bits) = p12::parse_cms_rc2_parameters(&encoded)?;
        rc2_bits = Some(bits);
        Some(iv)
    } else if oid == "1.2.840.113549.3.4" {
        None
    } else {
        algorithm
            .parameters
            .as_ref()
            .and_then(|any| any.decode_as::<OctetString>().ok())
            .map(|value| value.as_bytes().to_vec())
    };
    Ok(EnvelopedContent {
        key,
        iv,
        algorithm: oid,
        encrypted_content: enveloped
            .encrypted_content
            .encrypted_content
            .as_ref()
            .map(|content| content.as_bytes().to_vec()),
        rc2_bits,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EcCurve {
    P256,
    P384,
    P521,
}

enum EcPublicKey {
    P256(p256::PublicKey),
    P384(p384::PublicKey),
    P521(p521::PublicKey),
}

#[derive(Clone, Copy, Debug)]
enum KeyWrapKind {
    Aes { key_len: usize, pad: bool },
    Cms3Des,
    CmsRc2 { effective_bits: usize },
}

fn parse_key_wrap_algorithm(
    algorithm: &AlgorithmIdentifierOwned,
) -> Result<(KeyWrapKind, u32), String> {
    let oid = algorithm.oid.to_string();
    let kind = match oid.as_str() {
        OID_AES128_WRAP => KeyWrapKind::Aes {
            key_len: 16,
            pad: false,
        },
        OID_AES192_WRAP => KeyWrapKind::Aes {
            key_len: 24,
            pad: false,
        },
        OID_AES256_WRAP => KeyWrapKind::Aes {
            key_len: 32,
            pad: false,
        },
        OID_AES128_WRAP_PAD => KeyWrapKind::Aes {
            key_len: 16,
            pad: true,
        },
        OID_AES192_WRAP_PAD => KeyWrapKind::Aes {
            key_len: 24,
            pad: true,
        },
        OID_AES256_WRAP_PAD => KeyWrapKind::Aes {
            key_len: 32,
            pad: true,
        },
        OID_CMS3DES_WRAP => KeyWrapKind::Cms3Des,
        OID_CMS_RC2_WRAP => {
            let parameters = algorithm
                .parameters
                .as_ref()
                .ok_or("id-alg-CMSRC2wrap is missing RC2ParameterVersion parameters")?;
            let encoded = parameters.to_der().map_err(|error| error.to_string())?;
            let effective_bits = p12::parse_rc2_wrap_parameter(&encoded)?;
            KeyWrapKind::CmsRc2 { effective_bits }
        }
        other => return Err(format!("unsupported key wrap algorithm {other}")),
    };
    let kek_bits = match kind {
        KeyWrapKind::Aes { key_len, .. } => (key_len * 8) as u32,
        KeyWrapKind::Cms3Des => 192,
        KeyWrapKind::CmsRc2 { effective_bits } => effective_bits as u32,
    };
    Ok((kind, kek_bits))
}

fn unwrap_cek(kind: &KeyWrapKind, kek: &[u8], wrapped: &[u8]) -> Result<Vec<u8>, String> {
    match kind {
        KeyWrapKind::Aes { key_len, pad } => {
            if kek.len() != *key_len {
                return Err(format!(
                    "AES key wrap KEK is {} bytes, expected {key_len}",
                    kek.len()
                ));
            }
            p12::aes_key_unwrap(kek, wrapped, *pad)
        }
        KeyWrapKind::Cms3Des => p12::cms3des_key_unwrap(kek, wrapped),
        KeyWrapKind::CmsRc2 { effective_bits } => {
            p12::cmsrc2_key_unwrap(kek, wrapped, *effective_bits)
        }
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    let len = content.len();
    if len < 128 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let start = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len() - 1);
        let count = bytes.len() - start;
        out.push(0x80 | count as u8);
        out.extend_from_slice(&bytes[start..]);
    }
    out.extend_from_slice(content);
    out
}

fn ecc_cms_shared_info(
    wrap_algorithm_der: &[u8],
    ukm: Option<&[u8]>,
    key_bits: u32,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    body.extend_from_slice(wrap_algorithm_der);
    if let Some(ukm) = ukm {
        body.extend_from_slice(&der_tlv(0xa0, &der_tlv(0x04, ukm)));
    }
    let length = key_bits.to_be_bytes();
    body.extend_from_slice(&der_tlv(0xa2, &der_tlv(0x04, &length)));
    Ok(der_tlv(0x30, &body))
}

fn x963_kdf(
    hash: DigestAlgorithm,
    shared_secret: &[u8],
    key_len: usize,
    shared_info: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(key_len + 64);
    let mut counter = 1u32;
    while out.len() < key_len {
        let counter_bytes = counter.to_be_bytes();
        let block = hash.digest_parts(&[shared_secret, &counter_bytes, shared_info]);
        out.extend_from_slice(&block);
        counter = counter.wrapping_add(1);
    }
    out.truncate(key_len);
    out
}

fn check_curve_parameters(parameters: Option<&Any>, curve: EcCurve) -> Result<(), String> {
    let Some(parameters) = parameters else {
        return Ok(());
    };
    if parameters.is_null() {
        return Ok(());
    }
    let encoded = parameters
        .to_der()
        .map_err(|error| format!("EC parameters DER: {error}"))?;
    let oid: ObjectIdentifier = ObjectIdentifier::from_der(&encoded)
        .map_err(|_| "unsupported EC parameters (expected a named curve)".to_string())?;
    let oid = oid.to_string();
    let expected = match curve {
        EcCurve::P256 => CURVE_P256,
        EcCurve::P384 => CURVE_P384,
        EcCurve::P521 => CURVE_P521,
    };
    if oid != expected {
        if cms_extra::curve_name(&oid)
            .is_some_and(|name| matches!(name, "P-256" | "P-384" | "P-521"))
        {
            return Err(format!(
                "originator key curve {oid} does not match recipient key"
            ));
        }
        return Err(format!(
            "unsupported originator EC curve {}; supported curves are P-256, P-384 and P-521",
            cms_extra::curve_label(&oid)
        ));
    }
    Ok(())
}

fn parse_ec_point(curve: EcCurve, bytes: &[u8]) -> Result<EcPublicKey, String> {
    match curve {
        EcCurve::P256 => p256::PublicKey::from_sec1_bytes(bytes)
            .map(EcPublicKey::P256)
            .map_err(|_| "invalid P-256 originator public key".to_string()),
        EcCurve::P384 => p384::PublicKey::from_sec1_bytes(bytes)
            .map(EcPublicKey::P384)
            .map_err(|_| "invalid P-384 originator public key".to_string()),
        EcCurve::P521 => p521::PublicKey::from_sec1_bytes(bytes)
            .map(EcPublicKey::P521)
            .map_err(|_| "invalid P-521 originator public key".to_string()),
    }
}

fn parse_originator_certificate_public_key(
    certificate: &Certificate,
    curve: EcCurve,
) -> Result<EcPublicKey, String> {
    let spki = certificate.tbs_certificate().subject_public_key_info();
    let oid = spki.algorithm.oid.to_string();
    if oid != ID_EC_PUBLIC_KEY {
        return Err(format!(
            "originator certificate key algorithm {oid} is not id-ecPublicKey"
        ));
    }
    check_curve_parameters(spki.algorithm.parameters.as_ref(), curve)?;
    let bytes = spki
        .subject_public_key
        .as_bytes()
        .ok_or("originator certificate public key is not byte aligned")?;
    parse_ec_point(curve, bytes)
}

fn resolve_originator_public_key(
    originator: &OriginatorIdentifierOrKey,
    enveloped: &EnvelopedData,
    curve: EcCurve,
) -> Result<EcPublicKey, String> {
    match originator {
        OriginatorIdentifierOrKey::OriginatorKey(originator_key) => {
            let oid = originator_key.algorithm.oid.to_string();
            if oid != ID_EC_PUBLIC_KEY {
                return Err(format!("unsupported originator public key algorithm {oid}"));
            }
            check_curve_parameters(originator_key.algorithm.parameters.as_ref(), curve)?;
            let bytes = originator_key
                .public_key
                .as_bytes()
                .ok_or("originator public key is not byte aligned")?;
            parse_ec_point(curve, bytes)
        }
        OriginatorIdentifierOrKey::IssuerAndSerialNumber(ias) => {
            let certificates = enveloped
                .originator_info
                .as_ref()
                .and_then(|info| info.certs.as_ref())
                .ok_or("key agreement originator certificate is missing from originatorInfo")?;
            for choice in certificates.0.iter() {
                if let CertificateChoices::Certificate(certificate) = choice {
                    let tbs = certificate.tbs_certificate();
                    if ias.serial_number == *tbs.serial_number() && ias.issuer == *tbs.issuer() {
                        return parse_originator_certificate_public_key(certificate, curve);
                    }
                }
            }
            Err("key agreement originator certificate was not found in originatorInfo".to_string())
        }
        OriginatorIdentifierOrKey::SubjectKeyIdentifier(ski) => {
            let certificates = enveloped
                .originator_info
                .as_ref()
                .and_then(|info| info.certs.as_ref())
                .ok_or("key agreement originator certificate is missing from originatorInfo")?;
            for choice in certificates.0.iter() {
                if let CertificateChoices::Certificate(certificate) = choice {
                    if subject_key_identifier(certificate)
                        .is_some_and(|value| value == ski.0.as_bytes())
                    {
                        return parse_originator_certificate_public_key(certificate, curve);
                    }
                }
            }
            Err("key agreement originator certificate was not found in originatorInfo".to_string())
        }
    }
}

fn ecdh_shared_secret(key: &RecipientKey, public: &EcPublicKey) -> Result<Vec<u8>, String> {
    use p256::elliptic_curve::point::AffineCoordinates as _;
    match (key, public) {
        (RecipientKey::P256(secret), EcPublicKey::P256(public)) => {
            let scalar = secret.to_nonzero_scalar();
            let scalar_ref: &p256::Scalar = scalar.as_ref();
            let shared =
                (p256::ProjectivePoint::from(*public.as_affine()) * scalar_ref).to_affine();
            Ok(shared.x().as_slice().to_vec())
        }
        (RecipientKey::P384(secret), EcPublicKey::P384(public)) => {
            let scalar = secret.to_nonzero_scalar();
            let scalar_ref: &p384::Scalar = scalar.as_ref();
            let shared =
                (p384::ProjectivePoint::from(*public.as_affine()) * scalar_ref).to_affine();
            Ok(shared.x().as_slice().to_vec())
        }
        (RecipientKey::P521(secret), EcPublicKey::P521(public)) => {
            let scalar = secret.to_nonzero_scalar();
            let scalar_ref: &p521::Scalar = scalar.as_ref();
            let shared =
                (p521::ProjectivePoint::from(*public.as_affine()) * scalar_ref).to_affine();
            Ok(shared.x().as_slice().to_vec())
        }
        _ => {
            Err("originator public key does not match the recipient private key curve".to_string())
        }
    }
}

fn parse_content_info(bytes: &[u8]) -> Result<ContentInfo, String> {
    let mut reader = SliceReader::new_with_encoding_rules(bytes, EncodingRules::Ber)
        .map_err(|error| error.to_string())?;
    ContentInfo::decode(&mut reader).map_err(|error| error.to_string())
}

fn parse_enveloped_data(any: &Any) -> Result<EnvelopedData, String> {
    let encoded = any.to_der().map_err(|error| error.to_string())?;
    let mut reader = SliceReader::new_with_encoding_rules(&encoded, EncodingRules::Ber)
        .map_err(|error| error.to_string())?;
    EnvelopedData::decode(&mut reader).map_err(|error| error.to_string())
}

fn subject_key_identifier(certificate: &Certificate) -> Option<Vec<u8>> {
    use const_oid::AssociatedOid as _;
    let extensions = certificate.tbs_certificate().extensions()?;
    for extension in extensions {
        if extension.extn_id != x509_cert::ext::pkix::SubjectKeyIdentifier::OID {
            continue;
        }
        let ski =
            x509_cert::ext::pkix::SubjectKeyIdentifier::from_der(extension.extn_value.as_bytes())
                .ok()?;
        return Some(ski.0.as_bytes().to_vec());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient.cms");
    const PEM: &str = include_str!("../tests/fixtures/pubsec/recipient.pem");

    #[test]
    fn unwraps_the_pubsec_content_key() {
        let recipient = PubSecRecipient::from_pem(PEM).expect("recipient");
        let content = recipient.unwrap(CMS).expect("unwrap");
        // The FRC fixture wraps a 3DES key and then carries the file key as
        // the EnvelopedData payload; AESV2 file keys are 16 bytes.
        assert_eq!(content.key.len(), 24);
        assert_eq!(content.algorithm, "1.2.840.113549.3.7");
        assert_eq!(content.iv.as_deref().map(<[u8]>::len), Some(8));
        assert_eq!(
            content.encrypted_content.as_deref().map(<[u8]>::len),
            Some(32)
        );
        let file_key = content
            .decrypt_payload()
            .expect("payload")
            .expect("present");
        // The FRC blob wraps a 24-byte DES-EDE3 file key in its payload even
        // though /CFM says AESV2; the CMS unwrap chain itself is what matters.
        assert_eq!(file_key.len(), 24);
        assert!(file_key.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn rejects_the_frc_fixture_key_length_mismatch_with_a_diagnostic() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pubsec/pubsec_s5.pdf"
        ))
        .expect("fixture");
        let recipient = PubSecRecipient::from_pem(PEM).expect("recipient");
        let key = recipient
            .unwrap(CMS)
            .expect("unwrap")
            .decrypt_payload()
            .expect("payload")
            .expect("present");
        assert_eq!(key.len(), 24);
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let error = match file.document_with_pubsec_key(key) {
            Ok(_) => panic!("24-byte key must not be accepted for /CFM /AESV2"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("24 bytes"), "{error}");
        assert!(error.contains("AESV2"), "{error}");
        assert!(error.contains("16 bytes"), "{error}");
        assert!(
            error.contains(
                "Adobe.PubSec file encryption key is 24 bytes but /CFM /AESV2 requires 16 bytes"
            ),
            "{error}"
        );
    }

    #[test]
    fn loads_and_extracts_text_from_the_compliant_fixture() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pubsec/pubsec_s5_compliant.pdf"
        ))
        .expect("fixture");
        let cms = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pubsec/compliant.cms"
        ))
        .expect("cms");
        let recipient = PubSecRecipient::from_pem(PEM).expect("recipient");
        let content = recipient.unwrap(&cms).expect("unwrap");
        // The compliant fixture wraps the 16-byte AESV2 key directly, so the
        // unwrapped key is the file key (no second symmetric layer).
        let key = content
            .decrypt_payload()
            .expect("payload")
            .unwrap_or(content.key);
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document_with_pubsec_key(key).expect("pubsec document");
        let page = document.page_iter().next().expect("page");
        let content = document.get_page_content(page);
        let text = String::from_utf8_lossy(&content);
        assert!(text.contains("Hello PubSec"), "{text}");
    }

    #[test]
    fn rejects_an_unrelated_certificate() {
        let other = PubSecRecipient::from_pem(include_str!("../tests/fixtures/ocsp_ca.pem",));
        assert!(other.is_err(), "EC-only PEM has no RSA key");
    }

    #[test]
    fn reports_a_damaged_enveloped_key() {
        let recipient = PubSecRecipient::from_pem(PEM).expect("recipient");
        assert!(recipient.unwrap(&CMS[..CMS.len() - 10]).is_err());
    }

    #[test]
    fn decrypts_an_aes128_cbc_enveloped_payload() {
        // NIST SP 800-38A-style AES-128-CBC vector with PKCS#7 padding:
        // plaintext is 15 bytes `0123456789abcde` + 0x01, encrypted with
        // key 2b7e...f3c and IV 000102...0f.
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let content = EnvelopedContent {
            key: key.to_vec(),
            algorithm: "2.16.840.1.101.3.4.1.2".to_string(),
            iv: Some(iv.to_vec()),
            encrypted_content: Some(hex_bytes("8d56fa9d71356d490c3da50615830130")),
            rc2_bits: None,
        };
        let plain = content
            .decrypt_payload()
            .expect("decrypt")
            .expect("present");
        assert_eq!(plain, b"0123456789abcde");
    }

    #[test]
    fn rejects_non_pem_and_pkcs12_bundles_with_conversion_hint() {
        let error = PubSecRecipient::from_pem("not a pem bundle").unwrap_err();
        assert!(error.contains("not PEM"), "{error}");
        assert!(error.contains("pkcs12"), "{error}");
        let error = PubSecRecipient::from_pem(
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----",
        )
        .unwrap_err();
        assert!(error.contains("no certificate"), "{error}");
    }

    #[test]
    fn pubsec_documents_never_unlock_with_an_empty_password() {
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pubsec/pubsec_s5_compliant.pdf"
        ))
        .expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        assert!(file.document_with_password(None).is_err());
        assert!(file.document_with_password(Some("")).is_err());
    }

    #[test]
    fn accepts_a_pkcs1_rsa_private_key_pem_bundle() {
        use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
        use rsa::pkcs8::DecodePrivateKey;

        let key_start = PEM.find("-----BEGIN PRIVATE KEY-----").unwrap();
        let key_end =
            PEM.find("-----END PRIVATE KEY-----").unwrap() + "-----END PRIVATE KEY-----".len();
        let key = PrivateKey::from_pkcs8_pem(&PEM[key_start..key_end]).expect("pkcs8 key");
        let pkcs1 = key.to_pkcs1_pem(LineEnding::LF).expect("pkcs1 pem");
        let cert_start = PEM.find("-----BEGIN CERTIFICATE-----").unwrap();
        let cert_end =
            PEM.find("-----END CERTIFICATE-----").unwrap() + "-----END CERTIFICATE-----".len();
        let bundle = format!("{}\n{}\n", &PEM[cert_start..cert_end], pkcs1.as_str());
        let recipient = PubSecRecipient::from_pem(&bundle).expect("PKCS#1 key accepted");
        let content = recipient.unwrap(CMS).expect("unwrap with PKCS#1 key");
        assert_eq!(content.key.len(), 24);
    }

    #[test]
    fn pubsec_rejects_v2_key_length_mismatch_and_reads_filter_metadata() {
        use torcular_syntax::lopdf::encryption::crypt_filters::CryptFilter;
        use torcular_syntax::lopdf::{dictionary, Document, EncryptionState, Object};

        let mut document = Document::new();
        let encrypt_id = document.add_object(dictionary! {
            "Filter" => "Adobe.PubSec",
            "SubFilter" => "adbe.pkcs7.s5",
            "V" => 4,
            "R" => 131102,
            "StmF" => "DefaultCryptFilter",
            "StrF" => "DefaultCryptFilter",
            "CF" => dictionary! {
                "DefaultCryptFilter" => dictionary! {
                    "CFM" => "V2",
                    "Length" => 128,
                    "EncryptMetadata" => false,
                    "Recipients" => vec![Object::string_literal(Vec::new())],
                }
            },
        });
        document
            .trailer
            .set("Encrypt", Object::Reference(encrypt_id));
        let error = EncryptionState::decode_pubsec(&document, vec![0; 24])
            .unwrap_err()
            .to_string();
        assert!(error.contains("24 bytes"), "{error}");
        assert!(error.contains("/CFM /V2"), "{error}");
        assert!(error.contains("16 bytes (/Length 128)"), "{error}");
        let state = EncryptionState::decode_pubsec(&document, vec![0; 16]).unwrap();
        assert!(!state.encrypt_metadata());
        assert_eq!(state.get_stream_filter().method(), b"V2");

        // V1/V2 carry no /CF: the default cipher is legacy RC4, not Identity.
        let mut document = Document::new();
        let encrypt_id = document.add_object(dictionary! {
            "Filter" => "Adobe.PubSec",
            "SubFilter" => "adbe.pkcs7.s4",
            "V" => 2,
            "R" => 131105,
            "Length" => 128,
        });
        document
            .trailer
            .set("Encrypt", Object::Reference(encrypt_id));
        let error = EncryptionState::decode_pubsec(&document, vec![0; 24])
            .unwrap_err()
            .to_string();
        assert!(error.contains("24 bytes"), "{error}");
        assert!(error.contains("/CFM /V2"), "{error}");
        assert!(error.contains("16 bytes (/Length 128)"), "{error}");
        let state = EncryptionState::decode_pubsec(&document, vec![0; 16]).unwrap();
        assert_eq!(state.get_stream_filter().method(), b"V2");
        assert_eq!(state.get_string_filter().method(), b"V2");
    }

    const MODERN_PFX: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-modern.pfx");
    const LEGACY_PFX: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-legacy.pfx");
    const LEGACY_RC2_128_PFX: &[u8] =
        include_bytes!("../tests/fixtures/pubsec/recipient-legacy-rc2-128.pfx");
    const LEGACY_PBES1_DES_PFX: &[u8] =
        include_bytes!("../tests/fixtures/pubsec/recipient-legacy-pbes1-des.pfx");
    const PBES2_AES128_192_PFX: &[u8] =
        include_bytes!("../tests/fixtures/pubsec/recipient-pbes2-aes128-aes192.pfx");
    const UNENCRYPTED_PFX: &[u8] =
        include_bytes!("../tests/fixtures/pubsec/recipient-unencrypted.pfx");
    const UNENCRYPTED_NOMAC_PFX: &[u8] =
        include_bytes!("../tests/fixtures/pubsec/recipient-unencrypted-nomac.pfx");
    const PFX_PASSWORD: &str = "testpass";

    fn assert_pfx_unlocks_the_recipient(pfx: &[u8], password: Option<&str>) {
        let recipient =
            PubSecRecipient::from_bundle_with_password(pfx, password).expect("PKCS#12 bundle");
        let content = recipient.unwrap(CMS).expect("unwrap with PKCS#12 key");
        assert_eq!(content.key.len(), 24);
        assert_eq!(content.algorithm, "1.2.840.113549.3.7");
    }

    #[test]
    fn loads_modern_pkcs12_bundle_and_extracts_the_compliant_fixture() {
        assert_pfx_unlocks_the_recipient(MODERN_PFX, Some(PFX_PASSWORD));
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pubsec/pubsec_s5_compliant.pdf"
        ))
        .expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let key = unlock_pubsec_with_password(&file, MODERN_PFX, Some(PFX_PASSWORD))
            .expect("unlock with modern PKCS#12");
        let document = file.document_with_pubsec_key(key).expect("pubsec document");
        let page = document.page_iter().next().expect("page");
        let content = document.get_page_content(page);
        assert!(String::from_utf8_lossy(&content).contains("Hello PubSec"));
    }

    #[test]
    fn loads_legacy_and_rc2_128_pkcs12_bundles() {
        assert_pfx_unlocks_the_recipient(LEGACY_PFX, Some(PFX_PASSWORD));
        assert_pfx_unlocks_the_recipient(LEGACY_RC2_128_PFX, Some(PFX_PASSWORD));
        assert_pfx_unlocks_the_recipient(LEGACY_PBES1_DES_PFX, Some(PFX_PASSWORD));
    }

    #[test]
    fn loads_pbes2_aes128_cert_and_aes192_key_with_sha512_mac() {
        assert_pfx_unlocks_the_recipient(PBES2_AES128_192_PFX, Some(PFX_PASSWORD));
    }

    #[test]
    fn loads_unencrypted_pkcs12_bundles_with_and_without_mac() {
        assert_pfx_unlocks_the_recipient(UNENCRYPTED_PFX, Some(PFX_PASSWORD));
        assert_pfx_unlocks_the_recipient(UNENCRYPTED_NOMAC_PFX, None);
        assert_pfx_unlocks_the_recipient(UNENCRYPTED_NOMAC_PFX, Some("ignored"));
        let error = PubSecRecipient::from_bundle(UNENCRYPTED_PFX).unwrap_err();
        assert!(error.contains("MAC verification failed"), "{error}");
    }

    #[test]
    fn rejects_wrong_or_missing_pkcs12_password_without_leaking_it() {
        for pfx in [
            MODERN_PFX,
            LEGACY_PFX,
            LEGACY_RC2_128_PFX,
            LEGACY_PBES1_DES_PFX,
            PBES2_AES128_192_PFX,
            UNENCRYPTED_PFX,
        ] {
            let error = PubSecRecipient::from_bundle_with_password(pfx, None).unwrap_err();
            assert!(error.contains("MAC verification failed"), "{error}");
            let wrong = "wrong-secret-xyz";
            let error = PubSecRecipient::from_bundle_with_password(pfx, Some(wrong)).unwrap_err();
            assert!(error.contains("MAC verification failed"), "{error}");
            assert!(!error.contains(wrong), "{error}");
        }
    }

    #[test]
    fn from_bundle_accepts_pem_bytes_and_rejects_garbage() {
        let recipient = PubSecRecipient::from_bundle(PEM.as_bytes()).expect("PEM bytes");
        assert_eq!(recipient.unwrap(CMS).expect("unwrap").key.len(), 24);
        let error = PubSecRecipient::from_bundle(b"not a key bundle").expect_err("garbage bundle");
        assert!(error.contains("not PEM or PKCS#12"), "{error}");
        let error =
            PubSecRecipient::from_pkcs12(b"\x30\x03\x02\x01\x03", None).expect_err("truncated PFX");
        assert!(error.contains("PKCS#12"), "{error}");
    }

    #[test]
    fn pkcs12_parser_reports_unsupported_pbe_algorithms() {
        let mut der = Vec::new();
        der.extend_from_slice(&[0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d]);
        der.push(0x02);
        der.push(0x03);
        let error = p12::unsupported_pbe_for_test(&der).expect_err("unknown PBE");
        assert!(
            error.contains("unsupported PKCS#12 PBE algorithm"),
            "{error}"
        );
        assert!(error.contains("1.2.840.113549.2.3"), "{error}");
    }

    const ENCRYPTED_PEM_PASSWORD: &str = "testpass";

    #[test]
    fn loads_encrypted_pem_private_keys_and_unlocks_with_password() {
        let fixtures = [
            (
                "pbes2 AES-256-CBC",
                include_str!("../tests/fixtures/pubsec/recipient-enc-pbes2-aes256.pem"),
            ),
            (
                "pbes2 3DES SHA-512",
                include_str!("../tests/fixtures/pubsec/recipient-enc-pbes2-3des.pem"),
            ),
            (
                "pbes2 RC2",
                include_str!("../tests/fixtures/pubsec/recipient-enc-pbes2-rc2.pem"),
            ),
            (
                "pbes1 SHA-1 DES",
                include_str!("../tests/fixtures/pubsec/recipient-enc-pbes1-des.pem"),
            ),
            (
                "pbes1 SHA-1 RC2",
                include_str!("../tests/fixtures/pubsec/recipient-enc-pbes1-rc2.pem"),
            ),
            (
                "pkcs12 PBE 3DES",
                include_str!("../tests/fixtures/pubsec/recipient-enc-pkcs12-3des.pem"),
            ),
            (
                "legacy AES-256-CBC",
                include_str!("../tests/fixtures/pubsec/recipient-enc-legacy-aes256.pem"),
            ),
            (
                "legacy AES-128-CBC",
                include_str!("../tests/fixtures/pubsec/recipient-enc-legacy-aes128.pem"),
            ),
            (
                "legacy DES-EDE3-CBC",
                include_str!("../tests/fixtures/pubsec/recipient-enc-legacy-des3.pem"),
            ),
            (
                "legacy DES-CBC",
                include_str!("../tests/fixtures/pubsec/recipient-enc-legacy-des.pem"),
            ),
        ];
        for (label, pem) in fixtures {
            let recipient =
                PubSecRecipient::from_pem_with_password(pem, Some(ENCRYPTED_PEM_PASSWORD))
                    .unwrap_or_else(|error| panic!("{label}: {error}"));
            let content = recipient
                .unwrap(CMS)
                .unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(content.key.len(), 24, "{label}");
            let missing = PubSecRecipient::from_pem_with_password(pem, None).unwrap_err();
            assert!(
                missing.contains("requires a password"),
                "{label}: {missing}"
            );
            let wrong = "wrong-pem-password-xyz";
            let error = PubSecRecipient::from_pem_with_password(pem, Some(wrong)).unwrap_err();
            assert!(!error.contains(wrong), "{label}: {error}");
            assert!(!error.contains(ENCRYPTED_PEM_PASSWORD), "{label}: {error}");
        }
        let bytes = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pubsec/pubsec_s5_compliant.pdf"
        ))
        .expect("fixture");
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let key = unlock_pubsec_with_password(
            &file,
            include_bytes!("../tests/fixtures/pubsec/recipient-enc-pbes2-aes256.pem"),
            Some(ENCRYPTED_PEM_PASSWORD),
        )
        .expect("unlock with encrypted PEM");
        let document = file.document_with_pubsec_key(key).expect("pubsec document");
        let page = document.page_iter().next().expect("page");
        assert!(String::from_utf8_lossy(&document.get_page_content(page)).contains("Hello PubSec"));
    }

    #[test]
    fn encrypted_pem_reports_unsupported_pbe_oids() {
        let cert_start = PEM.find("-----BEGIN CERTIFICATE-----").unwrap();
        let cert_end =
            PEM.find("-----END CERTIFICATE-----").unwrap() + "-----END CERTIFICATE-----".len();
        let synthetic = format!(
            "{}\n-----BEGIN ENCRYPTED PRIVATE KEY-----\nMA4wCgYIKoZIhvcNAgMEAA==\n-----END ENCRYPTED PRIVATE KEY-----\n",
            &PEM[cert_start..cert_end]
        );
        let error =
            PubSecRecipient::from_pem_with_password(&synthetic, Some(ENCRYPTED_PEM_PASSWORD))
                .unwrap_err();
        assert!(
            error.contains("unsupported encrypted PEM PBE algorithm"),
            "{error}"
        );
        assert!(error.contains("1.2.840.113549.2.3"), "{error}");
    }

    #[test]
    fn encrypted_pem_rejects_invalid_headers_and_unterminated_blocks() {
        let cert_start = PEM.find("-----BEGIN CERTIFICATE-----").unwrap();
        let cert_end =
            PEM.find("-----END CERTIFICATE-----").unwrap() + "-----END CERTIFICATE-----".len();
        let cert = &PEM[cert_start..cert_end];
        let no_dek = format!(
            "{cert}\n-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n\nAAAA\n-----END RSA PRIVATE KEY-----\n"
        );
        let error = PubSecRecipient::from_pem_with_password(&no_dek, Some("x")).unwrap_err();
        assert!(error.contains("DEK-Info"), "{error}");
        let bad_cipher = format!(
            "{cert}\n-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: CAMELLIA-256-CBC,000102030405060708090A0B0C0D0E0F\n\nAAAA\n-----END RSA PRIVATE KEY-----\n"
        );
        let error = PubSecRecipient::from_pem_with_password(&bad_cipher, Some("x")).unwrap_err();
        assert!(error.contains("unsupported legacy PEM cipher"), "{error}");
        assert!(error.contains("CAMELLIA-256-CBC"), "{error}");
        let unterminated = format!("{cert}\n-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n");
        let error = PubSecRecipient::from_pem_with_password(&unterminated, Some("x")).unwrap_err();
        assert!(error.contains("unterminated"), "{error}");
    }

    #[test]
    fn unwraps_rsa_oaep_cms_recipients() {
        let recipient = PubSecRecipient::from_pem(PEM).expect("recipient");
        let cases = [
            (
                include_bytes!("../tests/fixtures/pubsec/recipient-oaep-default.cms").as_slice(),
                "2.16.840.1.101.3.4.1.2",
                b"OAEP  ok".as_slice(),
            ),
            (
                include_bytes!("../tests/fixtures/pubsec/recipient-oaep-sha256-mgf1-sha1.cms")
                    .as_slice(),
                "2.16.840.1.101.3.4.1.2",
                b"OAEP  ok".as_slice(),
            ),
            (
                include_bytes!("../tests/fixtures/pubsec/recipient-oaep-sha256-label.cms")
                    .as_slice(),
                "2.16.840.1.101.3.4.1.42",
                b"OAEP pubsec-label ok".as_slice(),
            ),
        ];
        for (cms, algorithm, plaintext) in cases {
            let content = recipient.unwrap(cms).expect("unwrap OAEP");
            assert_eq!(content.algorithm, algorithm);
            let plain = content
                .decrypt_payload()
                .expect("decrypt OAEP payload")
                .expect("payload");
            assert_eq!(plain, plaintext);
        }
        let error = recipient
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ktri-unsupported.cms"
            ))
            .unwrap_err();
        assert!(
            error.contains("unsupported key transport algorithm 1.2.840.113549.1.1.10"),
            "{error}"
        );
    }

    #[test]
    fn unwraps_ecdh_cms_recipients_and_encrypted_ec_pem() {
        let p256 = PubSecRecipient::from_pem(include_str!(
            "../tests/fixtures/pubsec/recipient-ec-p256.pem"
        ))
        .expect("p256 recipient");
        let content = p256
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ec-p256.cms"
            ))
            .expect("unwrap openssl p256");
        assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
        assert_eq!(content.key.len(), 16);
        assert_eq!(
            content
                .decrypt_payload()
                .expect("decrypt")
                .expect("payload"),
            b"hello ec p256\n"
        );
        let content = p256
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ec-p256-3des.cms"
            ))
            .expect("unwrap CMS3DESwrap");
        assert_eq!(content.algorithm, "1.2.840.113549.3.7");
        assert_eq!(content.key.len(), 24);
        assert_eq!(
            content
                .decrypt_payload()
                .expect("decrypt")
                .expect("payload"),
            b"hello ec p256\n"
        );
        let content = p256
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ec-p256-sha256-ukm.cms"
            ))
            .expect("unwrap sha256 kdf with ukm");
        assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
        assert_eq!(
            content
                .decrypt_payload()
                .expect("decrypt")
                .expect("payload"),
            b"EC sha256 ukm ok"
        );
        let encrypted = include_str!("../tests/fixtures/pubsec/recipient-ec-p256-encrypted.pem");
        let encrypted_p256 =
            PubSecRecipient::from_pem_with_password(encrypted, Some(ENCRYPTED_PEM_PASSWORD))
                .expect("encrypted EC PEM");
        let content = encrypted_p256
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ec-p256.cms"
            ))
            .expect("unwrap with encrypted EC PEM");
        assert_eq!(content.key.len(), 16);

        let p384 = PubSecRecipient::from_pem(include_str!(
            "../tests/fixtures/pubsec/recipient-ec-p384.pem"
        ))
        .expect("p384 recipient");
        let content = p384
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ec-p384.cms"
            ))
            .expect("unwrap openssl p384");
        assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.42");
        assert_eq!(content.key.len(), 32);
        assert_eq!(
            content
                .decrypt_payload()
                .expect("decrypt")
                .expect("payload"),
            b"hello ec p256\n"
        );
        let content = p384
            .unwrap(include_bytes!(
                "../tests/fixtures/pubsec/recipient-ec-p384-aes192-pad.cms"
            ))
            .expect("unwrap p384 aes192 wrap pad");
        assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.22");
        assert_eq!(content.key.len(), 24);
        assert_eq!(
            content
                .decrypt_payload()
                .expect("decrypt")
                .expect("payload"),
            b"EC p384 aes192 pad ok"
        );
    }

    #[test]
    fn loads_signed_authsafe_pkcs12_and_diagnoses_enveloped_authsafe() {
        let signed_rsa = include_bytes!("../tests/fixtures/pubsec/recipient-signed-rsa.pfx");
        let signed_ec = include_bytes!("../tests/fixtures/pubsec/recipient-signed-ec.pfx");
        assert_pfx_unlocks_the_recipient(signed_rsa, Some(PFX_PASSWORD));
        assert_pfx_unlocks_the_recipient(signed_ec, Some(PFX_PASSWORD));
        let tampered = include_bytes!("../tests/fixtures/pubsec/recipient-signed-rsa-tampered.pfx");
        let error =
            PubSecRecipient::from_bundle_with_password(tampered, Some(PFX_PASSWORD)).unwrap_err();
        assert!(
            error.contains("messageDigest does not match")
                || error.contains("signature does not verify"),
            "{error}"
        );
        let enveloped = include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-authsafe.pfx");
        let error =
            PubSecRecipient::from_bundle_with_password(enveloped, Some(PFX_PASSWORD)).unwrap_err();
        assert!(error.contains("id-envelopedData"), "{error}");
        assert!(error.contains("external recipient private key"), "{error}");
        let encrypted_authsafe =
            include_bytes!("../tests/fixtures/pubsec/recipient-encrypted-authsafe.pfx");
        assert_pfx_unlocks_the_recipient(encrypted_authsafe, Some(PFX_PASSWORD));
        let wrong = "wrong-encrypted-authsafe-secret";
        let error = PubSecRecipient::from_bundle_with_password(encrypted_authsafe, Some(wrong))
            .unwrap_err();
        assert!(!error.contains(wrong), "{error}");
    }

    #[test]
    fn decrypts_rc2_and_rc4_enveloped_payloads() {
        let rc4 = EnvelopedContent {
            key: b"Key".to_vec(),
            algorithm: "1.2.840.113549.3.4".to_string(),
            iv: None,
            encrypted_content: Some(hex_bytes("bbf316e8d940af0ad3")),
            rc2_bits: None,
        };
        assert_eq!(
            rc4.decrypt_payload().expect("rc4").expect("payload"),
            b"Plaintext"
        );
        let rc2 = EnvelopedContent {
            key: hex_bytes("00112233445566778899aabbccddeeff"),
            algorithm: "1.2.840.113549.3.2".to_string(),
            iv: Some(hex_bytes("0102030405060708")),
            encrypted_content: Some(hex_bytes("b572cda609257bb47f66cf8ae1852597")),
            rc2_bits: Some(128),
        };
        assert_eq!(
            rc2.decrypt_payload().expect("rc2").expect("payload"),
            b"RC2 payload"
        );
    }

    fn hex_bytes(text: &str) -> Vec<u8> {
        let bytes = text.as_bytes();
        (0..bytes.len())
            .step_by(2)
            .map(|index| {
                u8::from_str_radix(std::str::from_utf8(&bytes[index..index + 2]).unwrap(), 16)
                    .unwrap()
            })
            .collect()
    }
}
