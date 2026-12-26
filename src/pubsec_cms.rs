//! CMS recipient helpers for PubSec: RSA-KEM key transport, one-pass ECMQV
//! key agreement, and the shared RC2 wrap selector.

use ::cms::enveloped_data::{
    KekRecipientInfo, KeyTransRecipientInfo, OriginatorPublicKey, PasswordRecipientInfo,
};
use ::cms::spki::AlgorithmIdentifierOwned;
use der::asn1::{OctetString, Uint};
use der::{Any, Decode, Encode, EncodingRules, Sequence, SliceReader, Tag, TagNumber, Tagged};
use rsa::traits::PublicKeyParts as _;

use super::*;
use rsa::pkcs1::DecodeRsaPrivateKey as _;
use rsa::pkcs8::DecodePrivateKey as _;

pub(super) const ID_RSA_KEM: &str = "1.2.840.113549.1.9.16.3.14";
const ID_KEM_RSA: &str = "1.0.18033.2.2.4";
const OID_KDF2: &str = "1.3.133.16.840.9.44.1.1";
const OID_KDF3: &str = "1.3.133.16.840.9.44.1.2";

const OID_MQV_SHA1: &str = "1.3.133.16.840.63.0.16";
const OID_MQV_SHA224: &str = "1.3.132.1.15.0";
const OID_MQV_SHA256: &str = "1.3.132.1.15.1";
const OID_MQV_SHA384: &str = "1.3.132.1.15.2";
const OID_MQV_SHA512: &str = "1.3.132.1.15.3";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyAgreementScheme {
    Ecdh(DigestAlgorithm),
    Mqv(DigestAlgorithm),
}

pub(super) fn key_agreement_scheme(oid: &str) -> Option<KeyAgreementScheme> {
    let scheme = match oid {
        "1.3.133.16.840.63.0.2" | "1.3.133.16.840.63.0.3" => {
            KeyAgreementScheme::Ecdh(DigestAlgorithm::Sha1)
        }
        "1.3.132.1.11.0" | "1.3.132.1.14.0" => KeyAgreementScheme::Ecdh(DigestAlgorithm::Sha224),
        "1.3.132.1.11.1" | "1.3.132.1.14.1" => KeyAgreementScheme::Ecdh(DigestAlgorithm::Sha256),
        "1.3.132.1.11.2" | "1.3.132.1.14.2" => KeyAgreementScheme::Ecdh(DigestAlgorithm::Sha384),
        "1.3.132.1.11.3" | "1.3.132.1.14.3" => KeyAgreementScheme::Ecdh(DigestAlgorithm::Sha512),
        OID_MQV_SHA1 => KeyAgreementScheme::Mqv(DigestAlgorithm::Sha1),
        OID_MQV_SHA224 => KeyAgreementScheme::Mqv(DigestAlgorithm::Sha224),
        OID_MQV_SHA256 => KeyAgreementScheme::Mqv(DigestAlgorithm::Sha256),
        OID_MQV_SHA384 => KeyAgreementScheme::Mqv(DigestAlgorithm::Sha384),
        OID_MQV_SHA512 => KeyAgreementScheme::Mqv(DigestAlgorithm::Sha512),
        _ => return None,
    };
    Some(scheme)
}

#[derive(Clone, Debug, Sequence)]
struct GenericHybridParameters {
    kem: AlgorithmIdentifierOwned,
    dem: AlgorithmIdentifierOwned,
}

#[derive(Clone, Debug, Sequence)]
struct RsaKemParameters {
    key_derivation_function: AlgorithmIdentifierOwned,
    key_length: Uint,
}

#[derive(Clone, Copy)]
enum RsaKemKdf {
    Kdf2,
    Kdf3,
}

#[derive(Copy, Clone)]
struct DummyRng;

impl rsa::rand_core::TryRng for DummyRng {
    type Error = std::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        unreachable!()
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        unreachable!()
    }

    fn try_fill_bytes(&mut self, _: &mut [u8]) -> Result<(), Self::Error> {
        unreachable!()
    }
}

impl rsa::rand_core::TryCryptoRng for DummyRng {}

