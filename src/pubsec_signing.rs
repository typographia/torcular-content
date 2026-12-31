//! Signing identity export for PKCS#12/PEM bundles.

use super::*;
use rsa::pkcs8::EncodePrivateKey;
use x509_cert::certificate::Certificate;
use x509_cert::der::pem::{encode_string, LineEnding};
use x509_cert::der::Encode;

/// PEM material extracted from a recipient identity for PDF signing.
#[derive(Clone, Debug)]
pub struct PubSecSigningIdentity {
    /// PKCS#8 PEM private key (RSA, P-256 or P-384).
    pub key_pkcs8_pem: String,
    /// Signer X.509 certificate PEM.
    pub cert_pem: String,
    /// Remaining bundle certificates (chain) in PEM.
    pub chain_pem: Vec<String>,
}

impl PubSecRecipient {
    /// Additional certificates carried by the bundle (the chain after the
    /// selected signer certificate).
    pub fn certificate_chain(&self) -> &[Certificate] {
        &self.chain
    }

    /// Export the selected identity as PEM for signing: a PKCS#8 private key
    /// (RSA, P-256 or P-384), the signer certificate, and any chain
    /// certificates in bundle order.
    pub fn signing_identity_pem(&self) -> Result<PubSecSigningIdentity, String> {
        let key_der = match &self.key {
            RecipientKey::Rsa(key) => key
                .to_pkcs8_der()
                .map_err(|error| format!("RSA signing key encoding failed: {error}"))?,
            RecipientKey::P256(key) => key
                .to_pkcs8_der()
                .map_err(|error| format!("P-256 signing key encoding failed: {error}"))?,
            RecipientKey::P384(key) => key
                .to_pkcs8_der()
                .map_err(|error| format!("P-384 signing key encoding failed: {error}"))?,
            RecipientKey::P192(_) | RecipientKey::P224(_) | RecipientKey::P521(_) => {
                return Err(
                    "PDF signing supports RSA, P-256 and P-384 keys; this bundle uses another curve"
                        .to_string(),
                );
            }
        };
        let key_pkcs8_pem = encode_string("PRIVATE KEY", LineEnding::LF, key_der.as_bytes())
            .map_err(|error| format!("PKCS#8 PEM encoding failed: {error}"))?;
        let cert_pem = encode_pem("CERTIFICATE", &self.certificate)?;
        let chain_pem = self
            .chain
            .iter()
            .map(|certificate| encode_pem("CERTIFICATE", certificate))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(PubSecSigningIdentity {
            key_pkcs8_pem,
            cert_pem,
            chain_pem,
        })
    }
}

#[cold]
fn describe_other_recipient(ori_type: &impl std::fmt::Display) -> String {
    format!("OtherRecipientInfo (oriType {ori_type})")
}

fn encode_pem(label: &str, certificate: &Certificate) -> Result<String, String> {
    let der = certificate
        .to_der()
        .map_err(|error| format!("certificate DER encoding failed: {error}"))?;
    encode_string(label, LineEnding::LF, &der)
        .map_err(|error| format!("certificate PEM encoding failed: {error}"))
}

/// One recipient certificate and its RSA or EC private key.
#[derive(Clone, Debug)]
pub struct PubSecRecipient {
    certificate: Certificate,
    key: RecipientKey,
    chain: Vec<Certificate>,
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
        Ok(Self {
            certificate,
            key,
            chain: Vec::new(),
        })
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
        let (certificate, key, chain) = p12::parse_pkcs12(bytes, password, None)?;
        Ok(Self {
            certificate,
            key,
            chain,
        })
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
        let (certificate, key, chain) = p12::parse_pkcs12(bytes, password, Some(recipient))?;
        Ok(Self {
            certificate,
            key,
            chain,
        })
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
                    unsupported_recipient_kind
                        .get_or_insert_with(|| describe_other_recipient(&ori.ori_type));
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
                RecipientKey::P192(_) => EcCurve::P192,
                RecipientKey::P224(_) => EcCurve::P224,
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
