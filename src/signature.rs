use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier, SignerInfo};
use const_oid::AssociatedOid as _;
use der::asn1::{ObjectIdentifier, OctetString};
use der::{Any, Decode, Encode, EncodingRules, Sequence, SliceReader};
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs1v15::{Signature as RsaSignature, VerifyingKey};
use rsa::signature::Verifier;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};
use x509_cert::certificate::Certificate;
use x509_cert::crl::CertificateList;
use x509_cert::der::asn1::SetOfVec;
use x509_cert::ext::pkix::KeyUsage;

use crate::forms::SignatureField;

/// Result of checking one CMS signature.  'verified' means the digest over
/// /ByteRange matched and the signer's public key verified the CMS
/// signature.  It does **not** mean the certificate chains to a trusted root;
/// trust policy is deliberately a separate decision.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureVerification {
    pub verified: bool,
    /// verified, unsigned, failed or unsupported.
    pub status: String,
    pub error: Option<String>,
    pub signer_subject: Option<String>,
    pub signer_issuer: Option<String>,
    pub digest_algorithm: Option<String>,
    pub signed_attributes: bool,
    /// Result of the host-supplied trust provider.  False with the default
    /// `NoTrust` policy.
    pub certificate_trusted: bool,
    /// Why the provider rejected the signer, when it did.
    pub trust_error: Option<String>,
    /// SHA-256 fingerprint of the signer certificate (hex).
    pub signer_sha256: Option<String>,
}

/// Trust decision from an external policy provider.  The engine has already
/// verified the CMS signature and digest at this point; this only answers
/// whether the signer certificate is acceptable for the current host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustDecision {
    pub trusted: bool,
    pub error: Option<String>,
}

impl TrustDecision {
    pub fn trusted() -> Self {
        Self {
            trusted: true,
            error: None,
        }
    }

    pub fn untrusted(reason: impl Into<String>) -> Self {
        Self {
            trusted: false,
            error: Some(reason.into()),
        }
    }
}

/// Host-supplied trust policy.  Native CLIs can load a PEM store, browsers can
/// pin signer SHA-256 fingerprints from their own settings, and an embedder
/// can implement a private PKI policy.  The engine never assumes a root store.
pub trait SignatureTrustProvider {
    fn evaluate(&self, signer: &Certificate, chain: &[Certificate]) -> TrustDecision;
}

/// Default policy: signature cryptography may verify, but no certificate is
/// trusted.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoTrust;

impl SignatureTrustProvider for NoTrust {
    fn evaluate(&self, _signer: &Certificate, _chain: &[Certificate]) -> TrustDecision {
        TrustDecision::untrusted("no trust provider configured")
    }
}

/// A simple external policy: accept only certificates whose SHA-256
/// fingerprint is in the supplied list.  Fingerprints are compared against
/// the signer certificate; the chain is available to custom providers.
#[derive(Clone, Debug, Default)]
pub struct FingerprintTrust {
    fingerprints: Vec<String>,
}

impl FingerprintTrust {
    pub fn new(fingerprints: impl IntoIterator<Item = String>) -> Self {
        Self {
            fingerprints: fingerprints
                .into_iter()
                .map(normalize_fingerprint)
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.fingerprints.is_empty()
    }
}

impl SignatureTrustProvider for FingerprintTrust {
    fn evaluate(&self, signer: &Certificate, _chain: &[Certificate]) -> TrustDecision {
        let Some(der) = signer.to_der().ok() else {
            return TrustDecision::untrusted("cannot encode signer certificate");
        };
        let fingerprint = sha256_hex(&der);
        if self.fingerprints.iter().any(|known| known == &fingerprint) {
            TrustDecision::trusted()
        } else {
            TrustDecision::untrusted(format!("signer SHA-256 {fingerprint} is not pinned"))
        }
    }
}

pub fn signer_fingerprint(signer: &Certificate) -> Option<String> {
    signer.to_der().ok().map(|der| sha256_hex(&der))
}

fn normalize_fingerprint(value: String) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

impl SignatureField {
    fn signer_identifier_kind(&self) -> &'static str {
        // Parsing is repeated cheaply; this keeps the pre-check independent of
        // the trust decision below.
        let Ok(contents) = normalize_contents(&self.contents) else {
            return "unknown";
        };
        let Ok(info) = parse_content_info(&contents) else {
            return "unknown";
        };
        let Ok(data) = parse_signed_data(&info.content) else {
            return "unknown";
        };
        let Some(signer) = data.signer_infos.0.iter().next() else {
            return "unknown";
        };
        match signer.sid {
            SignerIdentifier::SubjectKeyIdentifier(_) => "subject-key-identifier",
            SignerIdentifier::IssuerAndSerialNumber(_) => "issuer-and-serial",
        }
    }

    /// Verify the detached CMS/PKCS#7 blob against 'file'.  Only RSA
    /// PKCS#1 v1.5 signatures are supported; other algorithms return
    /// unsupported rather than a false positive.
    pub fn verify(&self, file: &[u8]) -> SignatureVerification {
        self.verify_with_trust(file, &NoTrust)
    }

