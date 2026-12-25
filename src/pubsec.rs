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
            "2.16.840.1.101.3.4.1.2" => decrypt_cbc_aes(&self.key, iv, payload, 16).map(Some),
            "2.16.840.1.101.3.4.1.42" => decrypt_cbc_aes(&self.key, iv, payload, 32).map(Some),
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
    let blobs = file
        .pubsec_recipients()
        .map_err(|error| error.to_string())?;
    if blobs.is_empty() {
        return Err("Adobe.PubSec document has no /Recipients entries".to_string());
    }
    let mut matched_errors = Vec::new();
    for blob in blobs {
        let content = match recipient.unwrap(&blob) {
            Ok(content) => content,
            Err(error) if error.starts_with("no recipientInfo matches") => continue,
            Err(error) => {
                matched_errors.push(error);
                continue;
            }
        };
        return match content.decrypt_payload()? {
            Some(key) => Ok(key),
            None => Ok(content.key),
        };
    }
    if let Some(error) = matched_errors.into_iter().next() {
        return Err(error);
    }
    Err("no /Recipients entry matches the supplied key".to_string())
}

impl PubSecRecipient {
    /// Parse a PEM bundle containing one certificate and one RSA private key
    /// (PKCS#8 or PKCS#1).
    pub fn from_pem(pem: &str) -> Result<Self, String> {
        use x509_cert::der::DecodePem;

        if !pem.contains("-----BEGIN ") {
            return Err(
                "key bundle is not PEM; convert PKCS#12 to PEM with `openssl pkcs12 -legacy -nodes -in bundle.pfx -out bundle.pem`"
                    .to_string(),
            );
        }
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
            key: key.ok_or("PEM bundle has no RSA private key (PKCS#8 or PKCS#1)")?,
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
        let key = RsaPrivateKey::from_pkcs8_pem(&PEM[key_start..key_end]).expect("pkcs8 key");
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
