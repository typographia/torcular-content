use super::*;

const RSA_PEM: &str = include_str!("../tests/fixtures/pubsec/recipient.pem");
const P256_PEM: &str = include_str!("../tests/fixtures/pubsec/recipient-ec-p256.pem");
const P384_PEM: &str = include_str!("../tests/fixtures/pubsec/recipient-ec-p384.pem");
const COMPLIANT_PDF: &[u8] = include_bytes!("../tests/fixtures/pubsec/pubsec_s5_compliant.pdf");
const RSA_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient.cms");
const P256_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-ec-p256.cms");
const P384_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-ec-p384.cms");
const ENVELOPED_AUTHSAFE: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-authsafe.pfx");
const ENVELOPED_RSA_MAC: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rsa-mac.pfx");
const ENVELOPED_RSA_NOMAC: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rsa-nomac.pfx");
const ENVELOPED_RSA_OAEP: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rsa-oaep.pfx");
const ENVELOPED_EC_P256: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-ec-p256.pfx");
const ENVELOPED_EC_P384: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-ec-p384.pfx");
const ENVELOPED_3DES: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-3des.pfx");
const ENVELOPED_RC2: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rc2.pfx");
const ENVELOPED_RC4: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rc4.pfx");
const ENVELOPED_TAMPERED: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rsa-tampered.pfx");
const ENVELOPED_TAMPERED_MAC: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-enveloped-rsa-tampered-mac.pfx");
const RSA_KEM_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-rsa-kem.cms");
const RSA_KEM_KDF2_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-rsa-kem-kdf2-3des.cms");
const RC2WRAP_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-ec-p256-rc2wrap.cms");
const MQV_P256_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-ec-p256-mqv.cms");
const MQV_P384_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-ec-p384-mqv.cms");

const KEK_AES256_KEY: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-kek-aes256.key");
const KEK_AES256_CMS: &[u8] = include_bytes!("../tests/fixtures/pubsec/recipient-kek-aes256.cms");
const KEK_AES128_PAD_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-kek-aes128-pad.cms");
const KEK_TWO_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-kek-aes256-two-kekri.cms");
const KEK_PDF: &[u8] = include_bytes!("../tests/fixtures/pubsec/pubsec_s5_kek.pdf");
const PWRI_SHA256_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-pwri-pbkdf2-sha256-aes256.cms");
const PWRI_SHA1_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-pwri-sha1-aes128.cms");
const PWRI_SHA512_PAD_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-pwri-sha512-aes128-pad.cms");
const PWRI_OPENSSL_KEK_CMS: &[u8] =
    include_bytes!("../tests/fixtures/pubsec/recipient-pwri-openssl-kek.cms");
const PWRI_PDF: &[u8] = include_bytes!("../tests/fixtures/pubsec/pubsec_s5_pwri.pdf");

fn rsa_recipient() -> PubSecRecipient {
    PubSecRecipient::from_pem(RSA_PEM).expect("RSA recipient")
}

fn p256_recipient() -> PubSecRecipient {
    PubSecRecipient::from_pem(P256_PEM).expect("P-256 recipient")
}

fn p384_recipient() -> PubSecRecipient {
    PubSecRecipient::from_pem(P384_PEM).expect("P-384 recipient")
}

fn unlock_compliant(recipient: &PubSecRecipient) {
    let file = torcular_syntax::PdfFile::from_bytes(COMPLIANT_PDF.to_vec());
    let key = recipient.unlock(&file).expect("unlock compliant PDF");
    let document = file.document_with_pubsec_key(key.clone()).expect("pubsec document");
    let page = document.page_iter().next().expect("page");
    let content = document.get_page_content(page);
    assert!(String::from_utf8_lossy(&content).contains("Hello PubSec"));
}

fn plain(content: EnvelopedContent) -> Vec<u8> {
    content
        .decrypt_payload()
        .expect("decrypt payload")
        .expect("present")
}

#[test]
fn enveloped_authsafe_uses_external_recipient_and_inner_password() {
    let rsa = rsa_recipient();
    let bundle =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_AUTHSAFE, Some("testpass"), &rsa)
            .expect("enveloped authSafe with recipient key");
    let content = bundle.unwrap(RSA_CMS).expect("inner recipient unwrap");
    assert_eq!(content.key.len(), 24);
    unlock_compliant(&bundle);

    let wrong = PubSecRecipient::from_bundle_with_recipient(
        ENVELOPED_AUTHSAFE,
        Some("wrong-inner-password"),
        &rsa,
    )
    .unwrap_err();
    assert!(!wrong.contains("wrong-inner-password"), "{wrong}");
    let missing =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_AUTHSAFE, None, &rsa).unwrap_err();
    assert!(!missing.is_empty());
    let no_key = PubSecRecipient::from_bundle_with_password(ENVELOPED_AUTHSAFE, Some("testpass"))
        .unwrap_err();
    assert!(no_key.contains("id-envelopedData"), "{no_key}");
    assert!(
        no_key.contains("external recipient private key"),
        "{no_key}"
    );
}

