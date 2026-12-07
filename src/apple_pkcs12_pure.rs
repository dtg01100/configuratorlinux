//! Pure-Rust PKCS#12 encode + decode — replaces the
//! `openssl pkcs12 -export` / `openssl pkcs12 -info` shell-outs
//! that used to live in `src/apple_organization_export.rs` and
//! `src/openssl_vendor.rs`. The Windows-side vendored OpenSSL
//! brought in by the old shell-out is no longer needed either:
//! the binary now does no openssl work at all.
//!
//! Wire-format compatibility is verified by
//! `tests/cert_interop.rs` (renamed from
//! `_pkcs12_oracle_probe.rs`). That test is the regression fence:
//! if Apple ever updates the `.organization` PKCS#12 shape (e.g.
//! changes MAC algorithm or iteration count), the oracle test
//! will fail before the migration breaks production output.
//!
//! Implementation note: this module uses `p12-keystore 0.2.1`
//! pinned exactly. 0.3+ of that crate jumps to the cms 0.3.0-pre.1
//! toolchain which doesn't compile in our transitive graph
//! (hybrid-array version skew — verified 2026-10-21).

use crate::apple_pkcs12::{ApplePkcs12Identity, APPLE_PKCS12_PASSWORD};
use crate::org::OrgError;
use p12_keystore::{Certificate, KeyStore, KeyStoreEntry, PrivateKeyChain};
use std::path::Path;

/// Build a PKCS#12 PFX from an Apple-style self-signed cert +
/// matching PKCS#8 private key, both already on disk as PEM files
/// (the same shape `crate::keychain::generate_chain` writes).
///
/// `name` is used as both the keystore alias and as the
/// `localKeyId` in the safe bag — Apple Configurator 2 reads this
/// field and matches it against the cert's friendly name on the
/// device side, so changing it changes the .organization file's
/// semantics. The original shell-out version used `-name <name>`
/// in `openssl pkcs12 -export` for the same purpose.
pub fn encode_pfx(
    cert_pem_path: &Path,
    key_pem_path: &Path,
    name: &str,
) -> Result<Vec<u8>, OrgError> {
    // Cert: PEM → DER. The cert PEM blocks Apple emits via
    // `keychain::generate_chain` are `-----BEGIN CERTIFICATE-----`
    // wrappers around DER.
    let cert_pem_bytes = std::fs::read(cert_pem_path).map_err(OrgError::Io)?;
    let cert_pem_block = pem::parse(&cert_pem_bytes)
        .map_err(|e| OrgError::Invalid(format!("cert PEM parse: {e}")))?;
    if cert_pem_block.tag() != "CERTIFICATE" {
        return Err(OrgError::Invalid(format!(
            "expected CERTIFICATE PEM block, got {}",
            cert_pem_block.tag()
        )));
    }
    let cert_der = cert_pem_block.into_contents();

    // Key: PEM → PKCS#8 DER. `keychain::generate_chain` writes
    // PKCS#8 PEM (the `pem_encode_pkcs8_private_key` helper
    // unconditionally wraps in `-----BEGIN PRIVATE KEY-----`).
    let key_pem_bytes = std::fs::read(key_pem_path).map_err(OrgError::Io)?;
    let key_pem_block =
        pem::parse(&key_pem_bytes).map_err(|e| OrgError::Invalid(format!("key PEM parse: {e}")))?;
    if key_pem_block.tag() != "PRIVATE KEY" {
        return Err(OrgError::Invalid(format!(
            "expected PKCS#8 PRIVATE KEY PEM block, got {}",
            key_pem_block.tag()
        )));
    }
    let key_pkcs8_der = key_pem_block.into_contents();
    // The PEM tag can lie, and a `PRIVATE KEY` header around PKCS#1
    // or SEC1 bytes would sail straight through into the PFX — then
    // surface much later as a confusing failure in the CMS signing
    // path (`escalate`), long after the operator's import "succeeded".
    // Validate the shape here so the error names the real problem.
    ensure_pkcs8(&key_pkcs8_der)?;

    let cert = Certificate::from_der(&cert_der)
        .map_err(|e| OrgError::Invalid(format!("PFX encode: cert DER parse: {e}")))?;
    let chain = PrivateKeyChain::new(
        key_pkcs8_der.as_slice(),
        name.as_bytes(),
        std::iter::once(cert),
    );
    let mut ks = KeyStore::new();
    ks.add_entry(name, KeyStoreEntry::PrivateKeyChain(chain));

    let pfx = ks
        .writer(APPLE_PKCS12_PASSWORD)
        .write()
        .map_err(|e| OrgError::Invalid(format!("PFX encode: KeyStore::writer::write: {e}")))?;
    Ok(pfx)
}