fn rsa_kem_kdf(
    hash: DigestAlgorithm,
    kind: RsaKemKdf,
    z: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, String> {
    if out_len == 0 {
        return Err("RSA-KEM derived key length is zero".to_string());
    }
    let mut out = Vec::with_capacity(out_len + 64);
    let mut counter = 1u32;
    while out.len() < out_len {
        let counter_bytes = counter.to_be_bytes();
        let block = match kind {
            RsaKemKdf::Kdf2 => hash.digest_parts(&[z, &counter_bytes]),
            RsaKemKdf::Kdf3 => hash.digest_parts(&[&counter_bytes, z]),
        };
        out.extend_from_slice(&block);
        counter = counter
            .checked_add(1)
            .ok_or("RSA-KEM KDF counter overflow")?;
    }
    out.truncate(out_len);
    Ok(out)
}

fn rsa_kem_key_length(value: &Uint) -> Result<usize, String> {
    let bytes = value.as_bytes();
    if bytes.len() > 4 {
        return Err("RSA-KEM keyLength is too large".to_string());
    }
    let mut length = 0usize;
    for byte in bytes {
        length = (length << 8) | *byte as usize;
    }
    if length == 0 {
        return Err("RSA-KEM keyLength is zero".to_string());
    }
    Ok(length)
}

pub(super) fn unwrap_rsa_kem(
    key: &PrivateKey,
    info: &KeyTransRecipientInfo,
) -> Result<Vec<u8>, String> {
    let parameters = info
        .key_enc_alg
        .parameters
        .as_ref()
        .ok_or("id-rsa-kem parameters are missing")?;
    let encoded = parameters
        .to_der()
        .map_err(|error| format!("id-rsa-kem parameters DER: {error}"))?;
    let hybrid = GenericHybridParameters::from_der(&encoded)
        .map_err(|error| format!("id-rsa-kem GenericHybridParameters: {error}"))?;
    let kem_oid = hybrid.kem.oid.to_string();
    if kem_oid != ID_KEM_RSA {
        return Err(format!(
            "unsupported RSA-KEM encapsulation mechanism {kem_oid}"
        ));
    }
    let kem_parameters = hybrid
        .kem
        .parameters
        .as_ref()
        .ok_or("id-kem-rsa parameters are missing")?;
    let kem_encoded = kem_parameters
        .to_der()
        .map_err(|error| format!("RsaKemParameters DER: {error}"))?;
    let kem = RsaKemParameters::from_der(&kem_encoded)
        .map_err(|error| format!("RsaKemParameters: {error}"))?;
    let kdf_oid = kem.key_derivation_function.oid.to_string();
    let kdf = match kdf_oid.as_str() {
        OID_KDF2 => RsaKemKdf::Kdf2,
        OID_KDF3 => RsaKemKdf::Kdf3,
        other => {
            return Err(format!(
                "unsupported RSA-KEM key derivation function {other}"
            ))
        }
    };
    let hash_parameters = kem
        .key_derivation_function
        .parameters
        .as_ref()
        .ok_or("RSA-KEM KDF hash parameters are missing")?;
    let hash_encoded = hash_parameters
        .to_der()
        .map_err(|error| format!("RSA-KEM KDF hash parameters DER: {error}"))?;
    let hash_algorithm = AlgorithmIdentifierOwned::from_der(&hash_encoded)
        .map_err(|error| format!("RSA-KEM KDF hash parameters: {error}"))?;
    let hash_oid = hash_algorithm.oid.to_string();
    let hash = DigestAlgorithm::from_oid(&hash_oid)
        .ok_or_else(|| format!("unsupported RSA-KEM KDF hash algorithm {hash_oid}"))?;
    let key_length = rsa_kem_key_length(&kem.key_length)?;
    let (wrap_kind, _) = parse_key_wrap_algorithm(&hybrid.dem)
        .map_err(|error| format!("RSA-KEM data encapsulation mechanism: {error}"))?;
    match wrap_kind {
        KeyWrapKind::Aes { key_len, .. } if key_len != key_length => {
            return Err(format!(
                "RSA-KEM keyLength {key_length} does not match the AES key wrap key size {key_len}"
            ));
        }
        KeyWrapKind::CmsRc2 { effective_bits } if effective_bits.div_ceil(8) != key_length => {
            return Err(format!(
                "RSA-KEM keyLength {key_length} does not match RC2wrap effective bits {effective_bits}"
            ));
        }
        KeyWrapKind::Cms3Des if key_length != 16 && key_length != 24 => {
            return Err(format!(
                "RSA-KEM keyLength {key_length} is not valid for CMS3DESwrap"
            ));
        }
        _ => {}
    }

    let modulus_len = key.size();
    let encrypted = info.enc_key.as_bytes();
    if encrypted.len() < modulus_len {
        return Err(format!(
            "RSA-KEM encrypted key is {} bytes, shorter than the {modulus_len}-byte modulus",
            encrypted.len()
        ));
    }
    let (ciphertext, wrapped) = encrypted.split_at(modulus_len);
    let ciphertext = rsa::BoxedUint::from_be_slice(ciphertext, key.n_bits_precision())
        .map_err(|error| format!("RSA-KEM ciphertext encoding: {error}"))?;
    let z = rsa::hazmat::rsa_decrypt_and_check::<DummyRng>(key, None, &ciphertext)
        .map_err(|error| format!("RSA-KEM decryption failed: {error}"))?;
    let z_bytes = z.to_be_bytes();
    let z_bytes = if z_bytes.len() > modulus_len {
        &z_bytes[z_bytes.len() - modulus_len..]
    } else {
        &z_bytes[..]
    };
    let kek = rsa_kem_kdf(hash, kdf, z_bytes, key_length)?;
    unwrap_cek(&wrap_kind, &kek, wrapped).map_err(|error| format!("RSA-KEM key unwrap: {error}"))
}

#[derive(Clone, Debug, Sequence)]
struct MqvUserKeyingMaterial {
    ephemeral_public_key: OriginatorPublicKey,
    #[asn1(context_specific = "0", tag_mode = "EXPLICIT", optional = "true")]
    added_ukm: Option<OctetString>,
}

pub(super) fn parse_mqv_ukm(
    curve: EcCurve,
    ukm: &[u8],
) -> Result<(EcPublicKey, Option<Vec<u8>>), String> {
    let mut reader = SliceReader::new_with_encoding_rules(ukm, EncodingRules::Ber)
        .map_err(|error| format!("invalid MQVuserKeyingMaterial: {error}"))?;
    let material = MqvUserKeyingMaterial::decode(&mut reader)
        .map_err(|error| format!("invalid MQVuserKeyingMaterial: {error}"))?;
    let algorithm = &material.ephemeral_public_key.algorithm;
    let oid = algorithm.oid.to_string();
    if oid != ID_EC_PUBLIC_KEY {
        return Err(format!(
            "unsupported MQV ephemeral public key algorithm {oid}"
        ));
    }
    check_curve_parameters(algorithm.parameters.as_ref(), curve)?;
    let bytes = material
        .ephemeral_public_key
        .public_key
        .as_bytes()
        .ok_or("MQV ephemeral public key is not byte aligned")?;
    let point = parse_ec_point(curve, bytes)?;
    Ok((
        point,
        material.added_ukm.map(|value| value.as_bytes().to_vec()),
    ))
}

fn mqv_bar_p192(public: &P192PublicKey) -> Result<p192::Scalar, String> {
    use p192::elliptic_curve::point::AffineCoordinates as _;
    use p192::elliptic_curve::PrimeField as _;
    let x = public.as_affine().x();
    let x = x.as_slice();
    let mut bytes = [0u8; 24];
    bytes[12..].copy_from_slice(&x[12..]);
    bytes[11] = 1;
    p192::Scalar::from_repr(p192::FieldBytes::from(bytes))
        .into_option()
        .ok_or_else(|| "invalid P-192 MQV scalar".to_string())
}

fn mqv_bar_p224(public: &p224::PublicKey) -> Result<p224::Scalar, String> {
    use p224::elliptic_curve::point::AffineCoordinates as _;
    use p224::elliptic_curve::PrimeField as _;
    let x = public.as_affine().x();
    let x = x.as_slice();
    let mut bytes = [0u8; 28];
    bytes[14..].copy_from_slice(&x[14..]);
    bytes[13] = 1;
    p224::Scalar::from_repr(p224::FieldBytes::from(bytes))
        .into_option()
        .ok_or_else(|| "invalid P-224 MQV scalar".to_string())
}

fn mqv_bar_p256(public: &p256::PublicKey) -> Result<p256::Scalar, String> {
    use p256::elliptic_curve::point::AffineCoordinates as _;
    use p256::elliptic_curve::PrimeField as _;
    let x = public.as_affine().x();
    let x = x.as_slice();
    let mut bytes = [0u8; 32];
    bytes[16..].copy_from_slice(&x[16..]);
    bytes[15] = 1;
    p256::Scalar::from_repr(p256::FieldBytes::from(bytes))
        .into_option()
        .ok_or_else(|| "invalid P-256 MQV scalar".to_string())
}

fn mqv_bar_p384(public: &p384::PublicKey) -> Result<p384::Scalar, String> {
    use p384::elliptic_curve::point::AffineCoordinates as _;
    use p384::elliptic_curve::PrimeField as _;
    let x = public.as_affine().x();
    let x = x.as_slice();
    let mut bytes = [0u8; 48];
    bytes[24..].copy_from_slice(&x[24..]);
    bytes[23] = 1;
    p384::Scalar::from_repr(p384::FieldBytes::from(bytes))
        .into_option()
        .ok_or_else(|| "invalid P-384 MQV scalar".to_string())
}

fn mqv_bar_p521(public: &p521::PublicKey) -> Result<p521::Scalar, String> {
    use p521::elliptic_curve::point::AffineCoordinates as _;
    use p521::elliptic_curve::PrimeField as _;
    let x = public.as_affine().x();
    let x = x.as_slice();
    let mut bytes = [0u8; 66];
    bytes[33] = 0x20 | (x[33] & 0x1f);
    bytes[34..].copy_from_slice(&x[34..]);
    let field = p521::FieldBytes::try_from(&bytes[..])
        .map_err(|_| "invalid P-521 MQV scalar".to_string())?;
    p521::Scalar::from_repr(field)
        .into_option()
        .ok_or_else(|| "invalid P-521 MQV scalar".to_string())
}

pub(super) fn mqv_shared_secret(
    key: &RecipientKey,
    originator: &EcPublicKey,
    ephemeral: &EcPublicKey,
) -> Result<Vec<u8>, String> {
    use p256::elliptic_curve::point::AffineCoordinates as _;
    match (key, originator, ephemeral) {
        (
            RecipientKey::P192(secret),
            EcPublicKey::P192(originator),
            EcPublicKey::P192(ephemeral),
        ) => {
            use p192::elliptic_curve::point::AffineCoordinates as _;
            let bar = mqv_bar_p192(ephemeral)?;
            let recipient = secret.to_nonzero_scalar();
            let recipient_scalar: &p192::Scalar = recipient.as_ref();
            let originator_point = p192::ProjectivePoint::from(*originator.as_affine());
            let ephemeral_point = p192::ProjectivePoint::from(*ephemeral.as_affine());
            let point = (ephemeral_point + originator_point * &bar) * recipient_scalar;
            Ok(point.to_affine().x().as_slice().to_vec())
        }
        (
            RecipientKey::P224(secret),
            EcPublicKey::P224(originator),
            EcPublicKey::P224(ephemeral),
        ) => {
            use p224::elliptic_curve::point::AffineCoordinates as _;
            let bar = mqv_bar_p224(ephemeral)?;
            let recipient = secret.to_nonzero_scalar();
            let recipient_scalar: &p224::Scalar = recipient.as_ref();
            let originator_point = p224::ProjectivePoint::from(*originator.as_affine());
            let ephemeral_point = p224::ProjectivePoint::from(*ephemeral.as_affine());
            let point = (ephemeral_point + originator_point * &bar) * recipient_scalar;
            Ok(point.to_affine().x().as_slice().to_vec())
        }
        (
            RecipientKey::P256(secret),
            EcPublicKey::P256(originator),
            EcPublicKey::P256(ephemeral),
        ) => {
            let bar = mqv_bar_p256(ephemeral)?;
            let recipient = secret.to_nonzero_scalar();
            let recipient_scalar: &p256::Scalar = recipient.as_ref();
            let originator_point = p256::ProjectivePoint::from(*originator.as_affine());
            let ephemeral_point = p256::ProjectivePoint::from(*ephemeral.as_affine());
            let point = (ephemeral_point + originator_point * &bar) * recipient_scalar;
            Ok(point.to_affine().x().as_slice().to_vec())
        }
        (
            RecipientKey::P384(secret),
            EcPublicKey::P384(originator),
            EcPublicKey::P384(ephemeral),
        ) => {
            let bar = mqv_bar_p384(ephemeral)?;
            let recipient = secret.to_nonzero_scalar();
            let recipient_scalar: &p384::Scalar = recipient.as_ref();
            let originator_point = p384::ProjectivePoint::from(*originator.as_affine());
            let ephemeral_point = p384::ProjectivePoint::from(*ephemeral.as_affine());
            let point = (ephemeral_point + originator_point * &bar) * recipient_scalar;
            Ok(point.to_affine().x().as_slice().to_vec())
        }
        (
            RecipientKey::P521(secret),
            EcPublicKey::P521(originator),
            EcPublicKey::P521(ephemeral),
        ) => {
            let bar = mqv_bar_p521(ephemeral)?;
            let recipient = secret.to_nonzero_scalar();
            let recipient_scalar: &p521::Scalar = recipient.as_ref();
            let originator_point = p521::ProjectivePoint::from(*originator.as_affine());
            let ephemeral_point = p521::ProjectivePoint::from(*ephemeral.as_affine());
            let point = (ephemeral_point + originator_point * &bar) * recipient_scalar;
            Ok(point.to_affine().x().as_slice().to_vec())
        }
        _ => Err("MQV originator and ephemeral keys do not match the recipient curve".to_string()),
    }
}

pub(super) fn ec_private_key_curve_oid(der: &[u8]) -> Option<String> {
    let mut reader = SliceReader::new(der).ok()?;
    let outer = Any::decode(&mut reader).ok()?;
    if outer.tag() != Tag::Sequence {
        return None;
    }
    let mut fields = SliceReader::new(outer.value()).ok()?;
    let version = Any::decode(&mut fields).ok()?;
    if version.tag() != Tag::Integer {
        return None;
    }
    let second = Any::decode(&mut fields).ok()?;
    if second.tag() == Tag::Sequence {
        let mut algorithm = SliceReader::new(second.value()).ok()?;
        let oid: ObjectIdentifier = ObjectIdentifier::decode(&mut algorithm).ok()?;
        if oid.to_string() != ID_EC_PUBLIC_KEY {
            return None;
        }
        let parameters = Any::decode(&mut algorithm).ok()?;
        if parameters.tag() != Tag::ObjectIdentifier {
            return None;
        }
        return parameters
            .decode_as::<ObjectIdentifier>()
            .ok()
            .map(|curve| curve.to_string());
    }
    if second.tag() != Tag::OctetString {
        return None;
    }
    let explicit_oid_tag = Tag::ContextSpecific {
        constructed: true,
        number: TagNumber(0),
    };
    loop {
        let field = Any::decode(&mut fields).ok()?;
        if field.tag() == explicit_oid_tag {
            let inner = Any::from_der(field.value()).ok()?;
            if inner.tag() != Tag::ObjectIdentifier {
                return None;
            }
            return inner
                .decode_as::<ObjectIdentifier>()
                .ok()
                .map(|curve| curve.to_string());
        }
    }
}

pub(super) fn curve_name(oid: &str) -> Option<&'static str> {
    match oid {
        "1.2.840.10045.3.1.1" => Some("P-192"),
        "1.3.132.0.33" => Some("P-224"),
        CURVE_P256 => Some("P-256"),
        CURVE_P384 => Some("P-384"),
        CURVE_P521 => Some("P-521"),
        "1.3.132.0.10" => Some("secp256k1"),
        "1.3.36.3.3.2.8.1.1.7" => Some("brainpoolP256r1"),
        "1.3.36.3.3.2.8.1.1.11" => Some("brainpoolP384r1"),
        "1.3.36.3.3.2.8.1.1.13" => Some("brainpoolP512r1"),
        _ => None,
    }
}