#[test]
fn enveloped_authsafe_checks_outer_mac_and_supports_passwordless_bundles() {
    let rsa = rsa_recipient();
    let mac_bundle =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_RSA_MAC, Some("testpass"), &rsa)
            .expect("MAC-protected enveloped authSafe");
    let content = mac_bundle.unwrap(RSA_CMS).expect("unwrap RSA recipient");
    assert_eq!(content.key.len(), 24);
    unlock_compliant(&mac_bundle);

    for password in [None, Some("wrong-outer-password")] {
        let error = PubSecRecipient::from_bundle_with_recipient(ENVELOPED_RSA_MAC, password, &rsa)
            .unwrap_err();
        assert!(error.contains("MAC verification failed"), "{error}");
        if let Some(password) = password {
            assert!(!error.contains(password), "{error}");
        }
    }

    let nomac = PubSecRecipient::from_bundle_with_recipient(ENVELOPED_RSA_NOMAC, None, &rsa)
        .expect("passwordless enveloped authSafe");
    unlock_compliant(&nomac);
    let ignored =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_RSA_NOMAC, Some("ignored"), &rsa)
            .expect("unused password on MAC-less bundle");
    unlock_compliant(&ignored);

    let tampered =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_TAMPERED, Some("testpass"), &rsa)
            .unwrap_err();
    assert!(
        tampered.contains("PKCS#12")
            || tampered.to_ascii_lowercase().contains("decrypt")
            || tampered.to_ascii_lowercase().contains("padding")
            || tampered.to_ascii_lowercase().contains("aligned"),
        "{tampered}"
    );
    let tampered_mac =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_TAMPERED_MAC, Some("testpass"), &rsa)
            .unwrap_err();
    assert!(
        tampered_mac.contains("MAC verification failed"),
        "{tampered_mac}"
    );
}

#[test]
fn enveloped_authsafe_rejects_a_wrong_recipient_key() {
    let ec = p256_recipient();
    for (bundle, password) in [
        (ENVELOPED_RSA_MAC, Some("testpass")),
        (ENVELOPED_RSA_NOMAC, None),
    ] {
        let error = PubSecRecipient::from_bundle_with_recipient(bundle, password, &ec).unwrap_err();
        assert!(error.contains("no recipientInfo matches"), "{error}");
    }
    let rsa = rsa_recipient();
    let error =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_EC_P256, None, &rsa).unwrap_err();
    assert!(error.contains("no recipientInfo matches"), "{error}");
}

#[test]
fn enveloped_authsafe_supports_oaep_and_legacy_content_ciphers() {
    let rsa = rsa_recipient();
    for (name, bundle) in [
        ("oaep", ENVELOPED_RSA_OAEP),
        ("3des", ENVELOPED_3DES),
        ("rc2", ENVELOPED_RC2),
        ("rc4", ENVELOPED_RC4),
    ] {
        let recipient = PubSecRecipient::from_bundle_with_recipient(bundle, None, &rsa)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let content = recipient
            .unwrap(RSA_CMS)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(content.key.len(), 24, "{name}");
        unlock_compliant(&recipient);
    }
}

#[test]
fn enveloped_authsafe_supports_ecdh_p256_and_p384() {
    let p256 = p256_recipient();
    let bundle = PubSecRecipient::from_bundle_with_recipient(ENVELOPED_EC_P256, None, &p256)
        .expect("P-256 enveloped authSafe");
    let content = bundle.unwrap(P256_CMS).expect("unwrap P-256 bundle key");
    assert_eq!(content.key.len(), 16);
    assert_eq!(plain(content), b"hello ec p256\n");

    let p384 = p384_recipient();
    let bundle = PubSecRecipient::from_bundle_with_recipient(ENVELOPED_EC_P384, None, &p384)
        .expect("P-384 enveloped authSafe");
    let content = bundle.unwrap(P384_CMS).expect("unwrap P-384 bundle key");
    assert_eq!(content.key.len(), 32);
    assert_eq!(plain(content), b"hello ec p256\n");

    let error =
        PubSecRecipient::from_bundle_with_recipient(ENVELOPED_EC_P384, None, &p256).unwrap_err();
    assert!(error.contains("no recipientInfo matches"), "{error}");
}

