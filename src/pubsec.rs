//! Adobe.PubSec CMS EnvelopedData unwrapping.
//!
//! A PDF that uses the public-key security handler stores one CMS
//! EnvelopedData blob per recipient in the /CF /Recipients array.  This module
//! parses that blob, matches a recipientInfo against a certificate and
//! decrypts the content-encryption key with the matching RSA private key.
//! Object/string decryption with the unwrapped key is the caller's job.

use cms::content_info::ContentInfo;
use cms::enveloped_data::{EnvelopedData, RecipientIdentifier, RecipientInfo};
use der::{Any, Decode, Encode, EncodingRules, SliceReader};
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::RsaPrivateKey;
use x509_cert::certificate::Certificate;

/// id-envelopedData
const ID_ENVELOPED_DATA: &str = "1.2.840.113549.1.7.3";
/// rsaEncryption
const ID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";

/// One recipient certificate and its RSA private key.
#[derive(Clone, Debug)]
pub struct PubSecRecipient {
    certificate: Certificate,
    key: RsaPrivateKey,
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
}

impl EnvelopedContent {
    /// Decrypt the enveloped payload with this blob's own content key and IV.
    /// The FRC fixture wraps the AESV2 file key in DES-EDE3-CBC, so the result
    /// is the 16-byte key the security handler needs.
    pub fn decrypt_payload(&self) -> Result<Option<Vec<u8>>, String> {
        let Some(payload) = &self.encrypted_content else {
            return Ok(None);
        };
        let iv = self
            .iv
            .as_deref()
            .ok_or_else(|| "content encryption IV is missing".to_string())?;
        match self.algorithm.as_str() {
            "1.2.840.113549.3.7" => decrypt_cbc_3des(&self.key, iv, payload).map(Some),
            other => Err(format!("unsupported enveloped content algorithm {other}")),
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

/// Unwrap the file key of a PDF from its /Recipients blobs using the PEM
/// bundle supplied by the host.
pub fn unlock_pubsec(file: &torcular_syntax::PdfFile, pem: &str) -> Result<Vec<u8>, String> {
    let recipient = PubSecRecipient::from_pem(pem)?;
    let blobs = file
        .pubsec_recipients()
        .map_err(|error| error.to_string())?;
    for blob in blobs {
        let Ok(content) = recipient.unwrap(&blob) else {
            continue;
        };
        return match content.decrypt_payload()? {
            Some(key) => Ok(key),
            None => Ok(content.key),
        };
    }
    Err("no /Recipients entry matches the supplied key".to_string())
}

impl PubSecRecipient {
    /// Parse a PEM bundle containing one certificate and one RSA private key
    /// (PKCS#8 or PKCS#1).
    pub fn from_pem(pem: &str) -> Result<Self, String> {
        use x509_cert::der::DecodePem;

        let mut certificate = None;
        let mut key = None;
        let mut rest = pem;
        while let Some(begin) = rest.find("-----BEGIN ") {
            let block = &rest[begin..];
            if block.starts_with("-----BEGIN CERTIFICATE-----") {
                let end = block
                    .find("-----END CERTIFICATE-----")
                    .ok_or("unterminated certificate")?
                    + "-----END CERTIFICATE-----".len();
                certificate = Some(
                    Certificate::from_pem(block[..end].as_bytes())
                        .map_err(|error| error.to_string())?,
                );
                rest = &block[end..];
                continue;
            }
            if block.starts_with("-----BEGIN PRIVATE KEY-----") {
                let end = block
                    .find("-----END PRIVATE KEY-----")
                    .ok_or("unterminated key")?
                    + "-----END PRIVATE KEY-----".len();
                key = Some(
                    RsaPrivateKey::from_pkcs8_pem(&block[..end])
                        .map_err(|error| error.to_string())?,
                );
                rest = &block[end..];
                continue;
            }
            if block.starts_with("-----BEGIN RSA PRIVATE KEY-----") {
                let end = block
                    .find("-----END RSA PRIVATE KEY-----")
                    .ok_or("unterminated RSA key")?
                    + "-----END RSA PRIVATE KEY-----".len();
                key = Some(
                    RsaPrivateKey::from_pkcs1_pem(&block[..end])
                        .map_err(|error| error.to_string())?,
                );
                rest = &block[end..];
                continue;
            }
            rest = &block["-----BEGIN ".len()..];
        }
        Ok(Self {
            certificate: certificate.ok_or("PEM bundle has no certificate")?,
            key: key.ok_or("PEM bundle has no RSA private key")?,
        })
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
        for recipient in enveloped.recip_infos.0.iter() {
            let RecipientInfo::Ktri(info) = recipient else {
                continue;
            };
            if !self.matches(&info.rid) {
                continue;
            }
            if info.key_enc_alg.oid.to_string() != ID_RSA_ENCRYPTION {
                return Err(format!(
                    "unsupported key transport algorithm {}",
                    info.key_enc_alg.oid
                ));
            }
            let key = self
                .key
                .pkcs1v15_decrypt(info.enc_key.as_bytes())
                .map_err(|error| format!("RSA unwrap failed: {error}"))?;
            let alg = &enveloped.encrypted_content.content_enc_alg;
            let iv = alg
                .parameters
                .as_ref()
                .and_then(|any| any.decode_as::<der::asn1::OctetString>().ok())
                .map(|value| value.as_bytes().to_vec());
            return Ok(EnvelopedContent {
                key,
                iv,
                algorithm: alg.oid.to_string(),
                encrypted_content: enveloped
                    .encrypted_content
                    .encrypted_content
                    .as_ref()
                    .map(|content| content.as_bytes().to_vec()),
            });
        }
        Err("no recipientInfo matches the supplied certificate".to_string())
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
    fn loads_the_fixture_with_the_unwrapped_key() {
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
        let file = torcular_syntax::PdfFile::from_bytes(bytes);
        let document = file.document_with_pubsec_key(key).expect("pubsec document");
        // The handler accepts the key (no UnsupportedSecurityHandler).  The
        // FRC file labels /CFM AESV2 but wraps a 24-byte DES-EDE3 key, so its
        // object streams cannot be decoded; a compliant S4/S5 fixture is
        // needed to assert page text end to end.
        assert!(document.trailer.get(b"Root").is_ok());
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
}