pub(super) fn curve_label(oid: &str) -> String {
    match curve_name(oid) {
        Some(name) => format!("{name} ({oid})"),
        None => oid.to_string(),
    }
}

const OID_PBKDF2: &str = "1.2.840.113549.1.5.12";
const OID_PWRI_KEK: &str = "1.2.840.113549.1.9.16.3.9";
const OID_AES128_CBC: &str = "2.16.840.1.101.3.4.1.2";
const OID_AES192_CBC: &str = "2.16.840.1.101.3.4.1.22";
const OID_AES256_CBC: &str = "2.16.840.1.101.3.4.1.42";
const OID_3DES_CBC: &str = "1.2.840.113549.3.7";
const OID_RC2_CBC: &str = "1.2.840.113549.3.2";
const MAX_PWRI_PBKDF2_ITERATIONS: u32 = 1_000_000;
const MAX_PWRI_KDF_LENGTH: usize = 64;
const MAX_PWRI_SALT_LENGTH: usize = 1024;

#[derive(Clone, Debug, Sequence)]
struct Pbkdf2Parameters {
    salt: Any,
    iteration_count: Uint,
    #[asn1(optional = "true")]
    key_length: Option<Uint>,
    #[asn1(optional = "true")]
    prf: Option<AlgorithmIdentifierOwned>,
}

