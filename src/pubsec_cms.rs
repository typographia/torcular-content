//! CMS recipient helpers for PubSec: RSA-KEM key transport, one-pass ECMQV
//! key agreement, and the shared RC2 wrap selector.

use ::cms::enveloped_data::{KeyTransRecipientInfo, OriginatorPublicKey};
use ::cms::spki::AlgorithmIdentifierOwned;
use der::asn1::{OctetString, Uint};
use der::{Decode, Encode, EncodingRules, Sequence, SliceReader};
use rsa::traits::PublicKeyParts as _;

use super::*;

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

pub(super) fn mqv_shared_secret(
    key: &RecipientKey,
    originator: &EcPublicKey,
    ephemeral: &EcPublicKey,
) -> Result<Vec<u8>, String> {
    use p256::elliptic_curve::point::AffineCoordinates as _;
    match (key, originator, ephemeral) {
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
        _ => Err("MQV originator and ephemeral keys do not match the recipient curve".to_string()),
    }
}