#[test]
fn unwraps_rsa_kem_recipients_with_kdf2_and_kdf3() {
    let rsa = rsa_recipient();
    let content = rsa.unwrap(RSA_KEM_CMS).expect("RSA-KEM KDF3");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(plain(content), b"RSA-KEM ok");

    let content = rsa.unwrap(RSA_KEM_KDF2_CMS).expect("RSA-KEM KDF2");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.22");
    assert_eq!(plain(content), b"RSA-KEM 3DES ok");

    let mut tampered = RSA_KEM_CMS.to_vec();
    tampered[260] ^= 0x80;
    assert!(rsa.unwrap(&tampered).is_err());

    let error = p256_recipient().unwrap(RSA_KEM_CMS).unwrap_err();
    assert!(error.contains("no recipientInfo matches"), "{error}");
}

#[test]
fn unwraps_cmsrc2wrap_and_ecmqv_recipients() {
    let p256 = p256_recipient();
    let content = p256.unwrap(RC2WRAP_CMS).expect("CMSRC2wrap ECDH");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(plain(content), b"CMSRC2wrap ok");

    let content = p256.unwrap(MQV_P256_CMS).expect("ECMQV P-256");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(plain(content), b"ECMQV ok");

    let p384 = p384_recipient();
    let content = p384.unwrap(MQV_P384_CMS).expect("ECMQV P-384");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(plain(content), b"ECMQV p384 ok");
    let error = p384.unwrap(MQV_P256_CMS).unwrap_err();
    assert!(error.contains("no recipientInfo matches"), "{error}");
}

#[test]
fn cmsrc2_key_unwrap_matches_rfc3217_vector() {
    let cek = hex("b70a25fbc9d86a86050ce0d711ead4d9");
    let kek = hex("fd04fd08060707fb0003fefffd02fe05");
    let wrapped =
        hex("70e699fb5701f7833330fb71e87c85a420bdc99af05d22af5a0e48d35f3138986cbaafb4b28d4f35");
    assert_eq!(
        p12::cmsrc2_key_unwrap(&kek, &wrapped, 40).expect("unwrap"),
        cek
    );
    let mut tampered = wrapped.clone();
    tampered[0] ^= 1;
    assert!(p12::cmsrc2_key_unwrap(&kek, &tampered, 40).is_err());
}

fn cms_extra_algorithm(oid: &str) -> AlgorithmIdentifierOwned {
    AlgorithmIdentifierOwned {
        oid: ObjectIdentifier::new_unwrap(oid),
        parameters: None,
    }
}

fn hex(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    (0..bytes.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(std::str::from_utf8(&bytes[index..index + 2]).unwrap(), 16).unwrap()
        })
        .collect()
}

#[test]
fn unwraps_p521_ecdh_cms_recipient() {
    let p521 = PubSecRecipient::from_pem(include_str!(
        "../tests/fixtures/pubsec/recipient-ec-p521.pem"
    ))
    .expect("P-521 recipient");
    let content = p521
        .unwrap(include_bytes!(
            "../tests/fixtures/pubsec/recipient-ec-p521.cms"
        ))
        .expect("unwrap P-521 ECDH CMS");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.42");
    assert_eq!(content.key.len(), 32);
    assert_eq!(
        content
            .decrypt_payload()
            .expect("decrypt")
            .expect("payload"),
        b"p521-eckey-ok"
    );
}

#[test]
fn unwraps_kek_recipient_info_with_aes_wrap_and_wrap_pad() {
    let content = unwrap_enveloped_with_kek(KEK_AES256_CMS, KEK_AES256_KEY).expect("KEK AES256");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(content.key.len(), 16);
    assert_eq!(plain(content), b"kek-aes256 ok");

    let key = hex("a1a2a3a4a5a6a7a8b1b2b3b4b5b6b7b8");
    let content = unwrap_enveloped_with_kek(KEK_AES128_PAD_CMS, &key).expect("KEK AES128 wrap-pad");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(plain(content), b"kek-aes128-pad ok");

    let wrong = b"wrong-kek-secret-material-000000";
    let error = unwrap_enveloped_with_kek(KEK_AES256_CMS, &wrong[..32]).unwrap_err();
    assert!(error.contains("KEKRecipientInfo"), "{error}");
    assert!(!error.contains("wrong-kek"), "{error}");
    let short = unwrap_enveloped_with_kek(KEK_AES256_CMS, &KEK_AES256_KEY[..16]).unwrap_err();
    assert!(short.contains("expected 32"), "{short}");
}