#[derive(Debug)]
pub(super) struct ParsedPbkdf2Parameters {
    pub(super) salt: Vec<u8>,
    pub(super) iterations: u32,
    pub(super) key_length: Option<u32>,
    pub(super) hash: p12::HashAlg,
}

fn uint_to_u32(value: &Uint, label: &str) -> Result<u32, String> {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Err(format!("{label} is empty"));
    }
    let digits = match bytes {
        [0, rest @ ..] if !rest.is_empty() => rest,
        _ => bytes,
    };
    if digits.len() > 4 {
        return Err(format!("{label} is too large"));
    }
    let mut result = 0u32;
    for byte in digits {
        result = (result << 8) | *byte as u32;
    }
    Ok(result)
}

pub(super) fn parse_pbkdf2_parameters(
    algorithm: &AlgorithmIdentifierOwned,
) -> Result<ParsedPbkdf2Parameters, String> {
    let parameters = algorithm
        .parameters
        .as_ref()
        .ok_or("PBKDF2 parameters are missing")?;
    let encoded = parameters
        .to_der()
        .map_err(|error| format!("PBKDF2 parameters DER: {error}"))?;
    let parsed = Pbkdf2Parameters::from_der(&encoded)
        .map_err(|error| format!("invalid PBKDF2 parameters: {error}"))?;
    let salt_der = parsed
        .salt
        .to_der()
        .map_err(|error| format!("PBKDF2 salt DER: {error}"))?;
    let salt = OctetString::from_der(&salt_der)
        .map_err(|_| "unsupported PBKDF2 salt choice (expected OCTET STRING)".to_string())?;
    if salt.as_bytes().len() > MAX_PWRI_SALT_LENGTH {
        return Err(format!(
            "PBKDF2 salt is {} bytes, exceeding the {MAX_PWRI_SALT_LENGTH}-byte limit",
            salt.as_bytes().len()
        ));
    }
    let iterations = uint_to_u32(&parsed.iteration_count, "PBKDF2 iterationCount")?;
    if iterations == 0 {
        return Err("PBKDF2 iterationCount must be at least 1".to_string());
    }
    if iterations > MAX_PWRI_PBKDF2_ITERATIONS {
        return Err(format!(
            "PBKDF2 iterationCount {iterations} exceeds the {MAX_PWRI_PBKDF2_ITERATIONS} iteration limit"
        ));
    }
    let key_length = parsed
        .key_length
        .as_ref()
        .map(|value| uint_to_u32(value, "PBKDF2 keyLength"))
        .transpose()?;
    let hash = match &parsed.prf {
        Some(prf) => {
            let oid = prf.oid.to_string();
            p12::HashAlg::from_hmac_oid(&oid)
                .or_else(|| p12::HashAlg::from_oid(&oid))
                .ok_or_else(|| format!("unsupported PBKDF2 PRF {oid}"))?
        }
        None => p12::HashAlg::Sha1,
    };
    Ok(ParsedPbkdf2Parameters {
        salt: salt.as_bytes().to_vec(),
        iterations,
        key_length,
        hash,
    })
}

