use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier, SignerInfo};
use const_oid::AssociatedOid as _;
use der::asn1::{ObjectIdentifier, OctetString};
use der::{Any, Decode, Encode, EncodingRules, SliceReader};
use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs1v15::{Signature as RsaSignature, VerifyingKey};
use rsa::signature::Verifier;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha384, Sha512};
use x509_cert::certificate::Certificate;
use x509_cert::der::asn1::SetOfVec;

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
}

impl ChainTrust {
    pub fn new(roots: Vec<Certificate>) -> Self {
        Self { roots }
    }

    pub fn from_der(roots: impl IntoIterator<Item = Vec<u8>>) -> Result<Self, String> {
        let roots = roots
            .into_iter()
            .map(|der| Certificate::from_der(&der).map_err(|error| error.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { roots })
    }

    /// Parse one or more PEM CERTIFICATE blocks.
    pub fn from_pem(text: &str) -> Result<Self, String> {
        use x509_cert::der::DecodePem;
        let mut roots = Vec::new();
        let mut rest = text;
        while let Some(begin) = rest.find("-----BEGIN CERTIFICATE-----") {
            let block = &rest[begin..];
            let Some(end) = block.find("-----END CERTIFICATE-----") else {
                return Err("unterminated PEM certificate".to_string());
            };
            let end = end + "-----END CERTIFICATE-----".len();
            let certificate = Certificate::from_pem(block[..end].as_bytes())
                .map_err(|error| error.to_string())?;
            roots.push(certificate);
            rest = &block[end..];
        }
        if roots.is_empty() {
            return Err("no PEM certificates found".to_string());
        }
        Ok(Self { roots })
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
        match chain_to_root(signer, chain, &self.roots) {
            Ok(()) => TrustDecision::trusted(),
            Err(error) => TrustDecision::untrusted(error),
        }
    }
}

fn chain_to_root(
    signer: &Certificate,
    chain: &[Certificate],
    roots: &[Certificate],
) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?;
    check_validity(signer, now)?;
    if is_root(signer, roots) {
        return Ok(());
    }
    let mut current = signer.clone();
    for _ in 0..8 {
        let Some(issuer) = chain.iter().chain(roots).find(|candidate| {
            candidate.tbs_certificate().subject() == current.tbs_certificate().issuer()
                && !same_certificate(candidate, &current)
        }) else {
            return Err("issuer certificate not found".to_string());
        };
        verify_certificate_signature(&current, issuer)?;
        check_validity(issuer, now)?;
        if is_root(issuer, roots) {
            return Ok(());
        }
        check_ca(issuer)?;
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
    use p256::ecdsa::signature::hazmat::PrehashVerifier;
    use p256::pkcs8::DecodePublicKey as _;

    let algorithm = certificate.signature_algorithm().oid.to_string();
    let Some(kind) = certificate_digest_kind(&algorithm) else {
        return Err(format!(
            "unsupported certificate signature algorithm {algorithm}"
        ));
    };
    let tbs = certificate
        .tbs_certificate()
        .to_der()
        .map_err(|error| error.to_string())?;
    let signature = certificate.signature().raw_bytes();
    let spki = issuer
        .tbs_certificate()
        .subject_public_key_info()
        .to_der()
        .map_err(|error| error.to_string())?;
    if rsa_signature_algorithm(&algorithm) {
        let Some(key) = spki_key(&spki) else {
            return Err("issuer public key is not RSA".to_string());
        };
        let signature = RsaSignature::try_from(signature).map_err(|error| error.to_string())?;
        let result = match kind {
            DigestKind::Sha1 => VerifyingKey::<Sha1>::new(key).verify(&tbs, &signature),
            DigestKind::Sha256 => VerifyingKey::<Sha256>::new(key).verify(&tbs, &signature),
            DigestKind::Sha384 => VerifyingKey::<Sha384>::new(key).verify(&tbs, &signature),
            DigestKind::Sha512 => VerifyingKey::<Sha512>::new(key).verify(&tbs, &signature),
        };
        return result.map_err(|_| "certificate signature does not verify".to_string());
    }
    if ecdsa_signature_algorithm(&algorithm) {
        let digest = digest_bytes(kind, &tbs);
        if let Ok(key) = p256::ecdsa::VerifyingKey::from_public_key_der(&spki) {
            if let Ok(signature) = p256::ecdsa::Signature::from_der(signature) {
                return key
                    .verify_prehash(&digest, &signature)
                    .map_err(|_| "certificate ECDSA signature does not verify".to_string());
            }
        }
        if let Ok(key) = p384::ecdsa::VerifyingKey::from_public_key_der(&spki) {
            if let Ok(signature) = p384::ecdsa::Signature::from_der(signature) {
                return key
                    .verify_prehash(&digest, &signature)
                    .map_err(|_| "certificate ECDSA signature does not verify".to_string());
            }
        }
        return Err("unsupported ECDSA certificate curve".to_string());
    }
    Err(format!(
        "unsupported certificate signature algorithm {algorithm}"
    ))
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
