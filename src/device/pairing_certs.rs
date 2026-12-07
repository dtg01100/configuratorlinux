//! The host certificate chain a lockdown `Pair` request must carry.
//!
//! Apple's `lockdownd` validates the pair record before it will show
//! the "Trust This Computer?" prompt, and the shape it accepts is
//! narrow. This module builds exactly that shape, mirroring the
//! reference implementations that do pair modern iOS (pymobiledevice3's
//! `ca.py` and libimobiledevice's `userpref.c`):
//!
//! ```text
//! root   : self-signed,    empty subject + issuer, CA:TRUE (critical)
//! host   : signed by root, empty subject + issuer, CA:FALSE (critical),
//!          KeyUsage digitalSignature + keyEncipherment (critical)
//! device : signed by root, same profile as host, plus a
//!          SubjectKeyIdentifier, public key = the device's own key as
//!          lockdownd advertises it
//! ```
//!
//! All three are PEM, RSA-2048 / SHA-256, serial 1, valid from one
//! minute ago (backdated, because a device at setup time may have a
//! clock a little behind ours) to ten years out.
//!
//! ## Why we build these ourselves
//!
//! `idevice` 0.1.65/0.1.68 ship a pairing implementation that reuses the
//! *root* certificate as the host certificate (`RootCertificate` and
//! `HostCertificate` are byte-identical) and tags every certificate —
//! including the leaves — `CA:TRUE`. A modern device answers that record
//! with `InvalidPairRecord` before it ever prompts, so pairing never
//! completes. The certificates are the part that could not be worked
//! around from outside the crate; [`crate::device::pairing`] drives the
//! rest of the protocol itself.
//!
//! ## Which `x509-cert` this uses
//!
//! The `builder` API from `x509-cert` 0.2 (imported as `x509_cert_02`),
//! not the 0.3 the rest of the crate uses. 0.3 targets `signature` 3.0,
//! and the `rsa` signer we have is 0.9 (`signature` 2.0) — the two do
//! not interoperate. 0.2 is already in the tree via `idevice`, its
//! `Profile::Leaf` is exactly the leaf shape Apple wants, and it is what
//! the upstream crate's own (root-only) pairing code signs with.
//!
//! ## Key generation
//!
//! Keys come from `rcgen`'s `aws-lc-rs` backend, the same one
//! `enroll init` uses for the supervision identity: the `rsa` crate's
//! own keygen takes tens of seconds in a debug build, and pairing needs
//! two fresh keys every time.

use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use rsa::{RsaPrivateKey, RsaPublicKey};
use sha2::Sha256;
use thiserror::Error;
use x509_cert_02::builder::{Builder, CertificateBuilder, Profile};
use x509_cert_02::der::asn1::GeneralizedTime;
use x509_cert_02::der::pem::LineEnding;
use x509_cert_02::der::EncodePem;
use x509_cert_02::name::Name;
use x509_cert_02::serial_number::SerialNumber;
use x509_cert_02::spki::SubjectPublicKeyInfoOwned;
use x509_cert_02::time::{Time, Validity};
use x509_cert_02::Certificate;

/// How far the certificates are backdated. A device whose clock is a
/// little behind ours rejects a chain that is not yet valid, and
/// pairing happens at setup time, when the clock is the least reliable
/// thing on the device.
const BACKDATE: std::time::Duration = std::time::Duration::from_secs(60);

/// Certificate lifetime: long enough that a pairing record never
/// expires in practice. Same window the reference implementations use.
const LIFETIME: std::time::Duration = std::time::Duration::from_secs(10 * 365 * 24 * 60 * 60);

/// Serial number for all three certificates; they share the empty
/// issuer name, and this is the value devices have been tested against.
const SERIAL: u8 = 1;

#[derive(Debug, Error)]
pub enum PairingCertError {
    #[error("device public key is not a PKCS#1 RSA public key: {0}")]
    DeviceKey(String),
    #[error("host key generation failed: {0}")]
    Keygen(String),
    #[error("host private key is not usable: {0}")]
    HostKey(String),
    #[error("certificate construction failed: {0}")]
    Build(String),
    #[error("certificate encoding failed: {0}")]
    Encode(String),
}