    /// Verify the CMS signature and then ask trust whether the signer
    /// certificate is acceptable.  The trust provider is evaluated only after
    /// the cryptographic checks pass.
    pub fn verify_with_trust(
        &self,
        file: &[u8],
        trust: &dyn SignatureTrustProvider,
    ) -> SignatureVerification {
        let mut out = SignatureVerification::default();
        if !self.signed {
            out.status = "unsigned".to_string();
            return out;
        }
        if self.sub_filter.as_deref() == Some("ETSI.RFC3161") {
            return self.verify_timestamp(file, trust);
        }
        if matches!(
            self.sub_filter.as_deref(),
            Some("adbe.x509.rsa_sha1") | Some("adbe.pkcs7.sha1")
        ) {
            return unsupported(format!(
                "SubFilter {}",
                self.sub_filter.as_deref().unwrap_or_default()
            ));
        }
        if matches!(self.signer_identifier_kind(), "subject-key-identifier") {
            return unsupported("subjectKeyIdentifier signer".to_string());
        }
        let contents = match normalize_contents(&self.contents) {
            Ok(contents) => contents,
            Err(error) => return failed(error),
        };
        let info = match parse_content_info(&contents) {
            Ok(info) => info,
            Err(error) => return failed(format!("CMS parse: {error}")),
        };
        if info.content_type != const_oid::db::rfc5911::ID_SIGNED_DATA {
            return failed(format!("CMS content type {}", info.content_type));
        }
        let signed_data = match parse_signed_data(&info.content) {
            Ok(data) => data,
            Err(error) => return failed(format!("SignedData parse: {error}")),
        };
        if signed_data.encap_content_info.econtent.is_some() {
            return unsupported("attached CMS content".to_string());
        }
        let content = match byte_range_content(&self.byte_range, file) {
            Ok(content) => content,
            Err(error) => return failed(error),
        };
        let signer = match signed_data.signer_infos.0.iter().next() {
            Some(signer) => signer,
            None => return failed("SignedData has no SignerInfo".to_string()),
        };
        out.signed_attributes = signer.signed_attrs.is_some();
        out.digest_algorithm = Some(signer.digest_alg.oid.to_string());
        let (kind, digest) = match digest_kind(&signer.digest_alg.oid) {
            Some(kind) => (kind, digest_bytes(kind, &content)),
            None => return unsupported(format!("digest algorithm {}", signer.digest_alg.oid)),
        };
        let message = match &signer.signed_attrs {
            Some(attributes) => {
                if let Some(expected) = message_digest(attributes) {
                    if expected.as_slice() != digest.as_slice() {
                        return failed("messageDigest does not match /ByteRange".to_string());
                    }
                } else {
                    return failed("signed attributes have no messageDigest".to_string());
                }
                match attributes.to_der() {
                    Ok(encoded) => encoded,
                    Err(error) => return failed(format!("signed attributes DER: {error}")),
                }
            }
            None => content,
        };
        let certificate = match find_certificate(&signed_data, signer) {
            Some(certificate) => certificate,
            None => return failed("signer certificate not found".to_string()),
        };
        out.signer_subject = Some(certificate.tbs_certificate().subject().to_string());
        out.signer_issuer = Some(certificate.tbs_certificate().issuer().to_string());
        let signature_oid = signer.signature_algorithm.oid.to_string();
        if rsa_signature_algorithm(&signature_oid) {
            let key_bytes = certificate
                .tbs_certificate()
                .subject_public_key_info()
                .subject_public_key
                .raw_bytes()
                .to_vec();
            let Some(public_key) = rsa::RsaPublicKey::from_pkcs1_der(&key_bytes).ok() else {
                return failed("signer public key is not RSA".to_string());
            };
            let signature = match RsaSignature::try_from(signer.signature.as_bytes()) {
                Ok(signature) => signature,
                Err(error) => return failed(format!("RSA signature encoding: {error}")),
            };
            let verified = match kind {
                DigestKind::Sha1 => {
                    VerifyingKey::<Sha1>::new(public_key).verify(&message, &signature)
                }
                DigestKind::Sha256 => {
                    VerifyingKey::<Sha256>::new(public_key).verify(&message, &signature)
                }
                DigestKind::Sha384 => {
                    VerifyingKey::<Sha384>::new(public_key).verify(&message, &signature)
                }
                DigestKind::Sha512 => {
                    VerifyingKey::<Sha512>::new(public_key).verify(&message, &signature)
                }
            };
            if verified.is_err() {
                return failed("signer signature does not verify".to_string());
            }
        } else if ecdsa_signature_algorithm(&signature_oid) {
            if let Err(error) = verify_ecdsa(certificate, &message, signer, kind) {
                return failed(error);
            }
        } else {
            return unsupported(format!("signature algorithm {}", signature_oid));
        }
        out.verified = true;
        out.status = "verified".to_string();
        out.signer_sha256 = signer_fingerprint(certificate);
        let decision = trust.evaluate(certificate, &certificate_chain(&signed_data));
        out.certificate_trusted = decision.trusted;
        out.trust_error = decision.error;
        out
    }
}