/// Decode a PKCS#12 PFX blob back to a cert DER + matching
/// PKCS#8 private key DER — drop-in replacement for
/// `crate::openssl_vendor::decode_pfx_with_runner`.
pub fn decode_pfx(pfx_der: &[u8], password: &str) -> Result<ApplePkcs12Identity, OrgError> {
    let ks = KeyStore::from_pkcs12(pfx_der, password).map_err(classify_decode_error)?;
    let (_alias, keychain) = ks
        .private_key_chain()
        .ok_or_else(|| OrgError::Invalid("PFX contains no private key chain".into()))?;
    let leaf = keychain
        .chain()
        .first()
        .ok_or_else(|| OrgError::Invalid("PFX keychain has no leaf cert".into()))?;
    // A PFX built by some other tool could carry a PKCS#1/SEC1 key
    // under the PKCS#8 label. `ApplePkcs12Identity` promises PKCS#8
    // and the CMS signing path depends on it, so verify rather than
    // pass along a mislabelled key.
    ensure_pkcs8(keychain.key())?;
    Ok(ApplePkcs12Identity {
        cert_der: leaf.as_der().to_vec(),
        key_pkcs8_der: keychain.key().to_vec(),
    })
}

/// Turn a `p12_keystore::Error` into an operator-facing
/// [`OrgError::Invalid`], distinguishing "you supplied the wrong
/// password" from "this blob isn't a readable PFX".
///
/// The distinction matters: an operator re-importing a
/// `.organization` they didn't create needs to know whether to
/// re-enter a password or find a different file.
///
/// Classification is by variant, never by the `Display` string. The two
/// MAC-side variants decide it: `MacError` is what a wrong password breaks
/// (the MAC over the authenticated safe), and `UnpadError` is what a
/// PKCS#5/PKCS#7 unwrap leaves behind for the same reason.
///
/// `Pkcs5Error` carries a bare `String` — p12-keystore flattens
/// `pkcs5::Error` into `Pkcs5Error(format!("{e}"))` inside its own
/// `codec::decrypt`, so the inner type is gone before we see it. That string
/// is therefore *not* evidence: it is upstream prose that can be reworded in
/// any patch release. It is reported as what it is — a decryption failure
/// that could be either cause — instead of being guessed at.
fn classify_decode_error(e: p12_keystore::error::Error) -> OrgError {
    use p12_keystore::error::Error as Pk;
    let msg = format!("{e}");
    match &e {
        // A wrong password breaks the MAC over the authenticated safe. This
        // is the path every PFX we or Apple write takes, because both include
        // a MAC.
        Pk::MacError(_) | Pk::UnpadError => {
            OrgError::Invalid(format!("wrong PKCS#12 password ({msg})"))
        }
        // No typed clue available: the safe failed to decrypt and we cannot
        // say whether the password or the file is at fault. Naming both is
        // honest; picking one from the wording would be a guess that breaks
        // silently the next time upstream rephrases itself.
        Pk::Pkcs5Error(_) => OrgError::Invalid(format!(
            "could not decrypt the PKCS#12 safe — wrong password, or the file is corrupt ({msg})"
        )),
        // Everything else is a structural / parse problem: not a
        // password issue, so don't blame the operator's password.
        _ => OrgError::Invalid(format!("PFX decode failed: {msg}")),
    }
}

