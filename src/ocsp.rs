//! Minimal OCSP (RFC 6960) response reader used by the certificate trust
//! policy.  It parses a BasicOCSPResponse, verifies the responder signature
//! over the response data, and matches a SingleResponse to a certificate by
//! issuer name hash, issuer key hash and serial number.  Nonces and response
//! extensions are ignored: the engine only needs the revocation status.
//!
//! This is deliberately an offline check.  Fetching a response over HTTP is a
//! host responsibility; the engine accepts the bytes it is given.

use der::asn1::{Any, BitString, GeneralizedTime, ObjectIdentifier, OctetString};
use der::{Decode, Encode, Reader, Sequence, SliceReader, Tagged};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use x509_cert::certificate::Certificate;
use x509_cert::serial_number::SerialNumber;
use x509_cert::spki::AlgorithmIdentifierOwned;

use crate::signature::verify_signed_data;

const ID_PKIX_OCSP_BASIC: &str = "1.3.6.1.5.5.7.48.1.1";

#[derive(Clone, Debug, Sequence)]
struct OcspResponseOuter {
    response_status: Any,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    response_bytes: Option<Any>,
}

#[derive(Clone, Debug, Sequence)]
struct ResponseBytes {
    response_type: ObjectIdentifier,
    response: OctetString,
}

#[derive(Clone, Debug, Sequence)]
struct BasicOcspResponse {
    tbs_response_data: ResponseData,
    signature_algorithm: AlgorithmIdentifierOwned,
    signature: BitString,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    certs: Option<Any>,
}

#[derive(Clone, Debug, Sequence)]
struct ResponseData {
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    version: Option<Any>,
    responder_id: Any,
    produced_at: GeneralizedTime,
    responses: Any,
    #[asn1(context_specific = "1", tag_mode = "EXPLICIT", optional = "true")]
    response_extensions: Option<Any>,
}

#[derive(Clone, Debug, Sequence)]
struct CertId {
    hash_algorithm: AlgorithmIdentifierOwned,
    issuer_name_hash: OctetString,
    issuer_key_hash: OctetString,
    serial_number: SerialNumber,
}

#[derive(Clone, Debug, Sequence)]
struct SingleResponse {
    cert_id: CertId,
    cert_status: Any,
    this_update: GeneralizedTime,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    next_update: Option<GeneralizedTime>,
    #[asn1(context_specific = "1", tag_mode = "EXPLICIT", optional = "true")]
    single_extensions: Option<Any>,
}

/// Revocation status reported for one certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcspCertStatus {
    Good,
    Revoked,
    Unknown,
}

#[derive(Clone, Debug)]
struct ParsedResponse {
    cert_id: CertId,
    status: OcspCertStatus,
    this_update: i64,
    next_update: Option<i64>,
}

/// A parsed OCSP response.  Parsing alone never asserts a revocation result;
/// OcspResponse::check verifies the responder signature and the validity
/// window before reporting a status.
#[derive(Clone, Debug)]
pub struct OcspResponse {
    status: u32,
    basic: Option<BasicOcspResponse>,
    responses: Vec<ParsedResponse>,
    raw_tbs: Vec<u8>,
}