impl SignatureField {
    /// Verify an RFC 3161 document timestamp (SubFilter ETSI.RFC3161).  The
    /// token is an attached CMS SignedData whose eContent is a TSTInfo; the
    /// ByteRange digest is carried in messageImprint instead of a detached
    /// messageDigest attribute.
    fn verify_timestamp(
        &self,
        file: &[u8],
        trust: &dyn SignatureTrustProvider,
    ) -> SignatureVerification {
        let mut out = SignatureVerification::default();
        let contents = match normalize_contents(&self.contents) {
            Ok(contents) => contents,
            Err(error) => return failed(error),
        };
        let info = match parse_content_info(&contents) {
            Ok(info) => info,
            Err(error) => return failed(format!("CMS parse: {error}")),
        };
        if info.content_type != const_oid::db::rfc5911::ID_SIGNED_DATA {
            return failed(format!("CMS content type {}", info.content_type));
        }
        let signed_data = match parse_signed_data(&info.content) {
            Ok(data) => data,
            Err(error) => return failed(format!("SignedData parse: {error}")),
        };
        if signed_data.encap_content_info.econtent_type.to_string() != ID_CT_TSTINFO {
            return failed(format!(
                "timestamp eContent type {}",
                signed_data.encap_content_info.econtent_type
            ));
        }
        let Some(econtent) = signed_data.encap_content_info.econtent.as_ref() else {
            return failed("timestamp token has no eContent".to_string());
        };
        let tst = match econtent_bytes(econtent) {
            Ok(tst) => tst,
            Err(error) => return failed(error),
        };
        let (imprint_oid, imprint, gen_time) = match parse_tst_info(&tst) {
            Ok(parsed) => parsed,
            Err(error) => return failed(format!("TSTInfo parse: {error}")),
        };
        let content = match byte_range_content(&self.byte_range, file) {
            Ok(content) => content,
            Err(error) => return failed(error),
        };
        let Some(imprint_kind) = digest_kind(&imprint_oid) else {
            return unsupported(format!("timestamp hash algorithm {imprint_oid}"));
        };
        if digest_bytes(imprint_kind, &content).as_slice() != imprint.as_slice() {
            return failed("timestamp messageImprint does not match /ByteRange".to_string());
        }
        let signer = match signed_data.signer_infos.0.iter().next() {
            Some(signer) => signer,
            None => return failed("SignedData has no SignerInfo".to_string()),
        };
        let Some(kind) = digest_kind(&signer.digest_alg.oid) else {
            return unsupported(format!("digest algorithm {}", signer.digest_alg.oid));
        };
        out.signed_attributes = signer.signed_attrs.is_some();
        out.digest_algorithm = Some(signer.digest_alg.oid.to_string());
        let message = match &signer.signed_attrs {
            Some(attributes) => {
                let Some(expected) = message_digest(attributes) else {
                    return failed("signed attributes have no messageDigest".to_string());
                };
                let digest = digest_bytes(kind, &tst);
                if expected.as_slice() != digest.as_slice() {
                    return failed("messageDigest does not match TSTInfo".to_string());
                }
                match attributes.to_der() {
                    Ok(encoded) => encoded,
                    Err(error) => return failed(format!("signed attributes DER: {error}")),
                }
            }
            None => tst,
        };
        let certificate = match find_certificate(&signed_data, signer) {
            Some(certificate) => certificate,
            None => return failed("timestamp signer certificate not found".to_string()),
        };
        out.signer_subject = Some(certificate.tbs_certificate().subject().to_string());
        out.signer_issuer = Some(certificate.tbs_certificate().issuer().to_string());
        let signature_oid = signer.signature_algorithm.oid.to_string();
        if rsa_signature_algorithm(&signature_oid) {
            let key_bytes = certificate
                .tbs_certificate()
                .subject_public_key_info()
                .subject_public_key
                .raw_bytes()
                .to_vec();
            let Some(public_key) = rsa::RsaPublicKey::from_pkcs1_der(&key_bytes).ok() else {
                return failed("timestamp signer public key is not RSA".to_string());
            };
            let signature = match RsaSignature::try_from(signer.signature.as_bytes()) {
                Ok(signature) => signature,
                Err(error) => return failed(format!("RSA signature encoding: {error}")),
            };
            let verified = match kind {
                DigestKind::Sha1 => {
                    VerifyingKey::<Sha1>::new(public_key).verify(&message, &signature)
                }
                DigestKind::Sha256 => {
                    VerifyingKey::<Sha256>::new(public_key).verify(&message, &signature)
                }
                DigestKind::Sha384 => {
                    VerifyingKey::<Sha384>::new(public_key).verify(&message, &signature)
                }
                DigestKind::Sha512 => {
                    VerifyingKey::<Sha512>::new(public_key).verify(&message, &signature)
                }
            };
            if verified.is_err() {
                return failed("timestamp signature does not verify".to_string());
            }
        } else if ecdsa_signature_algorithm(&signature_oid) {
            if let Err(error) = verify_ecdsa(certificate, &message, signer, kind) {
                return failed(error);
            }
        } else {
            return unsupported(format!("signature algorithm {signature_oid}"));
        }
        let validity = certificate.tbs_certificate().validity();
        let not_before = validity.not_before.to_unix_duration().as_secs() as i64;
        let not_after = validity.not_after.to_unix_duration().as_secs() as i64;
        if gen_time < not_before || gen_time > not_after {
            return failed("timestamp time is outside the signer certificate validity".to_string());
        }
        out.verified = true;
        out.status = "verified".to_string();
        out.signer_sha256 = signer_fingerprint(certificate);
        let decision = trust.evaluate(certificate, &certificate_chain(&signed_data));
        out.certificate_trusted = decision.trusted;
        out.trust_error = decision.error;
        out
    }
}

const ID_CT_TSTINFO: &str = "1.2.840.113549.1.9.16.1.4";

#[derive(Clone, Debug, Sequence)]
struct MessageImprint {
    hash_algorithm: x509_cert::spki::AlgorithmIdentifierOwned,
    hashed_message: OctetString,
}

fn econtent_bytes(any: &Any) -> Result<Vec<u8>, String> {
    if let Ok(octets) = any.decode_as::<OctetString>() {
        return Ok(octets.as_bytes().to_vec());
    }
    let mut reader = SliceReader::new(any.value()).map_err(|error| error.to_string())?;
    let inner = Any::decode(&mut reader).map_err(|error| error.to_string())?;
    let octets = inner
        .decode_as::<OctetString>()
        .map_err(|error| error.to_string())?;
    Ok(octets.as_bytes().to_vec())
}

fn parse_tst_info(der: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>, i64), String> {
    let mut reader = SliceReader::new(der).map_err(|error| error.to_string())?;
    let outer = Any::decode(&mut reader).map_err(|error| error.to_string())?;
    let mut inner = SliceReader::new(outer.value()).map_err(|error| error.to_string())?;
    let _version = Any::decode(&mut inner).map_err(|error| error.to_string())?;
    let _policy: ObjectIdentifier =
        ObjectIdentifier::decode(&mut inner).map_err(|error| error.to_string())?;
    let imprint = MessageImprint::decode(&mut inner).map_err(|error| error.to_string())?;
    let _serial = Any::decode(&mut inner).map_err(|error| error.to_string())?;
    let gen_time =
        der::asn1::GeneralizedTime::decode(&mut inner).map_err(|error| error.to_string())?;
    Ok((
        imprint.hash_algorithm.oid,
        imprint.hashed_message.as_bytes().to_vec(),
        gen_time.to_unix_duration().as_secs() as i64,
    ))
}

fn failed(error: String) -> SignatureVerification {
    SignatureVerification {
        status: "failed".to_string(),
        error: Some(error),
        ..SignatureVerification::default()
    }
}

fn unsupported(error: String) -> SignatureVerification {
    SignatureVerification {
        status: "unsupported".to_string(),
        error: Some(error),
        ..SignatureVerification::default()
    }
}

fn normalize_contents(contents: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = contents.to_vec();
    if bytes.iter().all(|byte| byte.is_ascii_hexdigit()) && bytes.len() % 2 == 0 {
        let mut decoded = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.chunks_exact(2) {
            let text = std::str::from_utf8(pair).map_err(|error| error.to_string())?;
            decoded.push(u8::from_str_radix(text, 16).map_err(|error| error.to_string())?);
        }
        bytes = decoded;
    }
    if bytes.is_empty() {
        return Err("empty /Contents".to_string());
    }
    Ok(bytes)
}

fn parse_signed_data(any: &Any) -> Result<SignedData, String> {
    let encoded = any.to_der().map_err(|error| error.to_string())?;
    let mut reader = SliceReader::new_with_encoding_rules(&encoded, EncodingRules::Ber)
        .map_err(|error| error.to_string())?;
    SignedData::decode(&mut reader).map_err(|error| error.to_string())
}

fn parse_content_info(bytes: &[u8]) -> Result<ContentInfo, String> {
    let mut reader = SliceReader::new_with_encoding_rules(bytes, EncodingRules::Ber)
        .map_err(|error| error.to_string())?;
    ContentInfo::decode(&mut reader).map_err(|error| error.to_string())
}