pub(super) fn pwri_kek_length(
    kind: &KeyWrapKind,
    key_length: Option<u32>,
) -> Result<usize, String> {
    let expected = match kind {
        KeyWrapKind::Aes { key_len, .. } => *key_len,
        KeyWrapKind::Cms3Des => 24,
        KeyWrapKind::CmsRc2 { effective_bits } => effective_bits.div_ceil(8),
    };
    let Some(key_length) = key_length else {
        if expected == 0 || expected > MAX_PWRI_KDF_LENGTH {
            return Err(format!(
                "PBKDF2 derived key length {expected} is outside the supported range 1..={MAX_PWRI_KDF_LENGTH}"
            ));
        }
        return Ok(expected);
    };
    let length = key_length as usize;
    if length == 0 || length > MAX_PWRI_KDF_LENGTH {
        return Err(format!(
            "PBKDF2 keyLength {length} is outside the supported range 1..={MAX_PWRI_KDF_LENGTH}"
        ));
    }
    match kind {
        KeyWrapKind::Aes { key_len, .. } if length != *key_len => Err(format!(
            "PBKDF2 keyLength {length} does not match the AES key wrap key size {key_len}"
        )),
        KeyWrapKind::Cms3Des if length != 16 && length != 24 => Err(format!(
            "PBKDF2 keyLength {length} is not valid for CMS3DESwrap"
        )),
        KeyWrapKind::CmsRc2 { effective_bits } if length != (*effective_bits).div_ceil(8) => {
            Err(format!(
                "PBKDF2 keyLength {length} does not match CMSRC2wrap effective bits {effective_bits}"
            ))
        }
        _ => Ok(length),
    }
}