impl OcspResponse {
    pub fn from_der(bytes: &[u8]) -> Result<Self, String> {
        let outer = OcspResponseOuter::from_der(bytes).map_err(|error| error.to_string())?;
        let status = outer
            .response_status
            .value()
            .first()
            .copied()
            .unwrap_or(255) as u32;
        let Some(response_bytes) = outer.response_bytes else {
            return Ok(Self {
                status,
                basic: None,
                responses: Vec::new(),
                raw_tbs: Vec::new(),
            });
        };
        let encoded = response_bytes.to_der().map_err(|error| error.to_string())?;
        let bytes = ResponseBytes::from_der(&encoded).map_err(|error| error.to_string())?;
        if bytes.response_type.to_string() != ID_PKIX_OCSP_BASIC {
            return Err(format!(
                "unsupported OCSP response type {}",
                bytes.response_type
            ));
        }
        let basic_der = bytes.response.as_bytes();
        let mut reader = SliceReader::new(basic_der).map_err(|error| error.to_string())?;
        let outer = Any::decode(&mut reader).map_err(|error| error.to_string())?;
        let mut inner = SliceReader::new(outer.value()).map_err(|error| error.to_string())?;
        let tbs = Any::decode(&mut inner).map_err(|error| error.to_string())?;
        let raw_tbs = tbs.to_der().map_err(|error| error.to_string())?;
        let basic = BasicOcspResponse::from_der(basic_der).map_err(|error| error.to_string())?;
        let responses = parse_single_responses(&basic.tbs_response_data.responses)?;
        Ok(Self {
            status,
            basic: Some(basic),
            responses,
            raw_tbs,
        })
    }

    /// OCSP response status: 0 is successful, everything else is an error the
    /// responder wants the client to retry.
    pub fn status(&self) -> u32 {
        self.status
    }

    fn responder_id(&self) -> Option<&Any> {
        self.basic
            .as_ref()
            .map(|basic| &basic.tbs_response_data.responder_id)
    }