/// Verify that `der` really is a PKCS#8 `PrivateKeyInfo`.
///
/// `PrivateKeyInfo ::= SEQUENCE { version INTEGER,
///   privateKeyAlgorithm AlgorithmIdentifier, privateKey OCTET STRING,
///   attributes [0] IMPLICIT OPTIONAL }`
///
/// Structural check rather than a `PrivateKeyInfo::from_der` parse:
/// the concrete type is generic over its algorithm parameters, so a
/// direct parse needs a turbofish per key algorithm, and the
/// distinguishing shape is identical for all of them. PKCS#1
/// (`RSAPrivateKey ::= SEQUENCE { version, modulus, ... }`) and
/// SEC1 (`ECPrivateKey`) both fail here because their second element
/// is an INTEGER where PKCS#8 requires a SEQUENCE — which is exactly
/// the confusion we need to catch, since a PEM tag can lie but the
/// DER cannot.
pub(crate) fn ensure_pkcs8(der: &[u8]) -> Result<(), OrgError> {
    let bad = |what: &str| {
        OrgError::Invalid(format!(
            "private key is not PKCS#8 (expected a PrivateKeyInfo \
             SEQUENCE; {what}). Run `enroll init` to regenerate the \
             supervision key."
        ))
    };

    let seq = der_read_tlv(der, 0x30).ok_or_else(|| bad("no outer SEQUENCE"))?;
    // Stray trailing bytes mean this isn't a well-formed single
    // PrivateKeyInfo — refuse rather than silently ignoring them.
    if !seq.rest.is_empty() {
        return Err(bad("trailing bytes after the SEQUENCE"));
    }

    // version: INTEGER (normally 0, but v2 is 1 — accept either, we
    // only care that it's an INTEGER and not a nested structure).
    // Each read returns `rest`, the bytes after the element just
    // consumed — the next element starts there.
    let after_version = der_read_tlv(seq.value, 0x02)
        .ok_or_else(|| bad("missing version INTEGER"))?
        .rest;
    // privateKeyAlgorithm: AlgorithmIdentifier, itself a SEQUENCE.
    // This is the element that separates PKCS#8 from PKCS#1/SEC1,
    // where the second element is an INTEGER instead.
    der_read_tlv(after_version, 0x30).ok_or_else(|| {
        bad("second element is not an AlgorithmIdentifier SEQUENCE, so this is PKCS#1 or SEC1")
    })?;

    Ok(())
}

/// Minimal DER TLV reader. Given a buffer whose first byte has tag
/// `want`, returns that element's value bytes plus `rest`, the bytes
/// immediately following it (i.e. where the next sibling element
/// begins).
struct DerTlv<'a> {
    value: &'a [u8],
    rest: &'a [u8],
}

fn der_read_tlv(buf: &[u8], want: u8) -> Option<DerTlv<'_>> {
    if buf.first()? != &want {
        return None;
    }
    let (len, len_bytes) = der_read_len(&buf[1..])?;
    let start = 1 + len_bytes;
    let end = start.checked_add(len)?;
    Some(DerTlv {
        value: buf.get(start..end)?,
        rest: buf.get(end..)?,
    })
}