pub(super) fn unwrap_kek_recipient(info: &KekRecipientInfo, kek: &[u8]) -> Result<Vec<u8>, String> {
    let (kind, _) = parse_key_wrap_algorithm(&info.key_enc_alg)?;
    unwrap_cek(&kind, kek, info.encrypted_key.as_bytes())
        .map_err(|error| format!("KEKRecipientInfo key unwrap failed: {error}"))
}

enum PwriCipher {
    Aes,
    TripleDes,
    Rc2 { effective_bits: usize },
}

struct PwriCipherSpec {
    cipher: PwriCipher,
    iv: Vec<u8>,
    key_len: usize,
}

fn parse_pwri_cipher_identifier(
    cipher: &AlgorithmIdentifierOwned,
) -> Result<PwriCipherSpec, String> {
    let oid = cipher.oid.to_string();
    let (cipher_kind, iv, key_len) = match oid.as_str() {
        OID_AES128_CBC | OID_AES192_CBC | OID_AES256_CBC => {
            let iv = cipher
                .parameters
                .as_ref()
                .and_then(|value| value.decode_as::<OctetString>().ok())
                .map(|value| value.as_bytes().to_vec())
                .ok_or("PWRI AES-CBC parameters are missing the IV")?;
            if iv.len() != 16 {
                return Err("PWRI AES-CBC IV must be 16 bytes".to_string());
            }
            let key_len = match oid.as_str() {
                OID_AES128_CBC => 16,
                OID_AES192_CBC => 24,
                _ => 32,
            };
            (PwriCipher::Aes, iv, key_len)
        }
        OID_3DES_CBC => {
            let iv = cipher
                .parameters
                .as_ref()
                .and_then(|value| value.decode_as::<OctetString>().ok())
                .map(|value| value.as_bytes().to_vec())
                .ok_or("PWRI DES-EDE3-CBC parameters are missing the IV")?;
            if iv.len() != 8 {
                return Err("PWRI DES-EDE3-CBC IV must be 8 bytes".to_string());
            }
            (PwriCipher::TripleDes, iv, 24)
        }
        OID_RC2_CBC => {
            let params = cipher
                .parameters
                .as_ref()
                .ok_or("PWRI RC2-CBC parameters are missing")?;
            let encoded = params.to_der().map_err(|error| error.to_string())?;
            let (iv, effective_bits) = p12::parse_cms_rc2_parameters(&encoded)?;
            let key_len = effective_bits.div_ceil(8);
            (PwriCipher::Rc2 { effective_bits }, iv, key_len)
        }
        other => {
            return Err(format!("unsupported PWRI encryption algorithm {other}"));
        }
    };
    Ok(PwriCipherSpec {
        cipher: cipher_kind,
        iv,
        key_len,
    })
}