#[test]
fn kek_recipient_tries_every_entry_and_matches_kekid_when_given() {
    let content = unwrap_enveloped_with_kek(KEK_TWO_CMS, KEK_AES256_KEY).expect("try all KEKRI");
    assert_eq!(plain(content), b"kek-two-recipients ok");

    let content = unwrap_enveloped_with_kek_id(KEK_TWO_CMS, KEK_AES256_KEY, Some(b"\x00\x02"))
        .expect("match kekid 0002");
    assert_eq!(plain(content), b"kek-two-recipients ok");
    assert!(unwrap_enveloped_with_kek_id(KEK_TWO_CMS, KEK_AES256_KEY, Some(b"\x00\x01")).is_err());
    let missing =
        unwrap_enveloped_with_kek_id(KEK_TWO_CMS, KEK_AES256_KEY, Some(b"\x00\x09")).unwrap_err();
    assert!(missing.contains("no recipientInfo matches"), "{missing}");
}

#[test]
fn unwraps_password_recipient_info_with_pbkdf2_prfs() {
    let content = unwrap_enveloped_with_password_recipient(PWRI_SHA256_CMS, "recipient-secret")
        .expect("PBKDF2 SHA256 PWRI");
    assert_eq!(content.algorithm, "2.16.840.1.101.3.4.1.2");
    assert_eq!(content.key.len(), 16);
    assert_eq!(plain(content), b"pwri secret ok");

    let wrong = "wrong-password-secret-xyz";
    let error = unwrap_enveloped_with_password_recipient(PWRI_SHA256_CMS, wrong).unwrap_err();
    assert!(error.contains("PasswordRecipientInfo"), "{error}");
    assert!(!error.contains(wrong), "{error}");

    let content = unwrap_enveloped_with_password_recipient(PWRI_SHA1_CMS, "pwri-sha1-secret")
        .expect("PBKDF2 default SHA1 PWRI");
    assert_eq!(plain(content), b"pwri sha1 ok");

    let content =
        unwrap_enveloped_with_password_recipient(PWRI_SHA512_PAD_CMS, "pwri-sha512-secret")
            .expect("PBKDF2 SHA512 PWRI wrap-pad");
    assert_eq!(plain(content), b"pwri sha512 pad ok");

    let content =
        unwrap_enveloped_with_password_recipient(PWRI_OPENSSL_KEK_CMS, "openssl-pwri-secret")
            .expect("OpenSSL PWRI-KEK");
    assert_eq!(plain(content), b"openssl pwri ok");
    let error = unwrap_enveloped_with_password_recipient(PWRI_OPENSSL_KEK_CMS, wrong).unwrap_err();
    assert!(error.contains("PasswordRecipientInfo"), "{error}");
    assert!(!error.contains(wrong), "{error}");
}

#[test]
fn unlocks_pubsec_pdfs_with_kek_and_password_recipient() {
    let file = torcular_syntax::PdfFile::from_bytes(KEK_PDF.to_vec());
    let key = unlock_pubsec_with_kek(&file, KEK_AES256_KEY).expect("unlock KEK PDF");
    let document = file.document_with_pubsec_key(key.clone()).expect("pubsec document");
    let page = document.page_iter().next().expect("page");
    assert!(String::from_utf8_lossy(&document.get_page_content(page)).contains("Hello PubSec KEK"));

    let key_id = unlock_pubsec_with_kek_id(&file, KEK_AES256_KEY, Some(b"\x00\x01"))
        .expect("unlock KEK PDF by identifier");
    assert_eq!(key_id, key);
    let wrong_id = unlock_pubsec_with_kek_id(&file, KEK_AES256_KEY, Some(b"\x00\x02")).unwrap_err();
    assert!(wrong_id.contains("KEK identifier"), "{wrong_id}");

    let wrong = b"wrong-kek-secret-material-000000";
    let error = unlock_pubsec_with_kek(&file, &wrong[..32]).unwrap_err();
    assert!(!error.contains("wrong-kek"), "{error}");

    let file = torcular_syntax::PdfFile::from_bytes(PWRI_PDF.to_vec());
    let key =
        unlock_pubsec_with_password_recipient(&file, "recipient-secret").expect("unlock PWRI PDF");
    let document = file.document_with_pubsec_key(key).expect("pubsec document");
    let page = document.page_iter().next().expect("page");
    assert!(String::from_utf8_lossy(&document.get_page_content(page)).contains("Hello PubSec PWRI"));

    let wrong = "wrong-recipient-password-xyz";
    let error = unlock_pubsec_with_password_recipient(&file, wrong).unwrap_err();
    assert!(error.contains("PasswordRecipientInfo"), "{error}");
    assert!(!error.contains(wrong), "{error}");

    let wrong_kek = unlock_pubsec_with_kek(&file, KEK_AES256_KEY).unwrap_err();
    assert!(
        wrong_kek.contains("no /Recipients entry matches"),
        "{wrong_kek}"
    );
    let kek_file = torcular_syntax::PdfFile::from_bytes(KEK_PDF.to_vec());
    let wrong_password =
        unlock_pubsec_with_password_recipient(&kek_file, "recipient-secret").unwrap_err();
    assert!(
        wrong_password.contains("no /Recipients entry matches"),
        "{wrong_password}"
    );
}