/// The PEM artifacts a `Pair` request needs, plus the host private key
/// that goes into the record only *after* the device accepts.
///
/// `Debug` is implemented by hand rather than derived: two of these fields
/// are PEM private keys, and `Vec<u8>`'s derived `Debug` prints their bytes
/// as a decimal array — recoverable key material in any log line, panic
/// message or `{chain:?}` in a test. The manual impl names the field and its
/// length instead.
#[derive(Clone)]
pub struct PairingChain {
    /// Root CA, self-signed. Goes in `RootCertificate`.
    pub root_cert_pem: Vec<u8>,
    /// Leaf signed by the root, carrying the host key. `HostCertificate`.
    pub host_cert_pem: Vec<u8>,
    /// Leaf signed by the root, carrying the device's public key.
    /// `DeviceCertificate`.
    pub device_cert_pem: Vec<u8>,
    /// Root private key, PKCS#8 PEM. `RootPrivateKey`.
    pub root_key_pem: Vec<u8>,
    /// Host private key, PKCS#8 PEM. `HostPrivateKey`, added to the
    /// record once the device returns the escrow bag.
    pub host_key_pem: Vec<u8>,
}

impl std::fmt::Debug for PairingChain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingChain")
            .field(
                "root_cert_pem",
                &format_args!("{} bytes", self.root_cert_pem.len()),
            )
            .field(
                "host_cert_pem",
                &format_args!("{} bytes", self.host_cert_pem.len()),
            )
            .field(
                "device_cert_pem",
                &format_args!("{} bytes", self.device_cert_pem.len()),
            )
            .field(
                "root_key_pem",
                &format_args!("<redacted {} bytes>", self.root_key_pem.len()),
            )
            .field(
                "host_key_pem",
                &format_args!("<redacted {} bytes>", self.host_key_pem.len()),
            )
            .finish()
    }
}

/// Build the three-certificate chain a `Pair` request carries for
/// `device_public_key_pem` — the blob lockdownd returns for
/// `DevicePublicKey`, i.e. a PKCS#1 `RSA PUBLIC KEY` in PEM.
pub fn build(device_public_key_pem: &[u8]) -> Result<PairingChain, PairingCertError> {
    let device_key_text = std::str::from_utf8(device_public_key_pem)
        .map_err(|e| PairingCertError::DeviceKey(format!("not UTF-8: {e}")))?;
    let device_public = RsaPublicKey::from_pkcs1_pem(device_key_text)
        .map_err(|e| PairingCertError::DeviceKey(e.to_string()))?;

    let root_key = generate_rsa_key()?;
    let host_key = generate_rsa_key()?;
    let validity = validity()?;

    // Root: self-signed, CA:TRUE.
    let root_cert = sign_cert(
        Profile::Root,
        &root_key,
        &public_key_of(&root_key)?,
        validity,
    )?;

    let empty_issuer = Name::default();
    // Host leaf: the key this host will present in TLS sessions.
    let host_cert = sign_cert(
        Profile::Leaf {
            issuer: empty_issuer.clone(),
            enable_key_agreement: false,
            enable_key_encipherment: true,
            include_subject_key_identifier: false,
        },
        &root_key,
        &public_key_of(&host_key)?,
        validity,
    )?;

    // Device leaf: certifies the *device's* key, which is how the
    // device recognises the record as being about itself.
    let device_cert = sign_cert(
        Profile::Leaf {
            issuer: empty_issuer,
            enable_key_agreement: false,
            enable_key_encipherment: true,
            include_subject_key_identifier: true,
        },
        &root_key,
        &SubjectPublicKeyInfoOwned::from_key(device_public)
            .map_err(|e| PairingCertError::DeviceKey(e.to_string()))?,
        validity,
    )?;

    Ok(PairingChain {
        root_cert_pem: pem_cert(&root_cert)?,
        host_cert_pem: pem_cert(&host_cert)?,
        device_cert_pem: pem_cert(&device_cert)?,
        root_key_pem: pem_key(&root_key)?,
        host_key_pem: pem_key(&host_key)?,
    })
}

/// One RSA-2048 key: generated by `rcgen` (fast, aws-lc-rs) and then
/// parsed into the `rsa` type the certificate builder signs with.
fn generate_rsa_key() -> Result<RsaPrivateKey, PairingCertError> {
    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256)
        .map_err(|e| PairingCertError::Keygen(e.to_string()))?;
    let der = key_pair.serialize_der();
    RsaPrivateKey::from_pkcs8_der(&der).map_err(|e| PairingCertError::HostKey(e.to_string()))
}

fn public_key_of(key: &RsaPrivateKey) -> Result<SubjectPublicKeyInfoOwned, PairingCertError> {
    SubjectPublicKeyInfoOwned::from_key(RsaPublicKey::from(key))
        .map_err(|e| PairingCertError::HostKey(e.to_string()))
}