fn parse_pwri_kek_cipher(algorithm: &AlgorithmIdentifierOwned) -> Result<PwriCipherSpec, String> {
    let parameters = algorithm
        .parameters
        .as_ref()
        .ok_or("id-alg-PWRI-KEK parameters are missing")?;
    let encoded = parameters
        .to_der()
        .map_err(|error| format!("id-alg-PWRI-KEK parameters DER: {error}"))?;
    let cipher = AlgorithmIdentifierOwned::from_der(&encoded)
        .map_err(|error| format!("invalid id-alg-PWRI-KEK parameters: {error}"))?;
    parse_pwri_cipher_identifier(&cipher)
}

fn validate_pwri_kdf_length(expected: usize, key_length: Option<u32>) -> Result<usize, String> {
    if expected == 0 || expected > MAX_PWRI_KDF_LENGTH {
        return Err(format!(
            "PBKDF2 derived key length {expected} is outside the supported range 1..={MAX_PWRI_KDF_LENGTH}"
        ));
    }
    let Some(key_length) = key_length else {
        return Ok(expected);
    };
    let length = key_length as usize;
    if length == 0 || length > MAX_PWRI_KDF_LENGTH {
        return Err(format!(
            "PBKDF2 keyLength {length} is outside the supported range 1..={MAX_PWRI_KDF_LENGTH}"
        ));
    }
    if length != expected {
        return Err(format!(
            "PBKDF2 keyLength {length} does not match the PWRI cipher key length {expected}"
        ));
    }
    Ok(length)
}

fn unwrap_rfc3211_cek(plain: &[u8]) -> Result<Vec<u8>, String> {
    if plain.len() < 4 {
        return Err("PasswordRecipientInfo CEK block is too short".to_string());
    }
    let length = plain[0] as usize;
    if length < 3 || length + 4 > plain.len() {
        return Err("PasswordRecipientInfo CEK length is invalid".to_string());
    }
    let cek = &plain[4..4 + length];
    if plain[1] != !cek[0] || plain[2] != !cek[1] || plain[3] != !cek[2] {
        return Err("PasswordRecipientInfo CEK check value mismatch".to_string());
    }
    Ok(cek.to_vec())
}

fn decrypt_pwri_blocks(
    cipher: &PwriCipher,
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    match cipher {
        PwriCipher::Aes => p12::decrypt_aes_cbc_raw(key, iv, ciphertext),
        PwriCipher::TripleDes => p12::decrypt_3des_cbc_raw(key, iv, ciphertext),
        PwriCipher::Rc2 { effective_bits } => {
            p12::rc2_decrypt_cbc_raw(key, iv, ciphertext, *effective_bits)
        }
    }
}

