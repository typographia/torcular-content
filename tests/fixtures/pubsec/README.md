# Adobe.PubSec fixture

- pubsec_s5.pdf: pdfium FRC 3.5 conformance file
  (testing/corpus/fx/FRC_3.5_part1/FRC_3.5_Filter_PubSec_SubFilter_s5.pdf).
  Encrypted with /Filter /Adobe.PubSec, /SubFilter /adbe.pkcs7.s5, /V 4,
  /R 131102 (FRC-specific value), /CFM /AESV2, /Length 128, /EncryptMetadata
  true, /StmF and /StrF /DefaultCryptFilter.
- recipient.pem: the matching certificate and RSA private key, extracted from
  pkcs_12_phantom.pfx (password 111111, see the corpus Introduction.txt) with
  openssl pkcs12 -legacy.  Subject CN=pkcs#12_phantom, serial
  55ED0171FCBB22AA4F5BC3B9D79906DC, matching the EnvelopedData recipientInfo.

recipient.cms: the /CF /DefaultCryptFilter /Recipients EnvelopedData blob
extracted from the PDF (387 bytes), used by the CMS unwrap tests.

torcular-content::PubSecRecipient unwraps this blob with recipient.pem (RSA
PKCS#1 v1.5, recipient matched by issuer+serial or subjectKeyIdentifier) and
returns a 24-byte DES-EDE3 key, its CBC IV and the 32-byte enveloped payload;
EnvelopedContent::decrypt_payload decrypts that payload (DES-EDE3-CBC,
PKCS#7) to the 24-byte file key.  Note the fixture labels /CFM AESV2 with a
128-bit length while the CMS payload actually yields a 24-byte key, an FRC
conformance inconsistency.  Object-level decryption and security-handler
integration are still pending; the CLI keeps
rejecting the file with "unsupported security handler: Adobe.PubSec"
(crates/torcular-cli/tests/pubsec.rs pins the diagnostic).