fn byte_range_content(byte_range: &[i64], file: &[u8]) -> Result<Vec<u8>, String> {
    if byte_range.len() < 4 || byte_range.len() % 2 != 0 {
        return Err("invalid /ByteRange".to_string());
    }
    let mut content = Vec::new();
    for pair in byte_range.chunks_exact(2) {
        let (offset, length) = (pair[0], pair[1]);
        if offset < 0 || length < 0 {
            return Err("negative /ByteRange".to_string());
        }
        let start = offset as usize;
        let end = start
            .checked_add(length as usize)
            .ok_or_else(|| "byte range overflow".to_string())?;
        let slice = file
            .get(start..end)
            .ok_or_else(|| "byte range outside file".to_string())?;
        content.extend_from_slice(slice);
    }
    Ok(content)
}

#[derive(Clone, Copy)]
enum DigestKind {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

fn digest_kind(oid: &ObjectIdentifier) -> Option<DigestKind> {
    match oid.to_string().as_str() {
        "1.3.14.3.2.26" => Some(DigestKind::Sha1),
        "2.16.840.1.101.3.4.2.1" => Some(DigestKind::Sha256),
        "2.16.840.1.101.3.4.2.2" => Some(DigestKind::Sha384),
        "2.16.840.1.101.3.4.2.3" => Some(DigestKind::Sha512),
        _ => None,
    }
}

fn digest_bytes(kind: DigestKind, content: &[u8]) -> Vec<u8> {
    match kind {
        DigestKind::Sha1 => Sha1::digest(content).to_vec(),
        DigestKind::Sha256 => Sha256::digest(content).to_vec(),
        DigestKind::Sha384 => Sha384::digest(content).to_vec(),
        DigestKind::Sha512 => Sha512::digest(content).to_vec(),
    }
}

fn message_digest(attributes: &SetOfVec<x509_cert::attr::Attribute>) -> Option<Vec<u8>> {
    let attribute = attributes
        .iter()
        .find(|attribute| attribute.oid == const_oid::db::rfc5911::ID_MESSAGE_DIGEST)?;
    let value = attribute.values.iter().next()?;
    let digest: OctetString = value.decode_as().ok()?;
    Some(digest.as_bytes().to_vec())
}

fn rsa_signature_algorithm(oid: &str) -> bool {
    matches!(
        oid,
        "1.2.840.113549.1.1.1"
            | "1.2.840.113549.1.1.5"
            | "1.2.840.113549.1.1.11"
            | "1.2.840.113549.1.1.12"
            | "1.2.840.113549.1.1.13"
    )
}

fn ecdsa_signature_algorithm(oid: &str) -> bool {
    matches!(
        oid,
        "1.2.840.10045.4.1" | "1.2.840.10045.4.3.2" | "1.2.840.10045.4.3.3" | "1.2.840.10045.4.3.4"
    )
}

fn verify_ecdsa(
    certificate: &Certificate,
    message: &[u8],
    signer: &SignerInfo,
    kind: DigestKind,
) -> Result<(), String> {
    use p256::ecdsa::signature::hazmat::PrehashVerifier;
    use p256::pkcs8::DecodePublicKey as _;

    let spki = certificate
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|error| format!("SPKI DER: {error}"))?;
    let digest = digest_bytes(kind, message);
    let signature_bytes = signer.signature.as_bytes();
    if let Ok(key) = p256::ecdsa::VerifyingKey::from_public_key_der(&spki) {
        if let Ok(signature) = p256::ecdsa::Signature::from_der(signature_bytes) {
            return key
                .verify_prehash(&digest, &signature)
                .map_err(|_| "ECDSA P-256 signature does not verify".to_string());
        }
    }
    if let Ok(key) = p384::ecdsa::VerifyingKey::from_public_key_der(&spki) {
        if let Ok(signature) = p384::ecdsa::Signature::from_der(signature_bytes) {
            return key
                .verify_prehash(&digest, &signature)
                .map_err(|_| "ECDSA P-384 signature does not verify".to_string());
        }
    }
    Err("ECDSA curve or signature encoding is unsupported".to_string())
}