fn decrypt_pwri_rfc3211(
    cipher: &PwriCipher,
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    let block_size = match cipher {
        PwriCipher::Aes => 16,
        PwriCipher::TripleDes | PwriCipher::Rc2 { .. } => 8,
    };
    if ciphertext.len() < 2 * block_size || !ciphertext.len().is_multiple_of(block_size) {
        return Err(
            "PasswordRecipientInfo encrypted key must span at least two blocks".to_string(),
        );
    }
    let split = ciphertext.len() - block_size;
    let (prefix, last_block) = ciphertext.split_at(split);
    let previous_block = &prefix[prefix.len() - block_size..];
    let outer_iv = decrypt_pwri_blocks(cipher, key, previous_block, last_block)?;
    let mid = decrypt_pwri_blocks(cipher, key, &outer_iv, ciphertext)?;
    decrypt_pwri_blocks(cipher, key, iv, &mid)
}

fn unwrap_pwri_cbc(
    info: &PasswordRecipientInfo,
    password: &str,
    parameters: &ParsedPbkdf2Parameters,
) -> Result<Vec<u8>, String> {
    let key_alg_oid = info.key_enc_alg.oid.to_string();
    let cipher = if key_alg_oid == OID_PWRI_KEK {
        parse_pwri_kek_cipher(&info.key_enc_alg)?
    } else {
        parse_pwri_cipher_identifier(&info.key_enc_alg)?
    };
    let key_len = validate_pwri_kdf_length(cipher.key_len, parameters.key_length)?;
    let kek = p12::pbkdf2(
        parameters.hash,
        password.as_bytes(),
        &parameters.salt,
        parameters.iterations,
        key_len,
    )
    .map_err(|error| format!("PasswordRecipientInfo PBKDF2: {error}"))?;
    let plain = decrypt_pwri_rfc3211(&cipher.cipher, &kek, &cipher.iv, info.enc_key.as_bytes())
        .map_err(|error| format!("PasswordRecipientInfo key decryption failed: {error}"))?;
    unwrap_rfc3211_cek(&plain)
}

pub(super) fn unwrap_password_recipient(
    info: &PasswordRecipientInfo,
    password: &str,
) -> Result<Vec<u8>, String> {
    let kdf = info
        .key_derivation_alg
        .as_ref()
        .ok_or("PasswordRecipientInfo is missing keyDerivationAlgorithm")?;
    let kdf_oid = kdf.oid.to_string();
    if kdf_oid != OID_PBKDF2 {
        return Err(format!(
            "unsupported PasswordRecipientInfo key derivation algorithm {kdf_oid}"
        ));
    }
    let parameters = parse_pbkdf2_parameters(kdf)?;
    let key_alg_oid = info.key_enc_alg.oid.to_string();
    if key_alg_oid == OID_PWRI_KEK
        || matches!(
            key_alg_oid.as_str(),
            OID_AES128_CBC | OID_AES192_CBC | OID_AES256_CBC | OID_3DES_CBC | OID_RC2_CBC
        )
    {
        return unwrap_pwri_cbc(info, password, &parameters);
    }
    let (kind, _) = parse_key_wrap_algorithm(&info.key_enc_alg)
        .map_err(|error| format!("PasswordRecipientInfo {error}"))?;
    let key_len = pwri_kek_length(&kind, parameters.key_length)?;
    let kek = p12::pbkdf2(
        parameters.hash,
        password.as_bytes(),
        &parameters.salt,
        parameters.iterations,
        key_len,
    )
    .map_err(|error| format!("PasswordRecipientInfo PBKDF2: {error}"))?;
    unwrap_cek(&kind, &kek, info.enc_key.as_bytes())
        .map_err(|error| format!("PasswordRecipientInfo key unwrap failed: {error}"))
}

pub(super) fn parse_recipient_key_der(der: &[u8]) -> Result<RecipientKey, String> {
    if let Ok(key) = PrivateKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::Rsa(key));
    }
    if let Ok(key) = PrivateKey::from_pkcs1_der(der) {
        return Ok(RecipientKey::Rsa(key));
    }
    if let Ok(key) = P192SecretKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::P192(key));
    }
    if let Ok(key) = p224::SecretKey::from_pkcs8_der(der) {
        return Ok(RecipientKey::P224(key));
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
    if let Ok(key) = P192SecretKey::from_sec1_der(der) {
        return Ok(RecipientKey::P192(key));
    }
    if let Ok(key) = p224::SecretKey::from_sec1_der(der) {
        return Ok(RecipientKey::P224(key));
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
    if let Some(curve) = ec_private_key_curve_oid(der) {
        return Err(format!(
            "unsupported EC curve {}; supported curves are P-192, P-224, P-256, P-384 and P-521",
            curve_label(&curve)
        ));
    }
    Err(
        "private key is not a supported RSA, P-192, P-224, P-256, P-384 or P-521 key (PKCS#8, PKCS#1 or SEC1)"
            .to_string(),
    )
}