/// DER definite-length decoder. Returns `(length, bytes_consumed)`.
fn der_read_len(buf: &[u8]) -> Option<(usize, usize)> {
    let first = *buf.first()?;
    if first < 0x80 {
        return Some((first as usize, 1));
    }
    let n = (first & 0x7f) as usize;
    if n == 0 || n > 4 {
        return None; // indefinite length, or absurdly large
    }
    let mut len = 0usize;
    for b in buf.get(1..=n)? {
        len = (len << 8) | *b as usize;
    }
    Some((len, 1 + n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apple_pkcs12::APPLE_PKCS12_PASSWORD;
    use std::path::PathBuf;

    /// A fresh RSA-2048 self-signed cert + matching PKCS#8 key,
    /// written to `dir` in exactly the shape `keychain::generate_chain`
    /// produces (so `encode_pfx` sees real production input).
    /// Returns (cert_pem_path, key_pem_path).
    fn real_cert_and_key(dir: &Path) -> (PathBuf, PathBuf) {
        let sup = dir.join("supervision");
        let artifacts = crate::keychain::generate_chain(
            &sup,
            crate::keychain::KeychainOpts {
                org_name: "Probe Org".into(),
                org_id: uuid::Uuid::parse_str("a1b2c3d4-e5f6-4789-8abc-def012345678").unwrap(),
                ..Default::default()
            },
        )
        .expect("generate_chain should succeed");
        (artifacts.root_path, artifacts.intermediate_key_path)
    }

    // ── M1: wrong-password error classification ──────────────────
    //
    // This is the behaviour that had no coverage after the openssl
    // shell-out was deleted. Before the fix, `decode_pfx` classified
    // by substring-matching the Display string ("password" / "mac" /
    // "decrypt"), which happened to work against p12-keystore 0.2.1's
    // "MAC tag mismatch" but was fragile: any upstream reword would
    // silently degrade the operator-facing message. The test pins
    // the message, and the fix classifies on the typed error variant.

    #[test]
    fn decode_pfx_wrong_password_reports_password_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (cert_pem, key_pem) = real_cert_and_key(dir.path());
        let pfx = encode_pfx(&cert_pem, &key_pem, "Probe Org").expect("encode should succeed");

        let res = decode_pfx(&pfx, "definitely-not-apples-password");

        match res {
            Err(OrgError::Invalid(msg)) => {
                let lower = msg.to_lowercase();
                assert!(
                    lower.contains("password"),
                    "wrong-password error should say so; got: {msg}"
                );
                assert!(
                    !lower.contains("decode failed"),
                    "wrong-password error must not be reported as a generic \
                     decode failure; got: {msg}"
                );
                // A PFX with a MAC has a *definite* answer: the MAC failed,
                // so the password is wrong. Hedging here would be a
                // regression in message quality.
                assert!(
                    !lower.contains("or the file is corrupt"),
                    "a MAC failure is a definite wrong-password verdict; got: {msg}"
                );
            }
            other => panic!("expected OrgError::Invalid on wrong password, got {other:?}"),
        }
    }

    /// `Pkcs5Error`'s detail string must never decide the classification.
    ///
    /// p12-keystore flattens `pkcs5::Error` into `Pkcs5Error(String)`, so the
    /// inner type is gone before our code sees it. The previous version
    /// substring-matched that string for "mac tag"/"mac verify" and reported
    /// a definite wrong password when it hit — a decision that would silently
    /// degrade the moment upstream reworded the message. Every wording below
    /// (including the ones that used to match) must produce the honest
    /// either-cause message instead.
    #[test]
    fn a_pkcs5_wording_never_decides_the_password_question() {
        use p12_keystore::error::Error as Pk;

        for wording in [
            "MAC tag mismatch",
            "mac verify failure",
            "unpad error while decrypting",
            "invalid aes key size",
            "",
        ] {
            let classified = classify_decode_error(Pk::Pkcs5Error(wording.to_string()));
            let OrgError::Invalid(msg) = classified else {
                panic!("expected OrgError::Invalid for {wording:?}");
            };
            let lower = msg.to_lowercase();
            assert!(
                lower.contains("wrong password"),
                "the message must still name the password as a possibility: {msg}"
            );
            assert!(
                lower.contains("or the file is corrupt"),
                "an untyped PKCS#5 failure cannot pin the cause, so both must be \
                 named; wording {wording:?} produced: {msg}"
            );
        }
    }

    /// The structural variants stay structural: a malformed blob must not be
    /// blamed on the operator's password, and vice versa.
    #[test]
    fn a_structural_error_is_never_a_password_error() {
        use p12_keystore::error::Error as Pk;

        for e in [
            Pk::InvalidVersion,
            Pk::InvalidParameters,
            Pk::UnsupportedContentType,
            Pk::InvalidData,
        ] {
            let classified = classify_decode_error(e);
            let OrgError::Invalid(msg) = classified else {
                panic!("expected OrgError::Invalid");
            };
            assert!(
                !msg.to_lowercase().contains("password"),
                "a structural error must not blame the password: {msg}"
            );
        }
    }

    // ── M2: garbage blob is a generic decode failure, not a
    // password failure. Guards against over-broad classification
    // (the flip side of M1).

    #[test]
    fn decode_pfx_garbage_blob_reports_generic_failure() {
        let res = decode_pfx(&[0u8; 16], APPLE_PKCS12_PASSWORD);
        match res {
            Err(OrgError::Invalid(msg)) => {
                let lower = msg.to_lowercase();
                assert!(
                    !lower.contains("password"),
                    "a malformed blob is not a password problem; got: {msg}"
                );
            }
            other => panic!("expected OrgError::Invalid on garbage blob, got {other:?}"),
        }
    }

    #[test]
    fn decode_pfx_truncated_pfx_reports_generic_failure() {
        // A real PFX with the tail chopped off: parses far enough to
        // hit a structural error, not a MAC check.
        let dir = tempfile::tempdir().unwrap();
        let (cert_pem, key_pem) = real_cert_and_key(dir.path());
        let pfx = encode_pfx(&cert_pem, &key_pem, "Probe Org").expect("encode should succeed");
        let truncated = &pfx[..pfx.len() / 2];

        let res = decode_pfx(truncated, APPLE_PKCS12_PASSWORD);
        assert!(res.is_err(), "truncated PFX must not decode successfully");
        if let Err(OrgError::Invalid(msg)) = res {
            assert!(
                !msg.to_lowercase().contains("password"),
                "a truncated PFX is not a password problem; got: {msg}"
            );
        }
    }

    // ── M3: encode rejects a key file that isn't a PRIVATE KEY PEM ──

    #[test]
    fn encode_pfx_rejects_key_file_that_is_a_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let (cert_pem, _key_pem) = real_cert_and_key(dir.path());

        // Hand encode_pfx the cert where it expects the key. It must
        // refuse rather than build a bogus PFX.
        let res = encode_pfx(&cert_pem, &cert_pem, "Probe Org");
        match res {
            Err(OrgError::Invalid(msg)) => {
                assert!(
                    msg.contains("PRIVATE KEY"),
                    "error should name the expected PEM tag; got: {msg}"
                );
            }
            other => panic!("expected OrgError::Invalid when key file is a cert, got {other:?}"),
        }
    }

    #[test]
    fn encode_pfx_rejects_cert_file_that_is_a_private_key() {
        let dir = tempfile::tempdir().unwrap();
        let (_cert_pem, key_pem) = real_cert_and_key(dir.path());

        let res = encode_pfx(&key_pem, &key_pem, "Probe Org");
        match res {
            Err(OrgError::Invalid(msg)) => {
                assert!(
                    msg.contains("CERTIFICATE"),
                    "error should name the expected PEM tag; got: {msg}"
                );
            }
            other => panic!("expected OrgError::Invalid when cert file is a key, got {other:?}"),
        }
    }

    // ── M4: encode rejects a key PEM whose tag promises PKCS#8 but
    // whose payload is PKCS#1 (RSA PRIVATE KEY) or SEC1 (EC PRIVATE
    // KEY) material. This is the B3/B7 data-correctness gap: the old
    // code took any bytes under a "PRIVATE KEY" header at face value,
    // so a PKCS#1 key would round-trip into
    // `ApplePkcs12Identity::key_pkcs8_der` mislabelled as PKCS#8 and
    // only fail much later, in the CMS signing path.

    #[test]
    fn encode_pfx_rejects_pkcs1_bytes_under_a_pkcs8_tag() {
        // The real B3/B7 case: the PEM header says "PRIVATE KEY"
        // (i.e. PKCS#8) but the payload is genuinely PKCS#1 DER —
        // `RSAPrivateKey ::= SEQUENCE { version, modulus, ... }`,
        // which lacks the `PrivateKeyInfo` wrapper's
        // algorithm-OID field. Tag inspection can't catch this; only
        // parsing can.
        let dir = tempfile::tempdir().unwrap();
        let (cert_pem, key_pem) = real_cert_and_key(dir.path());

        // Extract the PKCS#1 body out of the PKCS#8 wrapper. Our
        // `generate_chain` writes PKCS#8, so unwrap one level:
        // PrivateKeyInfo ::= SEQUENCE { INTEGER version,
        //   AlgorithmIdentifier, OCTET STRING privateKey }
        // and the OCTET STRING holds the PKCS#1 RSAPrivateKey.
        let pkcs8_der = pem::parse(std::fs::read(&key_pem).unwrap())
            .unwrap()
            .into_contents();
        let pkcs1_der = pkcs1_body(&pkcs8_der).expect("PKCS#8 should wrap a PKCS#1 body");

        // Label the PKCS#1 bytes as PKCS#8 — exactly the kind of
        // mislabelling that used to sail straight through.
        let mislabelled = dir.path().join("mislabelled.pem");
        std::fs::write(
            &mislabelled,
            pem::encode(&pem::Pem::new("PRIVATE KEY", pkcs1_der)),
        )
        .unwrap();

        let res = encode_pfx(&cert_pem, &mislabelled, "Probe Org");
        match res {
            Err(OrgError::Invalid(msg)) => {
                assert!(
                    msg.contains("PKCS#8"),
                    "error should explain that PKCS#8 is required; got: {msg}"
                );
            }
            other => panic!(
                "expected OrgError::Invalid on PKCS#1 bytes labelled PKCS#8, \
                 got {:?}",
                other.map(|b| b.len())
            ),
        }
    }

    /// Pull the `RSAPrivateKey` out of a PKCS#8 `PrivateKeyInfo`,
    /// reusing the production DER reader.
    fn pkcs1_body(pkcs8_der: &[u8]) -> Option<Vec<u8>> {
        let seq = der_read_tlv(pkcs8_der, 0x30)?;
        let after_version = der_read_tlv(seq.value, 0x02)?.rest;
        let after_alg = der_read_tlv(after_version, 0x30)?.rest;
        let octets = der_read_tlv(after_alg, 0x04)?; // privateKey OCTET STRING
        Some(octets.value.to_vec())
    }

    #[test]
    fn decode_pfx_rejects_pfx_carrying_a_non_pkcs8_key() {
        // B7, properly covered. The previous version of this test
        // built its PFX via `encode_pfx`, which now validates the key
        // itself — so it could never reach the decode-side check. A
        // negative control (deleting `ensure_pkcs8(keychain.key())`
        // from `decode_pfx`) left the suite green, proving it was
        // vacuous.
        //
        // This test bypasses our encoder and builds the PFX with
        // `p12-keystore` directly, injecting genuine PKCS#1 bytes —
        // exactly what a third-party `.organization` exporter would
        // put there. Decode must refuse it rather than hand
        // mislabelled bytes to the CMS signing path.
        use p12_keystore::{Certificate, KeyStore, KeyStoreEntry, PrivateKeyChain};

        let dir = tempfile::tempdir().unwrap();
        let (cert_pem, key_pem) = real_cert_and_key(dir.path());

        // PKCS#1 body out of our real PKCS#8 key.
        let pkcs8_der = pem::parse(std::fs::read(&key_pem).unwrap())
            .unwrap()
            .into_contents();
        let pkcs1 = pkcs1_body(&pkcs8_der).expect("fixture should unwrap");
        let cert_der = pem::parse(std::fs::read(&cert_pem).unwrap())
            .unwrap()
            .into_contents();

        // Assemble the PFX behind our encoder's back.
        let cert = Certificate::from_der(&cert_der).unwrap();
        let chain = PrivateKeyChain::new(&pkcs1, b"foreign", vec![cert]);
        let mut ks = KeyStore::new();
        ks.add_entry("foreign", KeyStoreEntry::PrivateKeyChain(chain));
        let foreign_pfx = ks
            .writer(APPLE_PKCS12_PASSWORD)
            .write()
            .expect("third-party PFX should build");

        // Sanity: the blob really does parse, it just carries the
        // wrong key format. Without this the test could pass for the
        // wrong reason (a malformed PFX would fail earlier).
        assert!(
            p12_keystore::KeyStore::from_pkcs12(&foreign_pfx, APPLE_PKCS12_PASSWORD).is_ok(),
            "fixture must be a readable PFX — otherwise this test proves nothing"
        );

        let res = decode_pfx(&foreign_pfx, APPLE_PKCS12_PASSWORD);
        match res {
            Err(OrgError::Invalid(msg)) => {
                assert!(
                    msg.contains("PKCS#8"),
                    "error should name the expected key format; got: {msg}"
                );
            }
            other => panic!(
                "decode_pfx accepted a PFX carrying a PKCS#1 key: {:?}",
                other.map(|i| i.key_pkcs8_der.len())
            ),
        }
    }

    #[test]
    fn decode_pfx_returns_key_that_really_is_pkcs8() {
        // The mirror of the previous test on the decode side (B7):
        // whatever comes out of a PFX must pass the same PKCS#8
        // shape check, not merely be labelled as such. These exact
        // bytes are what the CMS signing path hands to a PKCS#8
        // parser at escalate() time, so validating here means the
        // operator sees a clear message instead of a signing failure
        // three commands later.
        let dir = tempfile::tempdir().unwrap();
        let (cert_pem, key_pem) = real_cert_and_key(dir.path());
        let pfx = encode_pfx(&cert_pem, &key_pem, "Probe Org").expect("encode should succeed");

        let id = decode_pfx(&pfx, APPLE_PKCS12_PASSWORD).expect("decode should succeed");

        assert!(
            !id.key_pkcs8_der.is_empty(),
            "decoded key must not be empty"
        );
        assert_eq!(
            id.key_pkcs8_der[0], 0x30,
            "PKCS#8 PrivateKeyInfo must start with a SEQUENCE tag"
        );
        ensure_pkcs8(&id.key_pkcs8_der)
            .expect("decoded key must be a well-formed PKCS#8 PrivateKeyInfo");
    }

    // ── direct unit coverage of the PKCS#8 shape check itself ──

    #[test]
    fn ensure_pkcs8_accepts_real_pkcs8() {
        let dir = tempfile::tempdir().unwrap();
        let (_cert_pem, key_pem) = real_cert_and_key(dir.path());
        let der = pem::parse(std::fs::read(&key_pem).unwrap())
            .unwrap()
            .into_contents();
        ensure_pkcs8(&der).expect("generate_chain writes PKCS#8; must validate");
    }

    #[test]
    fn ensure_pkcs8_rejects_pkcs1_shape() {
        let dir = tempfile::tempdir().unwrap();
        let (_cert_pem, key_pem) = real_cert_and_key(dir.path());
        let pkcs8_der = pem::parse(std::fs::read(&key_pem).unwrap())
            .unwrap()
            .into_contents();
        let pkcs1 = pkcs1_body(&pkcs8_der).expect("fixture should unwrap");
        let err = ensure_pkcs8(&pkcs1).expect_err("PKCS#1 must not pass as PKCS#8");
        assert!(
            format!("{err}").contains("PKCS#8"),
            "error should name the expected format; got: {err}"
        );
    }

    #[test]
    fn ensure_pkcs8_rejects_garbage_and_truncation() {
        assert!(ensure_pkcs8(&[]).is_err(), "empty input");
        assert!(ensure_pkcs8(&[0x00]).is_err(), "single zero byte");
        assert!(ensure_pkcs8(&[0x30, 0x00]).is_err(), "empty SEQUENCE");
        assert!(ensure_pkcs8(b"not der at all").is_err(), "ascii garbage");

        // A truncated but structurally plausible SEQUENCE: the length
        // byte promises more than the buffer holds.
        assert!(
            ensure_pkcs8(&[0x30, 0x10, 0x02, 0x01, 0x00]).is_err(),
            "truncated SEQUENCE"
        );

        // A well-formed SEQUENCE with trailing garbage after it.
        let mut with_tail = vec![0x30, 0x06, 0x02, 0x01, 0x00, 0x30, 0x01, 0x00];
        with_tail.push(0xff);
        assert!(
            ensure_pkcs8(&with_tail).is_err(),
            "trailing bytes after the SEQUENCE"
        );
    }
}