/// Validity window shared by all three certificates: now minus one
/// minute, to now plus ten years.
fn validity() -> Result<Validity, PairingCertError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| PairingCertError::Build(format!("system time before the epoch: {e}")))?;
    let time = |d: std::time::Duration| {
        GeneralizedTime::from_unix_duration(d)
            .map(Time::GeneralTime)
            .map_err(|e| PairingCertError::Build(e.to_string()))
    };
    Ok(Validity {
        not_before: time(now.saturating_sub(BACKDATE))?,
        not_after: time(now + LIFETIME)?,
    })
}

/// Build + sign one certificate. The subject is always the empty
/// `Name` — the device identifies the certificates by their position
/// in the record, not by name.
fn sign_cert(
    profile: Profile,
    signing_key: &RsaPrivateKey,
    public_key: &SubjectPublicKeyInfoOwned,
    validity: Validity,
) -> Result<Certificate, PairingCertError> {
    let serial =
        SerialNumber::new(&[SERIAL]).map_err(|e| PairingCertError::Build(e.to_string()))?;
    let signer = SigningKey::<Sha256>::new(signing_key.clone());
    CertificateBuilder::new(
        profile,
        serial,
        validity,
        Name::default(),
        public_key.clone(),
        &signer,
    )
    .map_err(|e| PairingCertError::Build(e.to_string()))?
    .build()
    .map_err(|e| PairingCertError::Build(e.to_string()))
}

fn pem_cert(cert: &Certificate) -> Result<Vec<u8>, PairingCertError> {
    cert.to_pem(LineEnding::LF)
        .map(|s| s.into_bytes())
        .map_err(|e| PairingCertError::Encode(e.to_string()))
}