#[test]
fn pwri_pbkdf2_parses_all_prfs_and_enforces_bounds() {
    fn der_uint(value: u32) -> Vec<u8> {
        let bytes = value.to_be_bytes();
        let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(3);
        let trimmed = &bytes[start..];
        let mut content = Vec::new();
        if trimmed[0] & 0x80 != 0 {
            content.push(0);
        }
        content.extend_from_slice(trimmed);
        der_tlv(0x02, &content)
    }
    fn pbkdf2_algorithm(
        iterations: u32,
        key_length: Option<u32>,
        prf_oid: Option<&str>,
    ) -> AlgorithmIdentifierOwned {
        let mut body = Vec::new();
        body.extend_from_slice(&der_tlv(0x04, b"saltsalt"));
        body.extend_from_slice(&der_uint(iterations));
        if let Some(key_length) = key_length {
            body.extend_from_slice(&der_uint(key_length));
        }
        if let Some(prf_oid) = prf_oid {
            let oid = ObjectIdentifier::new_unwrap(prf_oid);
            let oid_der = der::Encode::to_der(&oid).unwrap();
            let mut prf = oid_der;
            prf.extend_from_slice(&[0x05, 0x00]);
            body.extend_from_slice(&der_tlv(0x30, &prf));
        }
        let params = der_tlv(0x30, &body);
        AlgorithmIdentifierOwned {
            oid: ObjectIdentifier::new_unwrap("1.2.840.113549.1.5.12"),
            parameters: Some(der::Decode::from_der(&params).unwrap()),
        }
    }

    let expected = [
        ("1.2.840.113549.2.7", p12::HashAlg::Sha1),
        ("1.2.840.113549.2.8", p12::HashAlg::Sha224),
        ("1.2.840.113549.2.9", p12::HashAlg::Sha256),
        ("1.2.840.113549.2.10", p12::HashAlg::Sha384),
        ("1.2.840.113549.2.11", p12::HashAlg::Sha512),
    ];
    for (oid, hash) in expected {
        let parsed =
            cms_extra::parse_pbkdf2_parameters(&pbkdf2_algorithm(2048, Some(32), Some(oid)))
                .expect("valid PBKDF2 PRF");
        assert_eq!(parsed.hash, hash);
        assert_eq!(parsed.iterations, 2048);
        assert_eq!(parsed.key_length, Some(32));
    }
    let default_prf = cms_extra::parse_pbkdf2_parameters(&pbkdf2_algorithm(1024, None, None))
        .expect("default PRF");
    assert_eq!(default_prf.hash, p12::HashAlg::Sha1);
    assert_eq!(default_prf.key_length, None);

    let too_many =
        cms_extra::parse_pbkdf2_parameters(&pbkdf2_algorithm(1_000_001, None, None)).unwrap_err();
    assert!(too_many.contains("iterationCount"), "{too_many}");
    assert!(too_many.contains("limit"), "{too_many}");
    let zero = cms_extra::parse_pbkdf2_parameters(&pbkdf2_algorithm(0, None, None)).unwrap_err();
    assert!(zero.contains("at least 1"), "{zero}");
    let unsupported = cms_extra::parse_pbkdf2_parameters(&pbkdf2_algorithm(
        2048,
        None,
        Some("1.2.840.113549.2.6"),
    ))
    .unwrap_err();
    assert!(
        unsupported.contains("unsupported PBKDF2 PRF"),
        "{unsupported}"
    );

    let (kind, _) = parse_key_wrap_algorithm(&cms_extra_algorithm("2.16.840.1.101.3.4.1.45"))
        .expect("AES256 wrap");
    let too_long = cms_extra::pwri_kek_length(&kind, Some(65)).unwrap_err();
    assert!(too_long.contains("keyLength"), "{too_long}");
    assert!(
        too_long.contains("limit") || too_long.contains("outside"),
        "{too_long}"
    );
    let mismatch = cms_extra::pwri_kek_length(&kind, Some(16)).unwrap_err();
    assert!(mismatch.contains("does not match"), "{mismatch}");
}