    fn embedded_certificates(&self) -> Vec<Certificate> {
        let Some(basic) = &self.basic else {
            return Vec::new();
        };
        let Some(certs) = &basic.certs else {
            return Vec::new();
        };
        let Ok(mut reader) = SliceReader::new(certs.value()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while !reader.is_finished() {
            match Certificate::decode(&mut reader) {
                Ok(certificate) => out.push(certificate),
                Err(_) => return out,
            }
        }
        out
    }

    fn responder_matches(&self, certificate: &Certificate) -> bool {
        let Some(responder_id) = self.responder_id() else {
            return false;
        };
        let number = responder_id.tag().number().0;
        match number {
            1 => certificate
                .tbs_certificate()
                .subject()
                .to_der()
                .ok()
                .zip(explicit_der(responder_id))
                .is_some_and(|(subject, responder)| subject == responder),
            2 => issuer_key_hash(certificate, &ObjectIdentifier::new_unwrap("1.3.14.3.2.26"))
                .is_some_and(|hash| hash == explicit_octets(responder_id)),
            _ => false,
        }
    }

    /// True when this response carries a SingleResponse for certificate
    /// issued by issuer.
    pub fn applies_to(&self, certificate: &Certificate, issuer: &Certificate) -> bool {
        self.responses.iter().any(|response| {
            let name_hash = hash_with(
                &response.cert_id.hash_algorithm.oid.to_string(),
                &issuer_name_der(issuer),
            );
            let key_hash = issuer_key_hash(issuer, &response.cert_id.hash_algorithm.oid);
            name_hash.as_deref() == Some(response.cert_id.issuer_name_hash.as_bytes())
                && key_hash.as_deref() == Some(response.cert_id.issuer_key_hash.as_bytes())
                && response.cert_id.serial_number == *certificate.tbs_certificate().serial_number()
        })
    }

    /// Verify the responder signature and report the revocation status for
    /// certificate.  Returns Ok(Good) for a valid good response; Err for
    /// revoked/unknown, an expired response or an invalid signature.
    pub fn check(
        &self,
        certificate: &Certificate,
        issuer: &Certificate,
        now: i64,
    ) -> Result<OcspCertStatus, String> {
        if self.status != 0 {
            return Err(format!("OCSP responder returned status {}", self.status));
        }
        let Some(basic) = &self.basic else {
            return Err("OCSP response carries no BasicOCSPResponse".to_string());
        };
        let encoded = &self.raw_tbs;
        let signature_oid = basic.signature_algorithm.oid.to_string();
        let mut verified = false;
        for candidate in self.embedded_certificates() {
            if !self.responder_matches(&candidate) {
                continue;
            }
            if verify_signed_data(
                &encoded,
                &signature_oid,
                basic.signature.raw_bytes(),
                &candidate,
            )
            .is_ok()
            {
                verified = true;
                break;
            }
        }
        if !verified
            && self.responder_matches(issuer)
            && verify_signed_data(
                &encoded,
                &signature_oid,
                basic.signature.raw_bytes(),
                issuer,
            )
            .is_ok()
        {
            verified = true;
        }
        if !verified {
            return Err("OCSP response signature does not verify".to_string());
        }
        let matching = self
            .responses
            .iter()
            .find(|response| {
                response.cert_id.serial_number == *certificate.tbs_certificate().serial_number()
            })
            .ok_or_else(|| "OCSP response has no entry for this certificate".to_string())?;
        if now < matching.this_update {
            return Err("OCSP response is not yet valid".to_string());
        }
        if let Some(next) = matching.next_update {
            if now > next {
                return Err("OCSP response has expired".to_string());
            }
        }
        if matching.status == OcspCertStatus::Revoked {
            return Err("certificate is revoked".to_string());
        }
        if matching.status == OcspCertStatus::Unknown {
            return Err("OCSP responder reports unknown certificate status".to_string());
        }
        Ok(OcspCertStatus::Good)
    }
}

fn parse_single_responses(any: &Any) -> Result<Vec<ParsedResponse>, String> {
    let mut reader = SliceReader::new(any.value()).map_err(|error| error.to_string())?;
    let mut out = Vec::new();
    while !reader.is_finished() {
        let response = SingleResponse::decode(&mut reader).map_err(|error| error.to_string())?;
        let number = response.cert_status.tag().number().0;
        let status = match number {
            0 => OcspCertStatus::Good,
            1 => OcspCertStatus::Revoked,
            2 => OcspCertStatus::Unknown,
            other => return Err(format!("unsupported OCSP certificate status {other}")),
        };
        let this_update = response.this_update.to_unix_duration().as_secs() as i64;
        let next_update = response
            .next_update
            .as_ref()
            .map(|time| time.to_unix_duration().as_secs() as i64);
        out.push(ParsedResponse {
            cert_id: response.cert_id,
            status,
            this_update,
            next_update,
        });
    }
    Ok(out)
}

/// EXPLICIT context wrappers are captured by Any as the wrapper itself, so the
/// inner TLV is the wrapper's value; when the decoder already returned the
/// inner value, re-encoding it yields the same TLV.
fn explicit_der(any: &Any) -> Option<Vec<u8>> {
    let value = any.value();
    if value.first() == Some(&0x30) {
        if let Ok(mut reader) = SliceReader::new(value) {
            if let Ok(inner) = Any::decode(&mut reader) {
                if reader.is_finished() {
                    return inner.to_der().ok();
                }
            }
        }
    }
    any.to_der().ok()
}

fn explicit_octets(any: &Any) -> Vec<u8> {
    let value = any.value();
    if value.first() == Some(&0x04) {
        if let Ok(inner) = OctetString::from_der(value) {
            return inner.as_bytes().to_vec();
        }
    }
    value.to_vec()
}

fn issuer_name_der(issuer: &Certificate) -> Vec<u8> {
    issuer
        .tbs_certificate()
        .subject()
        .to_der()
        .unwrap_or_default()
}

fn issuer_key_hash(issuer: &Certificate, algorithm: &ObjectIdentifier) -> Option<Vec<u8>> {
    let spki = issuer.tbs_certificate().subject_public_key_info();
    hash_with(&algorithm.to_string(), spki.subject_public_key.raw_bytes())
}

fn hash_with(oid: &str, data: &[u8]) -> Option<Vec<u8>> {
    match oid {
        "1.3.14.3.2.26" => Some(Sha1::digest(data).to_vec()),
        "2.16.840.1.101.3.4.2.1" => Some(Sha256::digest(data).to_vec()),
        _ => None,
    }
}