fn pem_key(key: &RsaPrivateKey) -> Result<Vec<u8>, PairingCertError> {
    key.to_pkcs8_pem(LineEnding::LF)
        .map(|s| s.as_bytes().to_vec())
        .map_err(|e| PairingCertError::Encode(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs1::EncodeRsaPublicKey;
    use rsa::traits::PublicKeyParts;
    use x509_cert_02::der::{Decode, DecodePem};

    /// OIDs we assert on, as strings so the test does not care which
    /// `const-oid` version carries them.
    const OID_BASIC_CONSTRAINTS: &str = "2.5.29.19";
    const OID_KEY_USAGE: &str = "2.5.29.15";
    const OID_SUBJECT_KEY_ID: &str = "2.5.29.14";

    /// `PairingChain` holds two PEM private keys, and its `Debug` is what a
    /// panicking assertion or a `{chain:?}` log line renders. The derived
    /// version printed them as decimal `Vec<u8>` arrays — key material in a
    /// support ticket.
    #[test]
    fn the_debug_form_never_prints_key_material() {
        let chain = build(&device_key_pem()).expect("chain should build");
        let rendered = format!("{chain:?}");

        // No PEM armouring, and none of the key bytes in decimal form.
        assert!(
            !rendered.contains("PRIVATE"),
            "a Debug line must never carry key material: {rendered}"
        );
        let first_bytes: Vec<String> = chain
            .root_key_pem
            .iter()
            .take(12)
            .map(|b| b.to_string())
            .collect();
        let decimal_run = first_bytes.join(", ");
        assert!(
            !rendered.contains(&decimal_run),
            "the key bytes must not appear as a decimal array: {rendered}"
        );

        // And the shape is still useful for debugging.
        assert!(rendered.contains("PairingChain"));
        assert!(rendered.contains("root_key_pem"));
        assert!(rendered.contains("<redacted"));
        assert!(rendered.contains(&format!("{} bytes", chain.root_cert_pem.len())));
    }

    /// A stand-in for the device's advertised public key. 1024 bits is
    /// plenty for a shape test and keeps a debug build quick; the
    /// chain builder only needs it to parse.
    fn device_key_pem() -> Vec<u8> {
        let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).unwrap();
        RsaPublicKey::from(&key)
            .to_pkcs1_pem(LineEnding::LF)
            .unwrap()
            .into_bytes()
    }

    fn extensions(cert: &Certificate) -> Vec<(String, bool)> {
        cert.tbs_certificate
            .extensions
            .as_ref()
            .map(|exts| {
                exts.iter()
                    .map(|e| (e.extn_id.to_string(), e.critical))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Everything the device validates structurally: three distinct
    /// PEM certs, a chain that hangs off the root, the device's own key
    /// inside the device certificate, and leaves that are not CAs.
    #[test]
    fn builds_a_chain_the_device_can_verify() {
        let device_key = device_key_pem();
        let chain = build(&device_key).expect("chain");

        let root = Certificate::from_pem(&chain.root_cert_pem).unwrap();
        let host = Certificate::from_pem(&chain.host_cert_pem).unwrap();
        let device = Certificate::from_pem(&chain.device_cert_pem).unwrap();

        // Three different certificates — the upstream crate's bug was
        // that the host certificate *was* the root.
        assert_ne!(chain.root_cert_pem, chain.host_cert_pem);
        assert_ne!(chain.root_cert_pem, chain.device_cert_pem);
        assert_ne!(chain.host_cert_pem, chain.device_cert_pem);

        // Empty subject and issuer everywhere; the leaves are issued by
        // the root.
        for cert in [&root, &host, &device] {
            assert_eq!(&cert.tbs_certificate.subject, &Name::default());
        }
        assert_eq!(root.tbs_certificate.issuer, root.tbs_certificate.subject);
        for cert in [&host, &device] {
            assert_eq!(cert.tbs_certificate.issuer, root.tbs_certificate.subject);
        }

        // Extension shape: BasicConstraints is critical on all three and
        // carries the CA flag the device checks; the leaves also carry a
        // critical KeyUsage that allows signatures and key encipherment.
        let basic_constraints = |cert: &Certificate| {
            let ext = cert
                .tbs_certificate
                .extensions
                .as_ref()
                .expect("extensions")
                .iter()
                .find(|e| e.extn_id.to_string() == OID_BASIC_CONSTRAINTS)
                .expect("BasicConstraints");
            assert!(ext.critical, "BasicConstraints must be critical");
            x509_cert_02::ext::pkix::BasicConstraints::from_der(ext.extn_value.as_bytes())
                .expect("decode BasicConstraints")
        };
        assert!(basic_constraints(&root).ca, "root must be a CA");
        assert!(!basic_constraints(&host).ca, "host leaf must not be a CA");
        assert!(
            !basic_constraints(&device).ca,
            "device leaf must not be a CA"
        );

        for cert in [&host, &device] {
            let ext = cert
                .tbs_certificate
                .extensions
                .as_ref()
                .expect("extensions")
                .iter()
                .find(|e| e.extn_id.to_string() == OID_KEY_USAGE)
                .expect("KeyUsage");
            assert!(ext.critical, "KeyUsage must be critical");
            let usage =
                x509_cert_02::ext::pkix::KeyUsage::from_der(ext.extn_value.as_bytes()).unwrap();
            assert!(usage.digital_signature());
            assert!(usage.key_encipherment());
        }

        // The device certificate is the only one that needs a subject key
        // identifier; both reference implementations build it that way.
        assert!(!extensions(&host)
            .iter()
            .any(|(oid, _)| oid == OID_SUBJECT_KEY_ID));
        assert!(extensions(&device)
            .iter()
            .any(|(oid, _)| oid == OID_SUBJECT_KEY_ID));

        // The device certificate certifies the device's own key: the
        // BIT STRING is the PKCS#1 RSAPublicKey the device advertised.
        let advertised =
            RsaPublicKey::from_pkcs1_pem(std::str::from_utf8(&device_key).unwrap()).unwrap();
        let expected = advertised.to_pkcs1_der().unwrap();
        assert_eq!(
            device
                .tbs_certificate
                .subject_public_key_info
                .subject_public_key
                .raw_bytes(),
            expected.as_bytes()
        );

        // Backdated, long-lived, serial 1.
        for cert in [&root, &host, &device] {
            let validity = cert.tbs_certificate.validity;
            assert!(
                validity.not_before.to_unix_duration().as_secs()
                    <= std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                "not_before must be in the past"
            );
            assert_eq!(cert.tbs_certificate.serial_number.as_bytes(), &[SERIAL]);
        }
    }

    #[test]
    fn keys_are_pkcs8_pem_and_distinct() {
        let chain = build(&device_key_pem()).unwrap();
        for (pem, label) in [(&chain.root_key_pem, "root"), (&chain.host_key_pem, "host")] {
            let text = std::str::from_utf8(pem).unwrap();
            assert!(text.starts_with("-----BEGIN PRIVATE KEY-----"), "{label}");
            assert!(text.ends_with("-----END PRIVATE KEY-----\n"), "{label}");
        }
        let root = RsaPrivateKey::from_pkcs8_pem(std::str::from_utf8(&chain.root_key_pem).unwrap())
            .unwrap();
        let host = RsaPrivateKey::from_pkcs8_pem(std::str::from_utf8(&chain.host_key_pem).unwrap())
            .unwrap();
        assert_ne!(
            root.to_public_key().n(),
            host.to_public_key().n(),
            "root and host keys must differ"
        );
    }

    #[test]
    fn rejects_a_non_rsa_device_key() {
        let err = build(b"-----BEGIN CERTIFICATE-----\nnope\n-----END CERTIFICATE-----\n")
            .expect_err("must reject");
        assert!(matches!(err, PairingCertError::DeviceKey(_)));
    }
}