fn certificate_chain(signed_data: &SignedData) -> Vec<Certificate> {
    signed_data
        .certificates
        .as_ref()
        .map(|certificates| {
            certificates
                .0
                .iter()
                .filter_map(|choice| match choice {
                    cms::cert::CertificateChoices::Certificate(certificate) => {
                        Some(certificate.clone())
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn find_certificate<'a>(
    signed_data: &'a SignedData,
    signer: &SignerInfo,
) -> Option<&'a Certificate> {
    let certificates = signed_data.certificates.as_ref()?;
    for choice in certificates.0.iter() {
        let cms::cert::CertificateChoices::Certificate(certificate) = choice else {
            continue;
        };
        let matches = match &signer.sid {
            SignerIdentifier::IssuerAndSerialNumber(id) => {
                certificate.tbs_certificate().issuer() == &id.issuer
                    && certificate.tbs_certificate().serial_number() == &id.serial_number
            }
            SignerIdentifier::SubjectKeyIdentifier(_) => false,
        };
        if matches {
            return Some(certificate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forms::SignatureField;

    const DATA: &[u8] = b"torcular ecdsa test";

    fn ecdsa_field() -> SignatureField {
        SignatureField {
            name: "EC".to_string(),
            signed: true,
            sub_filter: Some("adbe.pkcs7.detached".to_string()),
            byte_range: vec![0, DATA.len() as i64, DATA.len() as i64, 0],
            contents: include_bytes!("../tests/fixtures/ecdsa.der").to_vec(),
            ..SignatureField::default()
        }
    }

    fn timestamp_field() -> SignatureField {
        SignatureField {
            name: "TS".to_string(),
            signed: true,
            sub_filter: Some("ETSI.RFC3161".to_string()),
            byte_range: vec![0, DATA.len() as i64, DATA.len() as i64, 0],
            contents: include_bytes!("../tests/fixtures/timestamp.tsr").to_vec(),
            ..SignatureField::default()
        }
    }

    #[test]
    fn verifies_an_rfc3161_document_timestamp_and_rejects_tampering() {
        let result = timestamp_field().verify(DATA);
        assert!(result.verified, "{:?}", result.error);
        assert_eq!(result.status, "verified");
        assert_eq!(result.signer_subject.as_deref(), Some("CN=Torcular TSA"));
        assert_eq!(
            result.digest_algorithm.as_deref(),
            Some("2.16.840.1.101.3.4.2.1")
        );
        assert!(!result.certificate_trusted);
        let trust = ChainTrust::from_pem(include_str!("../tests/fixtures/ocsp_ca.pem")).unwrap();
        let trusted = timestamp_field().verify_with_trust(DATA, &trust);
        assert!(trusted.certificate_trusted, "{:?}", trusted.trust_error);

        let mut tampered = DATA.to_vec();
        tampered[0] ^= 1;
        let result = timestamp_field().verify(&tampered);
        assert!(!result.verified);
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("messageImprint"),
            "{:?}",
            result.error
        );
    }

    #[test]
    fn verifies_ecdsa_cms_and_detects_tampering() {
        let result = ecdsa_field().verify(DATA);
        assert!(result.verified, "{:?}", result.error);
        assert_eq!(result.status, "verified");
        assert_eq!(result.signer_subject.as_deref(), Some("CN=EC Test"));
        assert!(!result.certificate_trusted);
        let fingerprint = result.signer_sha256.clone().unwrap();
        let trusted =
            ecdsa_field().verify_with_trust(DATA, &FingerprintTrust::new([fingerprint.clone()]));
        assert!(trusted.certificate_trusted, "{:?}", trusted.trust_error);
        let rejected =
            ecdsa_field().verify_with_trust(DATA, &FingerprintTrust::new(["0000".to_string()]));
        assert!(!rejected.certificate_trusted);
        assert!(rejected.trust_error.is_some());

        let mut tampered = DATA.to_vec();
        tampered[0] ^= 1;
        let result = ecdsa_field().verify(&tampered);
        assert!(!result.verified);
        assert_eq!(result.status, "failed");
    }
}

/// Chain-of-trust policy anchored at an explicit root set.  This is a
/// deliberately small RFC 5280 subset: issuer/subject path construction,
/// certificate signature verification, validity windows and BasicConstraints
/// CA on intermediates.  KeyUsage, name constraints, CRL/OCSP and timestamps
/// are policy extensions left to a later provider.
#[derive(Clone, Debug, Default)]
pub struct ChainTrust {
    roots: Vec<Certificate>,
    crls: Vec<CertificateList>,
    ocsp: Vec<crate::ocsp::OcspResponse>,
    require_crl: bool,
}

impl ChainTrust {
    pub fn new(roots: Vec<Certificate>) -> Self {
        Self {
            roots,
            crls: Vec::new(),
            ocsp: Vec::new(),
            require_crl: false,
        }
    }

    /// Attach CRLs.  A supplied CRL is checked for every non-root certificate;
    /// with require_crl true a missing CRL rejects the chain.
    pub fn with_crls(mut self, crls: Vec<CertificateList>) -> Self {
        self.crls = crls;
        self
    }

    pub fn require_crl(mut self, require: bool) -> Self {
        self.require_crl = require;
        self
    }

    /// Attach parsed OCSP responses.  A good response that matches a
    /// certificate satisfies the revocation check without a CRL; a revoked or
    /// unknown response rejects the chain.
    pub fn with_ocsp(mut self, responses: Vec<crate::ocsp::OcspResponse>) -> Self {
        self.ocsp = responses;
        self
    }

    pub fn from_der(roots: impl IntoIterator<Item = Vec<u8>>) -> Result<Self, String> {
        let roots = roots
            .into_iter()
            .map(|der| Certificate::from_der(&der).map_err(|error| error.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(roots))
    }

    /// Parse PEM CERTIFICATE and X509 CRL blocks from one bundle.
    pub fn from_pem(text: &str) -> Result<Self, String> {
        use x509_cert::der::DecodePem;

        let mut roots = Vec::new();
        let mut crls = Vec::new();
        let mut rest = text;
        loop {
            let cert = rest.find("-----BEGIN CERTIFICATE-----");
            let crl = rest.find("-----BEGIN X509 CRL-----");
            let (begin, is_crl) = match (cert, crl) {
                (None, None) => break,
                (Some(cert), None) => (cert, false),
                (None, Some(crl)) => (crl, true),
                (Some(cert), Some(crl)) if cert < crl => (cert, false),
                (Some(_), Some(crl)) => (crl, true),
            };
            let block = &rest[begin..];
            let (end_marker, label) = if is_crl {
                ("-----END X509 CRL-----", "CRL")
            } else {
                ("-----END CERTIFICATE-----", "certificate")
            };
            let Some(end) = block.find(end_marker) else {
                return Err(format!("unterminated PEM {label}"));
            };
            let end = end + end_marker.len();
            if is_crl {
                crls.push(
                    CertificateList::from_pem(block[..end].as_bytes())
                        .map_err(|error| error.to_string())?,
                );
            } else {
                roots.push(
                    Certificate::from_pem(block[..end].as_bytes())
                        .map_err(|error| error.to_string())?,
                );
            }
            rest = &block[end..];
        }
        if roots.is_empty() {
            return Err("no PEM certificates found".to_string());
        }
        Ok(Self::new(roots).with_crls(crls))
    }

    pub fn len(&self) -> usize {
        self.roots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }
}

impl SignatureTrustProvider for ChainTrust {
    fn evaluate(&self, signer: &Certificate, chain: &[Certificate]) -> TrustDecision {
        if self.roots.is_empty() {
            return TrustDecision::untrusted("trust store is empty");
        }
        match chain_to_root(
            signer,
            chain,
            &self.roots,
            &self.crls,
            &self.ocsp,
            self.require_crl,
        ) {
            Ok(()) => TrustDecision::trusted(),
            Err(error) => TrustDecision::untrusted(error),
        }
    }
}

fn chain_to_root(
    signer: &Certificate,
    chain: &[Certificate],
    roots: &[Certificate],
    crls: &[CertificateList],
    ocsp: &[crate::ocsp::OcspResponse],
    require_crl: bool,
) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    check_validity(signer, now)?;
    check_signer_usage(signer)?;
    if is_root(signer, roots) {
        return Ok(());
    }
    let mut current = signer.clone();
    let mut constraints = Vec::new();
    for _ in 0..8 {
        let Some(issuer) = chain.iter().chain(roots).find(|candidate| {
            candidate.tbs_certificate().subject() == current.tbs_certificate().issuer()
                && !same_certificate(candidate, &current)
        }) else {
            return Err("issuer certificate not found".to_string());
        };
        verify_certificate_signature(&current, issuer)?;
        check_revocation(&current, issuer, crls, ocsp, require_crl, now)?;
        check_validity(issuer, now)?;
        if let Some(constraint) = name_constraints(issuer)? {
            constraints.push(constraint);
            for constraint in &constraints {
                check_name_constraints(constraint, &current)?;
            }
        }
        if is_root(issuer, roots) {
            return Ok(());
        }
        check_ca(issuer)?;
        check_key_usage(issuer, true)?;
        current = issuer.clone();
    }
    Err("certificate chain exceeds eight issuers".to_string())
}

fn same_certificate(left: &Certificate, right: &Certificate) -> bool {
    left.to_der().ok() == right.to_der().ok()
}

fn is_root(certificate: &Certificate, roots: &[Certificate]) -> bool {
    roots.iter().any(|root| same_certificate(certificate, root))
}

fn check_validity(certificate: &Certificate, now: std::time::Duration) -> Result<(), String> {
    let validity = certificate.tbs_certificate().validity();
    let not_before = validity.not_before.to_unix_duration();
    let not_after = validity.not_after.to_unix_duration();
    if now < not_before {
        return Err("certificate is not yet valid".to_string());
    }
    if now > not_after {
        return Err("certificate has expired".to_string());
    }
    Ok(())
}

fn check_ca(certificate: &Certificate) -> Result<(), String> {
    let Some(extensions) = certificate.tbs_certificate().extensions() else {
        return Err("intermediate has no BasicConstraints".to_string());
    };
    for extension in extensions {
        if extension.extn_id != x509_cert::ext::pkix::BasicConstraints::OID {
            continue;
        }
        let constraints =
            x509_cert::ext::pkix::BasicConstraints::from_der(extension.extn_value.as_bytes())
                .map_err(|error| error.to_string())?;
        return if constraints.ca {
            Ok(())
        } else {
            Err("issuer is not a CA".to_string())
        };
    }
    Err("intermediate has no BasicConstraints".to_string())
}

fn certificate_digest_kind(oid: &str) -> Option<DigestKind> {
    match oid {
        "1.2.840.113549.1.1.5" | "1.2.840.10045.4.1" | "1.3.14.3.2.26" => Some(DigestKind::Sha1),
        "1.2.840.113549.1.1.11" | "1.2.840.10045.4.3.2" | "2.16.840.1.101.3.4.2.1" => {
            Some(DigestKind::Sha256)
        }
        "1.2.840.113549.1.1.12" | "1.2.840.10045.4.3.3" | "2.16.840.1.101.3.4.2.2" => {
            Some(DigestKind::Sha384)
        }
        "1.2.840.113549.1.1.13" | "1.2.840.10045.4.3.4" | "2.16.840.1.101.3.4.2.3" => {
            Some(DigestKind::Sha512)
        }
        _ => None,
    }
}

fn verify_certificate_signature(
    certificate: &Certificate,
    issuer: &Certificate,
) -> Result<(), String> {
    let algorithm = certificate.signature_algorithm().oid.to_string();
    let tbs = certificate
        .tbs_certificate()
        .to_der()
        .map_err(|error| error.to_string())?;
    verify_signed_data(
        &tbs,
        &algorithm,
        certificate.signature().raw_bytes(),
        issuer,
    )
}

pub(crate) fn verify_signed_data(
    tbs: &[u8],
    algorithm: &str,
    signature: &[u8],
    issuer: &Certificate,
) -> Result<(), String> {
    use p256::ecdsa::signature::hazmat::PrehashVerifier;
    use p256::pkcs8::DecodePublicKey as _;

    let Some(kind) = certificate_digest_kind(algorithm) else {
        return Err(format!("unsupported signature algorithm {algorithm}"));
    };
    let spki = issuer
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|error| error.to_string())?;
    if rsa_signature_algorithm(algorithm) {
        let Some(key) = spki_key(&spki) else {
            return Err("issuer public key is not RSA".to_string());
        };
        let signature = RsaSignature::try_from(signature).map_err(|error| error.to_string())?;
        let result = match kind {
            DigestKind::Sha1 => VerifyingKey::<Sha1>::new(key).verify(tbs, &signature),
            DigestKind::Sha256 => VerifyingKey::<Sha256>::new(key).verify(tbs, &signature),
            DigestKind::Sha384 => VerifyingKey::<Sha384>::new(key).verify(tbs, &signature),
            DigestKind::Sha512 => VerifyingKey::<Sha512>::new(key).verify(tbs, &signature),
        };
        return result.map_err(|_| "signature does not verify".to_string());
    }
    if ecdsa_signature_algorithm(algorithm) {
        let digest = digest_bytes(kind, tbs);
        if let Ok(key) = p256::ecdsa::VerifyingKey::from_public_key_der(&spki) {
            if let Ok(signature) = p256::ecdsa::Signature::from_der(signature) {
                return key
                    .verify_prehash(&digest, &signature)
                    .map_err(|_| "ECDSA signature does not verify".to_string());
            }
        }
        if let Ok(key) = p384::ecdsa::VerifyingKey::from_public_key_der(&spki) {
            if let Ok(signature) = p384::ecdsa::Signature::from_der(signature) {
                return key
                    .verify_prehash(&digest, &signature)
                    .map_err(|_| "ECDSA signature does not verify".to_string());
            }
        }
        return Err("unsupported ECDSA curve".to_string());
    }
    Err(format!("unsupported signature algorithm {algorithm}"))
}

fn check_revocation(
    certificate: &Certificate,
    issuer: &Certificate,
    crls: &[CertificateList],
    ocsp: &[crate::ocsp::OcspResponse],
    require_crl: bool,
    now: std::time::Duration,
) -> Result<(), String> {
    // OCSP is authoritative when a response applies to this certificate; a
    // good response replaces the CRL check entirely.
    let mut ocsp_applied = false;
    for response in ocsp {
        if !response.applies_to(certificate, issuer) {
            continue;
        }
        ocsp_applied = true;
        response.check(certificate, issuer, now.as_secs() as i64)?;
    }
    if ocsp_applied {
        return Ok(());
    }
    let mut found = false;
    for crl in crls {
        if crl.tbs_cert_list.issuer != *issuer.tbs_certificate().subject() {
            continue;
        }
        found = true;
        let algorithm = crl.signature_algorithm.oid.to_string();
        let tbs = crl
            .tbs_cert_list
            .to_der()
            .map_err(|error| error.to_string())?;
        verify_signed_data(&tbs, &algorithm, crl.signature.raw_bytes(), issuer)?;
        if now < crl.tbs_cert_list.this_update.to_unix_duration() {
            return Err("CRL is not yet valid".to_string());
        }
        if let Some(next) = crl.tbs_cert_list.next_update {
            if now > next.to_unix_duration() {
                return Err("CRL has expired".to_string());
            }
        }
        if let Some(revoked) = &crl.tbs_cert_list.revoked_certificates {
            for entry in revoked {
                if entry.serial_number == *certificate.tbs_certificate().serial_number() {
                    return Err("certificate is revoked".to_string());
                }
            }
        }
    }
    if require_crl && !found {
        return Err("no CRL for issuer".to_string());
    }
    Ok(())
}

/// RFC 5280 4.2.1.3/4.2.1.12 policy for a document signer: when KeyUsage is
/// present it must allow digital signatures, and when ExtendedKeyUsage is
/// present it must include a signing purpose.  A certificate with neither
/// extension is accepted (legacy signers).
fn check_signer_usage(certificate: &Certificate) -> Result<(), String> {
    let Some(extensions) = certificate.tbs_certificate().extensions() else {
        return Ok(());
    };
    for extension in extensions {
        if extension.extn_id == KeyUsage::OID {
            let usage = KeyUsage::from_der(extension.extn_value.as_bytes())
                .map_err(|error| error.to_string())?;
            if !usage.digital_signature() && !usage.non_repudiation() {
                return Err(
                    "signer certificate KeyUsage lacks digitalSignature/nonRepudiation".to_string(),
                );
            }
        }
        if extension.extn_id == x509_cert::ext::pkix::ExtendedKeyUsage::OID {
            let usage =
                x509_cert::ext::pkix::ExtendedKeyUsage::from_der(extension.extn_value.as_bytes())
                    .map_err(|error| error.to_string())?;
            let allowed = usage.0.iter().any(|oid| {
                matches!(
                    oid.to_string().as_str(),
                    // documentSigning, emailProtection, codeSigning,
                    // timeStamping, anyExtendedKeyUsage
                    "1.3.6.1.5.5.7.3.36"
                        | "1.3.6.1.5.5.7.3.4"
                        | "1.3.6.1.5.5.7.3.3"
                        | "1.3.6.1.5.5.7.3.8"
                        | "2.5.29.37.0"
                )
            });
            if !allowed {
                return Err(
                    "signer certificate ExtendedKeyUsage does not allow document signing"
                        .to_string(),
                );
            }
        }
    }
    Ok(())
}

fn name_constraints(
    certificate: &Certificate,
) -> Result<Option<x509_cert::ext::pkix::NameConstraints>, String> {
    let Some(extensions) = certificate.tbs_certificate().extensions() else {
        return Ok(None);
    };
    for extension in extensions {
        if extension.extn_id == x509_cert::ext::pkix::NameConstraints::OID {
            let constraints =
                x509_cert::ext::pkix::NameConstraints::from_der(extension.extn_value.as_bytes())
                    .map_err(|error| error.to_string())?;
            return Ok(Some(constraints));
        }
    }
    Ok(None)
}

/// Enforce the directoryName subtrees of an RFC 5280 NameConstraints
/// extension.  Only directoryName subtrees are checked; DNS/IP/email
/// constraints are irrelevant for a document signer and are ignored.
fn check_name_constraints(
    constraints: &x509_cert::ext::pkix::NameConstraints,
    certificate: &Certificate,
) -> Result<(), String> {
    use x509_cert::ext::pkix::name::GeneralName;

    let subject = certificate.tbs_certificate().subject();
    if let Some(excluded) = &constraints.excluded_subtrees {
        for subtree in excluded {
            if let GeneralName::DirectoryName(base) = &subtree.base {
                if dn_within(subject, base) {
                    return Err(
                        "certificate subject is in an excluded name-constraint subtree".to_string(),
                    );
                }
            }
        }
    }
    if let Some(permitted) = &constraints.permitted_subtrees {
        let mut applies = false;
        let mut inside = false;
        for subtree in permitted {
            if let GeneralName::DirectoryName(base) = &subtree.base {
                applies = true;
                if dn_within(subject, base) {
                    inside = true;
                }
            }
        }
        if applies && !inside {
            return Err(
                "certificate subject is outside the permitted name-constraint subtrees".to_string(),
            );
        }
    }
    Ok(())
}

fn dn_within(subject: &x509_cert::name::Name, base: &x509_cert::name::Name) -> bool {
    if base.len() > subject.len() {
        return false;
    }
    base.iter()
        .zip(subject.iter())
        .all(|(base, subject)| ava_key(base) == ava_key(subject))
}

fn ava_key(attribute: &x509_cert::attr::AttributeTypeAndValue) -> (String, Vec<u8>) {
    (
        attribute.oid.to_string(),
        attribute
            .value
            .to_der()
            .unwrap_or_default()
            .to_ascii_lowercase(),
    )
}

fn check_key_usage(certificate: &Certificate, key_cert_sign: bool) -> Result<(), String> {
    let Some(extensions) = certificate.tbs_certificate().extensions() else {
        return Ok(());
    };
    for extension in extensions {
        if extension.extn_id != KeyUsage::OID {
            continue;
        }
        let usage = KeyUsage::from_der(extension.extn_value.as_bytes())
            .map_err(|error| error.to_string())?;
        if key_cert_sign {
            return if usage.key_cert_sign() {
                Ok(())
            } else {
                Err("CA certificate lacks keyCertSign".to_string())
            };
        }
        return if usage.digital_signature() || usage.non_repudiation() {
            Ok(())
        } else {
            Err("signer certificate lacks digitalSignature/nonRepudiation".to_string())
        };
    }
    Ok(())
}

fn spki_key(spki: &[u8]) -> Option<rsa::RsaPublicKey> {
    let parsed = x509_cert::spki::SubjectPublicKeyInfoOwned::from_der(spki).ok()?;
    rsa::RsaPublicKey::from_pkcs1_der(parsed.subject_public_key.raw_bytes()).ok()
}

#[cfg(test)]
mod chain_tests {
    use super::*;
    use crate::forms::SignatureField;

    const DATA: &[u8] = b"torcular chain test";

    fn field() -> SignatureField {
        SignatureField {
            name: "Chain".to_string(),
            signed: true,
            sub_filter: Some("adbe.pkcs7.detached".to_string()),
            byte_range: vec![0, DATA.len() as i64, DATA.len() as i64, 0],
            contents: include_bytes!("../tests/fixtures/chain.der").to_vec(),
            ..SignatureField::default()
        }
    }

    #[test]
    fn a_crl_revokes_the_signer_and_require_crl_rejects_an_empty_store() {
        use x509_cert::der::DecodePem;

        let crl =
            CertificateList::from_pem(include_str!("../tests/fixtures/revoked.pem")).expect("CRL");
        let trust = ChainTrust::from_pem(include_str!("../tests/fixtures/root.pem"))
            .unwrap()
            .with_crls(vec![crl]);
        let bundle = format!(
            "{}{}",
            include_str!("../tests/fixtures/root.pem"),
            include_str!("../tests/fixtures/revoked.pem")
        );
        let bundled = ChainTrust::from_pem(&bundle).unwrap();
        let bundled_result = field().verify_with_trust(DATA, &bundled);
        assert!(!bundled_result.certificate_trusted);
        assert!(bundled_result
            .trust_error
            .as_deref()
            .unwrap_or_default()
            .contains("revoked"));
        let result = field().verify_with_trust(DATA, &trust);
        assert!(result.verified, "{:?}", result.error);
        assert!(!result.certificate_trusted);
        assert!(
            result
                .trust_error
                .as_deref()
                .unwrap_or_default()
                .contains("revoked"),
            "{:?}",
            result.trust_error
        );

        let required = ChainTrust::from_pem(include_str!("../tests/fixtures/root.pem"))
            .unwrap()
            .require_crl(true);
        let result = field().verify_with_trust(DATA, &required);
        assert!(!result.certificate_trusted);
        assert!(
            result
                .trust_error
                .as_deref()
                .unwrap_or_default()
                .contains("no CRL"),
            "{:?}",
            result.trust_error
        );
    }

    fn ocsp_trust(response: crate::ocsp::OcspResponse) -> ChainTrust {
        use x509_cert::der::DecodePem;
        let ca = Certificate::from_pem(include_str!("../tests/fixtures/ocsp_ca.pem")).expect("CA");
        ChainTrust::new(vec![ca]).with_ocsp(vec![response])
    }

    fn ocsp_leaf() -> Certificate {
        use x509_cert::der::DecodePem;
        Certificate::from_pem(include_str!("../tests/fixtures/ocsp_leaf.pem")).expect("leaf")
    }

    #[test]
    fn a_good_ocsp_response_trusts_the_chain() {
        let response =
            crate::ocsp::OcspResponse::from_der(include_bytes!("../tests/fixtures/ocsp_good.der"))
                .expect("good response");
        let decision = ocsp_trust(response).evaluate(&ocsp_leaf(), &[]);
        assert!(decision.trusted, "{:?}", decision.error);
    }

    #[test]
    fn a_revoked_ocsp_response_rejects_the_chain() {
        let response = crate::ocsp::OcspResponse::from_der(include_bytes!(
            "../tests/fixtures/ocsp_revoked.der"
        ))
        .expect("revoked response");
        let decision = ocsp_trust(response).evaluate(&ocsp_leaf(), &[]);
        assert!(!decision.trusted);
        assert!(
            decision
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("revoked"),
            "{:?}",
            decision.error
        );
    }

    #[test]
    fn a_tampered_ocsp_response_fails_signature_verification() {
        let mut der = include_bytes!("../tests/fixtures/ocsp_good.der").to_vec();
        // Byte 300 sits inside the ECDSA signature value: the DER layout is
        // OCSPResponse / BasicOCSPResponse (30 82 02DD) / tbsResponseData
        // (214 bytes) / AlgorithmIdentifier / BIT STRING.
        der[300] ^= 0x01;
        let response = crate::ocsp::OcspResponse::from_der(&der).expect("parsed response");
        let decision = ocsp_trust(response).evaluate(&ocsp_leaf(), &[]);
        assert!(!decision.trusted);
        assert!(
            decision
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("does not verify"),
            "{:?}",
            decision.error
        );
    }

    #[test]
    fn rejects_a_signer_whose_extended_key_usage_excludes_signing() {
        use x509_cert::der::DecodePem;

        let ca = Certificate::from_pem(include_str!("../tests/fixtures/ocsp_ca.pem")).unwrap();
        let tls = Certificate::from_pem(include_str!("../tests/fixtures/usage_leaf.pem")).unwrap();
        let trust = ChainTrust::new(vec![ca]);
        let decision = trust.evaluate(&tls, &[]);
        assert!(!decision.trusted);
        assert!(
            decision
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("ExtendedKeyUsage"),
            "{:?}",
            decision.error
        );
    }

    #[test]
    fn name_constraints_limit_the_subject_subtree() {
        use x509_cert::der::DecodePem;

        let ca = Certificate::from_pem(include_str!("../tests/fixtures/ocsp_ca.pem")).unwrap();
        let intermediate =
            Certificate::from_pem(include_str!("../tests/fixtures/nm_inter.pem")).unwrap();
        let inside =
            Certificate::from_pem(include_str!("../tests/fixtures/nm_inside.pem")).unwrap();
        let outside =
            Certificate::from_pem(include_str!("../tests/fixtures/nm_outside.pem")).unwrap();
        let trust = ChainTrust::new(vec![ca]);
        let accepted = trust.evaluate(&inside, std::slice::from_ref(&intermediate));
        assert!(accepted.trusted, "{:?}", accepted.error);
        let rejected = trust.evaluate(&outside, std::slice::from_ref(&intermediate));
        assert!(!rejected.trusted);
        assert!(
            rejected
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("name-constraint"),
            "{:?}",
            rejected.error
        );
    }

    #[test]
    fn trusts_a_chain_anchored_at_a_configured_root() {
        let root = ChainTrust::from_pem(include_str!("../tests/fixtures/root.pem")).unwrap();
        let result = field().verify_with_trust(DATA, &root);
        assert!(result.verified, "{:?}", result.error);
        assert!(result.certificate_trusted, "{:?}", result.trust_error);

        let other = ChainTrust::from_pem(include_str!("../tests/fixtures/other.pem")).unwrap();
        let result = field().verify_with_trust(DATA, &other);
        assert!(result.verified);
        assert!(!result.certificate_trusted);
        assert!(result.trust_error.is_some());
    }
}
