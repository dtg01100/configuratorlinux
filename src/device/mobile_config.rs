//! `com.apple.mobile.MCInstall` lockdown service client.
//!
//! DIY port of `pymobiledevice3.services.mobile_config.MobileConfigService`
//! over `tokio::io::AsyncRead + AsyncWrite`. `idevice` 0.1.65 doesn't
//! ship this service, and stubbing it out means we'd have to talk
//! binary plist over raw TLS anyway — so we own the protocol layer
//! end to end.
//!
//! ## Wire format
//!
//! Every request is a plist dict that *starts with* `RequestType` (e.g.
//! `"SetCloudConfiguration"`). Responses are also plist dicts; success
//! carries `Status=Acknowledged`. Both are framed as **a 4-byte
//! big-endian length prefix followed by an XML plist body** — this is
//! `ServiceConnection.send_recv_prefixed` + `build_plist(..., FMT_XML)`
//! in pymobiledevice3, and the device closes the socket on anything else.
//! An earlier version of this module sent unframed *binary* plists; the
//! device answered every one with an immediate EOF.
//!
//! ```text
//! request:  [len:u32be] <xml plist>{"RequestType": "SetCloudConfiguration", ...}
//! response: [len:u32be] <xml plist>{"Status": "Acknowledged"}          -- happy path
//!                        {"Status": "Error", "ErrorChain": [{"ErrorCode": 14002}]}
//! ```
//!
//! Error code 14002 means "CloudConfigurationAlreadyPresent" — the
//! only program-detectable error condition we have to branch on.
//! SCEP/NSURLError chains become [`MobileConfigError::NeedsConnectivity`]
//! so enrollment can defer profile installation until Setup Assistant;
//! every other error remains a hard failure.
//!
//! ## Service name
//!
//! `com.apple.mobile.MCInstall` (the constant
//! [`SERVICE_NAME`] is the [`Idevice::start_service`] argument).
//!
//! ## Two implementations behind one trait
//!
//! [`MobileConfigService`] is the real protocol client over any
//! `AsyncRead + AsyncWrite + Unpin + Send`. The companion
//! [`MockMobileConfigService`] records calls + holds scripted
//! responses for tests; see the test-only `mock` constructors below.

use async_trait::async_trait;
use plist::{Dictionary, Value};
#[cfg(test)]
use std::sync::{Arc, Mutex};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Lockdown service name for `MobileConfigService`. Pass this to
/// `Idevice::start_service` to obtain a stream before constructing
/// the struct.
pub const SERVICE_NAME: &str = "com.apple.mobile.MCInstall";

/// Cloud-configuration-already-present error code. Returned in
/// `ErrorChain[0].ErrorCode` when a SetCloudConfiguration request is
/// sent to a device that has a cloud config already installed
/// (typically a previously-supervised device that we need to re-enroll).
pub const ERROR_CLOUD_CONFIGURATION_ALREADY_PRESENT: i64 = 14002;

/// Set true on plist responses that acknowledge the request. Any
/// other `Status` (or absent key) means failure.
const STATUS_ACKNOWLEDGED: &str = "Acknowledged";

#[derive(Debug, Error)]
pub enum MobileConfigError {
    #[error("cloud configuration already present on device")]
    AlreadyPresent,
    #[error("device disconnected (broken pipe / connection reset)")]
    Disconnected,
    #[error("profile installation failed: {0}")]
    ProfileError(String),
    #[error("escalation failed: {0}")]
    EscalationFailed(String),
    #[error("device operation needs network connectivity: {0}")]
    NeedsConnectivity(String),
    #[error("profile install must wait for Setup Assistant: {0}")]
    NeedsSetupAssistant(String),
    #[error("generic protocol failure: {0}")]
    Protocol(String),
    #[error("plist encode/decode failed: {0}")]
    Plist(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<plist::Error> for MobileConfigError {
    fn from(e: plist::Error) -> Self {
        MobileConfigError::Plist(e.to_string())
    }
}

/// Public, dyn-compatible view of the MobileConfigService. The full
/// set of methods we expose matches pymobiledevice3's API surface
/// for the operations Phase 4 needs. `&dyn MobileConfigServiceLike`
/// is what [`crate::enrollment`] holds while driving the enrollment.
#[async_trait]
pub trait MobileConfigServiceLike: Send + Sync {
    /// Retrieve the device's current cloud configuration dict, or
    /// `None` if no cloud config has been applied yet.
    async fn get_cloud_configuration(&self) -> Result<Option<Dictionary>, MobileConfigError>;

    /// Apply a new cloud configuration. Returns
    /// [`MobileConfigError::AlreadyPresent`] when the device already
    /// has one; the caller decides whether to re-enroll or surface
    /// the conflict.
    async fn set_cloud_configuration(&self, config: Dictionary) -> Result<(), MobileConfigError>;

    /// Escalate to supervisor privileges using a keybag (PEM key +
    /// cert concatenated). After escalation, silent profile install
    /// is unlocked.
    async fn escalate(&self, keybag_bytes: &[u8]) -> Result<(), MobileConfigError>;

    /// Install a .mobileconfig profile (XML plist bytes). Interactive
    /// on the device — user taps an "Install" prompt.
    ///
    /// Kept for pymobiledevice3 API parity even though the current
    /// orchestrator only uses the silent path; the trait is the
    /// documented service surface for Phase 4.
    #[allow(dead_code)]
    async fn install_profile(&self, payload: &[u8]) -> Result<(), MobileConfigError>;

    /// Escalate, then install the profile silently (no UI prompt).
    /// This is the path `enroll run` uses because the user is
    /// supervised-via-USB and isn't at the screen.
    async fn install_profile_silent(
        &self,
        keybag_bytes: &[u8],
        payload: &[u8],
    ) -> Result<(), MobileConfigError>;

    /// Store a profile for Setup Assistant to install after the device
    /// has connectivity. Used when immediate SCEP/MDM enrollment cannot
    /// reach its server yet.
    async fn store_profile(&self, payload: &[u8], purpose: &str) -> Result<(), MobileConfigError>;

    /// Erase all content and settings (`RequestType = EraseDevice`): a
    /// factory reset, not a cloud-configuration clear. The device comes back
    /// unsupervised. The connection drops out as the device reboots; we
    /// swallow the resulting BrokenPipe / ConnectionReset as expected.
    async fn erase_device(
        &self,
        preserve_data_plan: bool,
        disallow_proximity_setup: bool,
    ) -> Result<(), MobileConfigError>;

    /// Reboot the device (`RequestType = RestartDevice`). The device
    /// drops off the service socket as it goes down; like
    /// [`erase_device`](Self::erase_device), a disconnect after the
    /// request lands is success, not failure. A reboot is destructive
    /// to any in-flight work (an interrupted enrollment or restore must
    /// be restarted), so callers gate it behind an explicit confirm /
    /// `--yes` — this method itself never asks.
    async fn restart_device(&self) -> Result<(), MobileConfigError>;
}

/// Production implementation. Wraps any tokio duplex stream the
/// caller has — typically an `idevice` TLS-protected socket opened
/// via `lockdown.start_service(SERVICE_NAME)`. We don't tie to
/// `idevice::IdeviceConnection` directly so the same code can run
/// against tests (test streams) and against any future transport.
///
/// The wire protocol reads/writes binary plist *dicts* with no
/// length prefix (plist bytes include their own framing). Methods
/// hold an internal `Mutex` to serialize requests. tokio's
/// `AsyncRead` + `AsyncWrite` is per-task exclusive anyway in practice,
/// so the mutex is mostly about making the API `&self` rather than
/// `&mut self`.
pub struct MobileConfigService {
    stream: tokio::sync::Mutex<Box<dyn AsyncReadWrite + Send + Unpin>>,
}

impl MobileConfigService {
    /// Wrap a freshly-opened stream. Caller owns the stream and must
    /// keep it alive for the service's lifetime.
    pub fn new(stream: Box<dyn AsyncReadWrite + Send + Unpin>) -> Self {
        Self {
            stream: tokio::sync::Mutex::new(stream),
        }
    }

    /// Send a dict, receive a dict. Internal helper used by every
    /// `MobileConfigServiceLike` method. Checks the response for
    /// `"Status" == "Acknowledged"`; if not, folds the error into
    /// an appropriate [`MobileConfigError`] variant (notably
    /// [`MobileConfigError::AlreadyPresent`] for code 14002).
    async fn send_recv(&self, request: Dictionary) -> Result<Dictionary, MobileConfigError> {
        let mut stream = self.stream.lock().await;

        // Frame: 4-byte big-endian length + XML plist body. See the module
        // docs — this is `send_recv_prefixed(build_plist(..., FMT_XML))` in
        // pymobiledevice3, and the device closes on unframed binary.
        let mut body = Vec::<u8>::new();
        plist::to_writer_xml(&mut body, &Value::Dictionary(request))?;
        let mut framed = Vec::with_capacity(4 + body.len());
        framed.extend_from_slice(&(body.len() as u32).to_be_bytes());
        framed.extend_from_slice(&body);
        // A write-side disconnect (the device rebooted mid-request) must
        // classify like a read-side one: callers such as `erase_device`
        // rely on `Disconnected` to recognise an expected teardown.
        stream.write_all(&framed).await.map_err(map_io)?;
        stream.flush().await.map_err(map_io)?;

        // Receive: read exactly 4 length bytes, then exactly that many.
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(e) => return Err(map_io(e)),
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len > 16 * 1024 * 1024 {
            return Err(MobileConfigError::Protocol(format!(
                "response length {len} exceeds the 16 MiB cap"
            )));
        }

        let mut buf = vec![0u8; len];
        if let Err(e) = stream.read_exact(&mut buf).await {
            return Err(map_io(e));
        }

        let resp: Value = plist::from_bytes(&buf).map_err(|e| {
            // The body may be XML or binary; `from_bytes` sniffs the magic,
            // so either is accepted on the way in.
            MobileConfigError::Plist(e.to_string())
        })?;
        let resp_dict = resp
            .into_dictionary()
            .ok_or_else(|| MobileConfigError::Protocol("response was not a dict".into()))?;
        drop(stream); // release the lock before returning

        // Check status
        let status = resp_dict.get("Status").and_then(|v| v.as_string());
        match status {
            Some(s) if s == STATUS_ACKNOWLEDGED => Ok(resp_dict),
            Some(other) => {
                // Walk the ErrorChain for both the well-known 14002 code and
                // a human-readable reason. Reporting only `Status=Error`
                // leaves the operator (and whoever reads the ticket) with
                // nothing to act on — the device always says *why*.
                let mut codes: Vec<i64> = Vec::new();
                let mut domains: Vec<String> = Vec::new();
                let mut reasons: Vec<String> = Vec::new();
                if let Some(chain) = resp_dict.get("ErrorChain").and_then(|v| v.as_array()) {
                    for entry in chain {
                        let Some(d) = entry.as_dictionary() else {
                            continue;
                        };
                        if let Some(code) = d.get("ErrorCode").and_then(|e| match e {
                            Value::Integer(i) => i.as_signed(),
                            _ => None,
                        }) {
                            codes.push(code);
                        }
                        if let Some(domain) = d.get("ErrorDomain").and_then(|v| v.as_string()) {
                            domains.push(domain.to_string());
                        }
                        if let Some(desc) = d.get("ErrorDescription").and_then(|v| v.as_string()) {
                            reasons.push(desc.to_string());
                        } else if let Some(domain) =
                            d.get("ErrorDomain").and_then(|v| v.as_string())
                        {
                            reasons.push(domain.to_string());
                        }
                    }
                }
                if codes.contains(&ERROR_CLOUD_CONFIGURATION_ALREADY_PRESENT) {
                    return Err(MobileConfigError::AlreadyPresent);
                }

                let needs_connectivity = codes.contains(&-1009)
                    || domains.iter().any(|domain| {
                        domain == "NSURLErrorDomain" || domain == "MCSCEPErrorDomain"
                    });
                let needs_setup = domains.iter().any(|domain| domain == "MDMErrorDomain");
                let detail = if codes.is_empty() && reasons.is_empty() {
                    String::new()
                } else {
                    let mut parts = Vec::new();
                    if !codes.is_empty() {
                        parts.push(format!(
                            "code {}",
                            codes
                                .iter()
                                .map(|c| c.to_string())
                                .collect::<Vec<_>>()
                                .join(",")
                        ));
                    }
                    if !reasons.is_empty() {
                        parts.push(reasons.join("; "));
                    }
                    format!(" ({})", parts.join(": "))
                };
                if needs_connectivity {
                    return Err(MobileConfigError::NeedsConnectivity(format!(
                        "service returned Status={other:?}{detail}"
                    )));
                }
                if needs_setup {
                    return Err(MobileConfigError::NeedsSetupAssistant(format!(
                        "service returned Status={other:?}{detail}"
                    )));
                }
                Err(MobileConfigError::Protocol(format!(
                    "service returned Status={other:?}{detail}"
                )))
            }
            None => Err(MobileConfigError::Protocol(format!(
                "non-acknowledged response without Status: {resp_dict:?}"
            ))),
        }
    }
}

/// Convenience type alias for the production stream requirement.
/// Tests can substitute an in-memory duplex via
/// [`tokio::io::duplex`].
pub trait AsyncReadWrite: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> AsyncReadWrite for T {}

/// Map an I/O error from either direction of the exchange. A peer that
/// vanished is [`MobileConfigError::Disconnected`] no matter whether the
/// write or the read noticed it; everything else keeps its detail as
/// [`MobileConfigError::Io`].
fn map_io(e: std::io::Error) -> MobileConfigError {
    if is_disconnect(&e) {
        MobileConfigError::Disconnected
    } else {
        MobileConfigError::Io(e)
    }
}

/// Does this I/O error mean the peer went away (as opposed to a real
/// fault worth reporting as-is)? Mid-erase disconnects are normal here.
fn is_disconnect(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::NotConnected
    )
}

#[async_trait]
impl MobileConfigServiceLike for MobileConfigService {
    async fn get_cloud_configuration(&self) -> Result<Option<Dictionary>, MobileConfigError> {
        let mut req = Dictionary::new();
        req.insert(
            "RequestType".into(),
            Value::String("GetCloudConfiguration".into()),
        );
        let resp = self.send_recv(req).await?;
        Ok(resp.get("CloudConfiguration").and_then(|v| match v {
            Value::Dictionary(d) => Some(d.clone()),
            _ => None,
        }))
    }

    async fn set_cloud_configuration(&self, config: Dictionary) -> Result<(), MobileConfigError> {
        let mut req = Dictionary::new();
        req.insert(
            "RequestType".into(),
            Value::String("SetCloudConfiguration".into()),
        );
        req.insert("CloudConfiguration".into(), Value::Dictionary(config));
        self.send_recv(req).await?;
        Ok(())
    }

    async fn escalate(&self, keybag_bytes: &[u8]) -> Result<(), MobileConfigError> {
        // PKCS7 escalation flow per pymobiledevice3:
        //   1. Send `Escalate` with the supervisor cert (DER) and get a
        //      per-device `Challenge` bytes back.
        //   2. PKCS7-sign the challenge with the intermediate private key
        //      (ECDSA P-256 + SHA-256), embed the intermediate cert in the
        //      envelope's certificate set, and send the DER envelope as
        //      `SignedRequest` on an `EscalateResponse`.
        //   3. `ProceedWithKeybagMigration` to finish the handshake.
        //
        // The previous placeholder sent an empty `SignedRequest` (zero-byte
        // envelope); the device rejects it and production enrollment cannot
        // proceed past escalation.

        // Step 1: advertise our supervisor cert and receive the challenge.
        let cert_der = extract_cert_der(keybag_bytes)?;
        let mut req = Dictionary::new();
        req.insert("RequestType".into(), Value::String("Escalate".into()));
        req.insert("SupervisorCertificate".into(), Value::Data(cert_der));
        let challenge_resp = self.send_recv(req).await?;
        let challenge = challenge_resp
            .get("Challenge")
            .and_then(|v| v.as_data())
            .ok_or_else(|| {
                MobileConfigError::EscalationFailed(
                    "Escalate response missing Challenge field".into(),
                )
            })?;

        // Step 2: PKCS7-sign the challenge bytes and send the envelope.
        let signed_request = pkcs7_sign_challenge(keybag_bytes, challenge)?;
        let mut resp = Dictionary::new();
        resp.insert(
            "RequestType".into(),
            Value::String("EscalateResponse".into()),
        );
        resp.insert("SignedRequest".into(), Value::Data(signed_request));
        self.send_recv(resp).await?;

        // Step 3: keybag migration handshake completion.
        let mut proceed = Dictionary::new();
        proceed.insert(
            "RequestType".into(),
            Value::String("ProceedWithKeybagMigration".into()),
        );
        self.send_recv(proceed).await.map_err(|e| match e {
            MobileConfigError::ProfileError(m) => MobileConfigError::EscalationFailed(m),
            other => other,
        })?;
        Ok(())
    }

    async fn install_profile(&self, payload: &[u8]) -> Result<(), MobileConfigError> {
        let mut req = Dictionary::new();
        req.insert("RequestType".into(), Value::String("InstallProfile".into()));
        req.insert("Payload".into(), Value::Data(payload.to_vec()));
        self.send_recv(req).await?;
        Ok(())
    }

    async fn install_profile_silent(
        &self,
        keybag_bytes: &[u8],
        payload: &[u8],
    ) -> Result<(), MobileConfigError> {
        self.escalate(keybag_bytes).await?;
        let mut req = Dictionary::new();
        req.insert(
            "RequestType".into(),
            Value::String("InstallProfileSilent".into()),
        );
        req.insert("Payload".into(), Value::Data(payload.to_vec()));
        self.send_recv(req).await?;
        Ok(())
    }

    async fn store_profile(&self, payload: &[u8], purpose: &str) -> Result<(), MobileConfigError> {
        let mut req = Dictionary::new();
        req.insert("RequestType".into(), Value::String("StoreProfile".into()));
        req.insert("ProfileData".into(), Value::Data(payload.to_vec()));
        req.insert("Purpose".into(), Value::String(purpose.to_string()));
        self.send_recv(req).await?;
        Ok(())
    }

    async fn erase_device(
        &self,
        preserve_data_plan: bool,
        disallow_proximity_setup: bool,
    ) -> Result<(), MobileConfigError> {
        let mut req = Dictionary::new();
        req.insert("RequestType".into(), Value::String("EraseDevice".into()));
        req.insert(
            "PreserveDataPlan".into(),
            Value::Boolean(preserve_data_plan),
        );
        req.insert(
            "DisallowProximitySetup".into(),
            Value::Boolean(disallow_proximity_setup),
        );
        // The device typically disconnects mid-erase; that's not an
        // error from our perspective.
        match self.send_recv(req).await {
            Ok(_) => Ok(()),
            Err(MobileConfigError::Disconnected) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn restart_device(&self) -> Result<(), MobileConfigError> {
        let mut req = Dictionary::new();
        req.insert("RequestType".into(), Value::String("RestartDevice".into()));
        // The device is going down; a disconnect (read- or write-side)
        // after the request lands is the expected teardown, exactly
        // like `erase_device`. Anything else (a device-side rejection)
        // still surfaces.
        match self.send_recv(req).await {
            Ok(_) => Ok(()),
            Err(MobileConfigError::Disconnected) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Pull the cert block out of a keybag PEM file and return its DER.
/// Standalone helper so callers don't need to write the keybag to
/// disk just to extract the supervisor cert (the orchestrator's
/// `enrollment::run` could pass `keybag_bytes` directly).
fn extract_cert_der(keybag_bytes: &[u8]) -> Result<Vec<u8>, MobileConfigError> {
    let s = std::str::from_utf8(keybag_bytes)
        .map_err(|e| MobileConfigError::EscalationFailed(format!("non-utf8 keybag: {e}")))?;
    let begin = s.find("-----BEGIN CERTIFICATE-----").ok_or_else(|| {
        MobileConfigError::EscalationFailed("no CERTIFICATE block in keybag".into())
    })?;
    let body_start = begin + "-----BEGIN CERTIFICATE-----".len();
    let end_rel = s[body_start..]
        .find("-----END CERTIFICATE-----")
        .ok_or_else(|| MobileConfigError::EscalationFailed("no CERTIFICATE END".into()))?;
    let end = body_start + end_rel;
    let block = &s[begin..end + "-----END CERTIFICATE-----".len()];
    let parsed = pem::parse(block)
        .map_err(|e| MobileConfigError::EscalationFailed(format!("pem parse: {e}")))?;
    Ok(parsed.into_contents())
}

/// Pull the PKCS#8 private-key PEM block out of a keybag file. The
/// keybag is `key_pem || cert_pem`, so the cert markers come after the
/// key markers. Matches any PEM key block (PKCS#8 `-----BEGIN PRIVATE
/// KEY-----`, PKCS#1 `-----BEGIN RSA PRIVATE KEY-----`, or EC
/// variants) — what matters is the `PRIVATE KEY` substring in the
/// begin marker.
fn extract_key_pem_block(keybag_bytes: &[u8]) -> Result<&[u8], MobileConfigError> {
    let s = std::str::from_utf8(keybag_bytes)
        .map_err(|e| MobileConfigError::EscalationFailed(format!("non-utf8 keybag: {e}")))?;
    let begin = s
        .find("-----BEGIN")
        .ok_or_else(|| MobileConfigError::EscalationFailed("no PEM block in keybag".into()))?;
    if !s[begin..].contains("PRIVATE KEY") {
        return Err(MobileConfigError::EscalationFailed(
            "first PEM block in keybag is not a private key".into(),
        ));
    }
    // The key block ends at the first "-----END" line that closes it
    // (we use the "PRIVATE KEY-----" end marker specifically so the
    // scan doesn't accidentally hit a `-----END CERTIFICATE-----` line).
    let end_marker = "-----END";
    let end = s[begin..]
        .find(end_marker)
        .ok_or_else(|| MobileConfigError::EscalationFailed("no PEM END marker".into()))?
        + begin;
    // Walk forward to the end of the line ("-----END ... KEY-----").
    let end_line_end = s[end..]
        .find('\n')
        .ok_or_else(|| MobileConfigError::EscalationFailed("unterminated PEM key block".into()))?
        + end;
    Ok(&s.as_bytes()[begin..end_line_end])
}

/// Build the PKCS7/CMS SignedData envelope Apple expects on
/// `EscalateResponse.SignedRequest`. Per pymobiledevice3's
/// `MobileConfigService.escalate()`:
///
/// 1. Take the bytes the device returned in
///    `Escalate.Challenge` as the eContent of a SignedData with
///    eContentType `id-data` (1.2.840.113549.1.7.1).
/// 2. Wrap the eContent in an `OCTET STRING`-tagged `Any` so the
///    inner value is just the challenge bytes — openssl and other
///    CMS verifiers hash only those bytes (per RFC 5652 § 5.4), not
///    the OCTET STRING's tag/length octets.
/// 3. Sign the DER-encoded signed attributes with the supervision
///    key + SHA-256. **Both key types Apple Configurator can mint are
///    supported:** ECDSA-P256 and RSA-2048 (PKCS#1 v1.5, which is what
///    pyca/cryptography's `PKCS7SignatureBuilder.add_signer` produces for
///    an RSA key). RSA is the default for `enroll init`, so an
///    RSA-only org used to fail here with "unknown/unsupported
///    algorithm OID: 1.2.840.113549.1.1.1" — the id for `rsaEncryption`.
/// 4. Include the intermediate cert in the SignedData's certificate
///    set so the verifier has the chain anchor.
pub fn pkcs7_sign_challenge(
    keybag_bytes: &[u8],
    challenge: &[u8],
) -> Result<Vec<u8>, MobileConfigError> {
    use cms::builder::{SignedDataBuilder, SignerInfoBuilder};
    use cms::cert::{CertificateChoices, IssuerAndSerialNumber};
    use cms::content_info::ContentInfo;
    use cms::signed_data::{EncapsulatedContentInfo, SignerIdentifier};
    use der::{Any, Decode, Encode, Tag};
    use spki::AlgorithmIdentifierOwned;

    // Parse the cert + key PEM blocks out of the keybag. We re-use
    // `extract_cert_der` for the cert (DER is what we need to embed
    // in the envelope, since it's already a parsed byte string).
    let cert_der = extract_cert_der(keybag_bytes)?;
    let key_pem = extract_key_pem_block(keybag_bytes)?;
    let key_pem_str = std::str::from_utf8(key_pem)
        .map_err(|e| MobileConfigError::EscalationFailed(format!("non-utf8 key pem: {e}")))?;

    let cert = x509_cert::Certificate::from_der(&cert_der)
        .map_err(|e| MobileConfigError::EscalationFailed(format!("cert DER parse: {e}")))?;

    // EncapsulatedContentInfo: eContentType=id-data, eContent is an
    // OCTET STRING containing the challenge. Pass the raw bytes
    // (not the full DER-encoded OCTET STRING) as the Any's value so
    // `content.value()` matches what the device hashed originally.
    let content = EncapsulatedContentInfo {
        econtent_type: const_oid::db::rfc5911::ID_DATA,
        econtent: Some(
            Any::new(Tag::OctetString, challenge.to_vec())
                .map_err(|e| MobileConfigError::EscalationFailed(format!("Any::new: {e}")))?,
        ),
    };

    let digest_alg = AlgorithmIdentifierOwned {
        oid: const_oid::db::rfc5912::ID_SHA_256,
        parameters: None,
    };

    let sid = SignerIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber {
        issuer: cert.tbs_certificate().issuer().clone(),
        serial_number: cert.tbs_certificate().serial_number().clone(),
    });

    // Build one SignedData with the signer chosen by the key's own
    // algorithm. `cms`'s builder is generic over the signer, so the two
    // branches differ only in which key type is handed to
    // `add_signer_info`; everything above is shared.
    let mut builder = SignedDataBuilder::new(&content);
    builder
        .add_digest_algorithm(digest_alg.clone())
        .map_err(|e| MobileConfigError::EscalationFailed(format!("add digest: {e}")))?
        .add_certificate(CertificateChoices::Certificate(cert.clone()))
        .map_err(|e| MobileConfigError::EscalationFailed(format!("add certificate: {e}")))?;

    // `p256::SecretKey::from_pkcs8_pem` comes from this trait; keep the
    // import function-scoped so it does not collide with the RSA one.
    use p256::pkcs8::DecodePrivateKey;

    if let Ok(secret_key) = p256::SecretKey::from_pkcs8_pem(key_pem_str) {
        let signing_key: ecdsa::SigningKey<p256::NistP256> = ecdsa::SigningKey::from(secret_key);
        let signer_info_builder = SignerInfoBuilder::new(sid, digest_alg, &content, None)
            .map_err(|e| MobileConfigError::EscalationFailed(format!("SignerInfoBuilder: {e}")))?;
        builder
            .add_signer_info::<ecdsa::SigningKey<p256::NistP256>, p256::ecdsa::DerSignature>(
                signer_info_builder,
                &signing_key,
            )
            .map_err(|e| MobileConfigError::EscalationFailed(format!("add signer info: {e}")))?;
    } else {
        // Not EC — try RSA (PKCS#1 v1.5 + SHA-256). `rsa-08` is the
        // `spki` 0.8 / `signature` 3 line that `cms` 0.3 builds against;
        // the `rsa` 0.9 in the tree is the `spki` 0.7 line and would not
        // compile here.
        use rsa_08::pkcs8::DecodePrivateKey as _;
        use sha2_011::Sha256;

        let private_key = rsa_08::RsaPrivateKey::from_pkcs8_pem(key_pem_str).map_err(|e| {
            MobileConfigError::EscalationFailed(format!(
                "PKCS#8 parse: not an EC or RSA private key ({e})"
            ))
        })?;
        let signing_key = rsa_08::pkcs1v15::SigningKey::<Sha256>::new(private_key);
        let signer_info_builder = SignerInfoBuilder::new(sid, digest_alg, &content, None)
            .map_err(|e| MobileConfigError::EscalationFailed(format!("SignerInfoBuilder: {e}")))?;
        builder
            .add_signer_info::<rsa_08::pkcs1v15::SigningKey<Sha256>, rsa_08::pkcs1v15::Signature>(
                signer_info_builder,
                &signing_key,
            )
            .map_err(|e| MobileConfigError::EscalationFailed(format!("add signer info: {e}")))?;
    }

    let content_info: ContentInfo = builder
        .build()
        .map_err(|e| MobileConfigError::EscalationFailed(format!("build: {e}")))?;
    let der = content_info
        .to_der()
        .map_err(|e| MobileConfigError::EscalationFailed(format!("encode: {e}")))?;
    Ok(der)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(test)]
    use std::sync::{Arc, Mutex};
    use tokio::io::duplex;

    fn script_acknowledged() -> Dictionary {
        let mut d = Dictionary::new();
        d.insert("Status".into(), Value::String(STATUS_ACKNOWLEDGED.into()));
        d
    }

    #[tokio::test]
    async fn set_cloud_configuration_sends_wrapped_payload() {
        // Set up a producer (the service) and consumer (the script
        // server) connected via an in-memory duplex.
        let (a, b) = duplex(64 * 1024);

        let svc = MobileConfigService::new(Box::new(a));
        let captured: Arc<Mutex<Vec<Dictionary>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_echo = captured.clone();

        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            // First request is SetCloudConfiguration.
            let req = server.read_request().await.unwrap();
            captured_echo.lock().unwrap().push(req.clone());
            // Respond with Ack.
            server.write_response(script_acknowledged()).await.unwrap();
        });

        let mut payload = Dictionary::new();
        payload.insert("IsSupervised".into(), Value::Boolean(true));
        payload.insert("OrganizationName".into(), Value::String("Acme".into()));
        svc.set_cloud_configuration(payload).await.unwrap();
        server.await.unwrap();

        let requests = captured.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let req = &requests[0];
        assert_eq!(
            req.get("RequestType").and_then(|v| v.as_string()),
            Some("SetCloudConfiguration")
        );
        // The payload must be nested under "CloudConfiguration",
        // NOT at the top level.
        assert!(req.get("IsSupervised").is_none());
        let nested = req
            .get("CloudConfiguration")
            .and_then(|v| v.as_dictionary())
            .expect("CloudConfiguration must be a dict");
        assert_eq!(nested.get("IsSupervised"), Some(&Value::Boolean(true)));
        assert_eq!(
            nested.get("OrganizationName"),
            Some(&Value::String("Acme".into()))
        );
    }

    #[tokio::test]
    async fn get_cloud_configuration_returns_payload_dict() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            let mut resp = script_acknowledged();
            let mut inner = Dictionary::new();
            inner.insert("IsSupervised".into(), Value::Boolean(true));
            inner.insert("OrganizationName".into(), Value::String("Acme".into()));
            resp.insert("CloudConfiguration".into(), Value::Dictionary(inner));
            server.write_response(resp).await.unwrap();
        });
        let result = svc.get_cloud_configuration().await.unwrap();
        server.await.unwrap();
        let dict = result.expect("device should report a cloud config");
        assert_eq!(dict.get("IsSupervised"), Some(&Value::Boolean(true)));
        assert_eq!(
            dict.get("OrganizationName"),
            Some(&Value::String("Acme".into()))
        );
    }

    #[tokio::test]
    async fn set_cloud_configuration_already_present_is_detected() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            // Error response with the well-known code.
            let mut inner_err = Dictionary::new();
            inner_err.insert("ErrorCode".into(), Value::Integer(14002.into()));
            let mut resp = Dictionary::new();
            resp.insert("Status".into(), Value::String("Error".into()));
            resp.insert(
                "ErrorChain".into(),
                Value::Array(vec![Value::Dictionary(inner_err)]),
            );
            server.write_response(resp).await.unwrap();
        });
        let mut cfg = Dictionary::new();
        cfg.insert("IsSupervised".into(), Value::Boolean(true));
        let result = svc.set_cloud_configuration(cfg).await;
        server.await.unwrap();
        assert!(matches!(result, Err(MobileConfigError::AlreadyPresent)));
    }

    #[tokio::test]
    async fn store_profile_sends_post_setup_payload_bytes() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let req = server.read_request().await.unwrap();
            assert_eq!(
                req.get("RequestType").and_then(Value::as_string),
                Some("StoreProfile")
            );
            assert_eq!(
                req.get("Purpose").and_then(Value::as_string),
                Some("PostSetupInstallation")
            );
            assert_eq!(
                req.get("ProfileData").and_then(Value::as_data),
                Some(b"vendor-signed-cms".as_slice())
            );
            server.write_response(script_acknowledged()).await.unwrap();
        });

        svc.store_profile(b"vendor-signed-cms", "PostSetupInstallation")
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn install_profile_sends_payload_bytes() {
        // The production escalate() now PKCS7-signs the device's
        // challenge with the intermediate key/cert from the keybag.
        // Build a real keybag with the Phase 3 helpers and have the
        // scripted server return a known challenge so the signing
        // path runs end-to-end. The signing path today only handles
        // ECDSA P-256 (the CMS envelope is built with
        // `p256::SecretKey`); see the seed_org comment in
        // enrollment/mod.rs for the same caveat.
        let chain = crate::keychain::generate_chain(
            &std::env::temp_dir().join(format!(
                "configuratorlinux-mobcfg-test-{}",
                uuid::Uuid::new_v4()
            )),
            crate::keychain::KeychainOpts {
                org_name: "MobCfgTest".into(),
                key_type: crate::keychain::KeyType::EcdsaP256,
                ..Default::default()
            },
        )
        .expect("generate test chain");
        let keybag_dir = std::env::temp_dir().join(format!(
            "configuratorlinux-mobcfg-keybag-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&keybag_dir).unwrap();
        let keybag_path = keybag_dir.join("keybag.pem");
        crate::keybag::create(
            &chain.intermediate_key_path,
            &chain.intermediate_path,
            &keybag_path,
        )
        .expect("build keybag");
        let keybag_bytes = std::fs::read(&keybag_path).unwrap();
        let challenge: Vec<u8> = b"scripted-device-challenge".to_vec();

        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let captured: Arc<Mutex<Vec<Dictionary>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_escalate = Arc::new(Mutex::new(Vec::<Dictionary>::new()));
        let cap1 = captured.clone();
        let cap2 = captured_escalate.clone();

        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            // Escalate: device returns a Challenge we sign over.
            let req = server.read_request().await.unwrap();
            assert_eq!(
                req.get("RequestType").and_then(|v| v.as_string()),
                Some("Escalate")
            );
            assert!(
                req.get("SupervisorCertificate").is_some(),
                "Escalate must include the supervisor cert DER"
            );
            cap1.lock().unwrap().push(req);
            let mut chal_resp = script_acknowledged();
            chal_resp.insert("Challenge".into(), Value::Data(challenge.clone()));
            server.write_response(chal_resp).await.unwrap();

            // EscalateResponse: device returns Acked for our PKCS7 envelope.
            let req = server.read_request().await.unwrap();
            assert_eq!(
                req.get("RequestType").and_then(|v| v.as_string()),
                Some("EscalateResponse")
            );
            let signed_request = req
                .get("SignedRequest")
                .and_then(|v| v.as_data())
                .map(|b| b.to_vec())
                .expect("EscalateResponse must include SignedRequest");
            assert!(
                !signed_request.is_empty(),
                "SignedRequest must be a real PKCS7 envelope, not the old placeholder"
            );
            cap1.lock().unwrap().push(req);
            server.write_response(script_acknowledged()).await.unwrap();

            // ProceedWithKeybagMigration.
            let req = server.read_request().await.unwrap();
            assert_eq!(
                req.get("RequestType").and_then(|v| v.as_string()),
                Some("ProceedWithKeybagMigration")
            );
            cap2.lock().unwrap().push(req);
            server.write_response(script_acknowledged()).await.unwrap();

            // Then InstallProfileSilent.
            let req = server.read_request().await.unwrap();
            assert_eq!(
                req.get("RequestType").and_then(|v| v.as_string()),
                Some("InstallProfileSilent")
            );
            cap1.lock().unwrap().push(req);
            server.write_response(script_acknowledged()).await.unwrap();
        });

        svc.install_profile_silent(&keybag_bytes, b"<plist/>")
            .await
            .unwrap();
        server.await.unwrap();

        let cap = captured.lock().unwrap();
        // cap1 holds Escalate, EscalateResponse, InstallProfileSilent.
        // cap2 holds ProceedWithKeybagMigration (separated to assert
        // each independently).
        assert_eq!(cap.len(), 3);
        let last = &cap[2];
        assert_eq!(
            last.get("RequestType").and_then(|v| v.as_string()),
            Some("InstallProfileSilent")
        );
        assert_eq!(
            last.get("Payload").and_then(|v| v.as_data()),
            Some(&b"<plist/>".to_vec()[..])
        );
        let cap2 = captured_escalate.lock().unwrap();
        assert_eq!(cap2.len(), 1);
        assert_eq!(
            cap2[0].get("RequestType").and_then(|v| v.as_string()),
            Some("ProceedWithKeybagMigration")
        );

        // Tear down the test keybag temp dir; the chain's intermediate
        // cert lives in a different (also-temp) dir.
        let _ = std::fs::remove_dir_all(&keybag_dir);
    }

    /// Helper: build a one-shot real keybag (intermediate + private key)
    /// in a tempdir and return its bytes alongside the chain artifacts
    /// so the test can cross-reference the cert.
    ///
    /// The mobile_config escalation path signs with whatever key the
    /// chain carries — ECDSA P-256 or RSA-2048 (see
    /// `pkcs7_sign_challenge`). This default is ECDSA to keep the
    /// original test self-contained; `rsa_keybag_signs_with_sha256_rsa_and_verifies`
    /// covers the RSA branch, which is Apple Configurator's default.
    fn real_keybag() -> (Vec<u8>, crate::keychain::KeychainArtifacts) {
        real_keybag_of(crate::keychain::KeyType::EcdsaP256)
    }

    /// Same, but with the caller's key type. RSA-2048 is Apple
    /// Configurator's default and therefore the common case in the
    /// field.
    fn real_keybag_of(
        key_type: crate::keychain::KeyType,
    ) -> (Vec<u8>, crate::keychain::KeychainArtifacts) {
        let dir = tempfile::tempdir().unwrap();
        let chain = crate::keychain::generate_chain(
            dir.path(),
            crate::keychain::KeychainOpts {
                org_name: "Pkcs7Test".into(),
                key_type,
                ..Default::default()
            },
        )
        .expect("generate chain");
        let kb_path = dir.path().join("keybag.pem");
        crate::keybag::create(
            &chain.intermediate_key_path,
            &chain.intermediate_path,
            &kb_path,
        )
        .expect("build keybag");
        let bytes = std::fs::read(&kb_path).unwrap();
        // Leak the tempdir so the chain files outlive the function;
        // cleanup happens at process exit. The test only runs once
        // per `cargo test` invocation so the residue is negligible.
        let leaked: &'static tempfile::TempDir = Box::leak(Box::new(dir));
        let _ = leaked;
        (bytes, chain)
    }

    /// The helper's doc comment mentioned only ECDSA; keep the note
    /// accurate now that both key types are supported.
    ///
    /// `pkcs7_sign_challenge` picks the signer from the key itself, so
    /// the chain's key type is what decides. RSA-2048 is Apple
    /// Configurator's default, so the RSA branch is the one that matters
    /// in practice; it used to fail outright with "unknown/unsupported
    /// algorithm OID: 1.2.840.113549.1.1.1" (`rsaEncryption`).
    #[test]
    fn rsa_keybag_signs_with_sha256_rsa_and_verifies() {
        let (keybag_bytes, chain) = real_keybag_of(crate::keychain::KeyType::Rsa2048);
        let challenge: &[u8] = b"the-device-challenge-bytes-ok";

        let signed_der = pkcs7_sign_challenge(&keybag_bytes, challenge)
            .expect("RSA keybag must sign, not fail on its key algorithm");

        // The SignerInfo must declare sha256WithRSAEncryption
        // (1.2.840.113549.1.1.11), the signature type Apple's
        // PKCS7SignatureBuilder emits for an RSA key.
        use der::Decode;
        let ci = cms::content_info::ContentInfo::from_der(&signed_der).expect("ContentInfo DER");
        let sd: cms::signed_data::SignedData = ci.content.decode_as().expect("SignedData");
        let signer_info = sd.signer_infos.0.get(0).expect("at least one SignerInfo");
        assert_eq!(
            signer_info.signature_algorithm.oid.to_string(),
            "1.2.840.113549.1.1.11",
            "sha256WithRSAEncryption"
        );
        assert_eq!(
            signer_info.digest_alg.oid.to_string(),
            "2.16.840.1.101.3.4.2.1",
            "id-sha256"
        );

        // And the signature must actually verify against the challenge —
        // an OID check alone would pass for a structurally-wrong
        // signature. This is the assertion that would have caught the
        // original bug.
        let tmp = tempfile::tempdir().unwrap();
        let p7 = tmp.path().join("envelope.p7");
        std::fs::write(&p7, &signed_der).unwrap();
        let challenge_file = tmp.path().join("challenge.bin");
        std::fs::write(&challenge_file, challenge).unwrap();
        if crate::testutil::openssl_available() {
            crate::testutil::openssl_ok(&[
                "cms".as_ref(),
                "-verify".as_ref(),
                "-in".as_ref(),
                p7.as_os_str(),
                "-inform".as_ref(),
                "DER".as_ref(),
                "-content".as_ref(),
                challenge_file.as_os_str(),
                "-CAfile".as_ref(),
                chain.intermediate_path.as_os_str(),
                "-noverify".as_ref(),
            ]);
        } else {
            eprintln!("openssl not installed — signature not verified externally");
        }
    }

    #[test]
    fn pkcs7_envelope_is_valid_cms_der_and_signs_challenge() {
        // Build a real keybag from Phase 3's keychain + keybag modules.
        let (keybag_bytes, chain) = real_keybag();
        let challenge: &[u8] = b"the-device-challenge-bytes-ok";
        let signed_der = pkcs7_sign_challenge(&keybag_bytes, challenge).expect("pkcs7 sign");

        // Round-trip: parse as CMS ContentInfo, then as SignedData.
        use cms::content_info::ContentInfo;
        use der::Decode;
        let ci = ContentInfo::from_der(&signed_der).expect("decode ContentInfo");
        let inner = ci.content.to_der().unwrap();
        let sd = cms::signed_data::SignedData::from_der(&inner).expect("decode SignedData");

        // The eContent must carry the challenge bytes back out. The
        // cms crate stores eContent as an `Any` whose value bytes are
        // the raw challenge (we pass them that way to Any::new).
        let econtent = sd
            .encap_content_info
            .econtent
            .as_ref()
            .expect("econtent present");
        assert_eq!(
            econtent.value(),
            challenge,
            "challenge recovered from econtent"
        );

        // The signed attributes must declare id-data + a SHA-256 digest.
        // The signer info must use sha256WithECDSA (1.2.840.10045.4.3.2).
        let signer_info = sd.signer_infos.0.get(0).expect("at least one SignerInfo");
        assert_eq!(
            signer_info.signature_algorithm.oid.to_string(),
            "1.2.840.10045.4.3.2",
            "sha256WithECDSA"
        );
        assert_eq!(
            signer_info.digest_alg.oid.to_string(),
            "2.16.840.1.101.3.4.2.1",
            "id-sha256"
        );
        let signed_attrs = signer_info
            .signed_attrs
            .as_ref()
            .expect("signed attrs present");
        let mut found_content_type = false;
        let mut found_message_digest = false;
        for attr in signed_attrs.iter() {
            let oid_str = attr.oid.to_string();
            if oid_str == "1.2.840.113549.1.9.3" {
                found_content_type = true;
            }
            if oid_str == "1.2.840.113549.1.9.4" {
                found_message_digest = true;
            }
        }
        assert!(found_content_type, "signed attrs include ContentType");
        assert!(found_message_digest, "signed attrs include MessageDigest");

        // The signer cert in the envelope must match the intermediate.
        let bundled = sd
            .certificates
            .as_ref()
            .expect("certificates set present")
            .0
            .get(0)
            .expect("cert present");
        let bundled_cert = match bundled {
            cms::cert::CertificateChoices::Certificate(c) => c,
            other => panic!("expected Certificate variant, got {other:?}"),
        };
        use der::Encode;
        let intermediate_pem_bytes = std::fs::read(&chain.intermediate_path).unwrap();
        let intermediate_der = pem::parse(&intermediate_pem_bytes)
            .expect("parse intermediate pem")
            .into_contents();
        assert_eq!(
            bundled_cert.to_der().unwrap(),
            intermediate_der,
            "bundled cert matches intermediate"
        );

        // Sanity: openssl can verify the signature using the bundled cert.
        // We use `cms -verify -noverify` so the cert chain check is skipped
        // (we only care that the signature is cryptographically valid).
        let tmp = tempfile::tempdir().unwrap();
        let p7 = tmp.path().join("envelope.p7");
        std::fs::write(&p7, &signed_der).unwrap();
        let challenge_file = tmp.path().join("challenge.bin");
        std::fs::write(&challenge_file, challenge).unwrap();
        if crate::testutil::openssl_available() {
            // openssl succeeded — the signature is valid against the
            // challenge we signed (`openssl_ok` panics otherwise, with
            // the captured stderr naming the malformed envelope).
            crate::testutil::openssl_ok(&[
                "cms".as_ref(),
                "-verify".as_ref(),
                "-in".as_ref(),
                p7.as_os_str(),
                "-inform".as_ref(),
                "DER".as_ref(),
                "-content".as_ref(),
                challenge_file.as_os_str(),
                "-CAfile".as_ref(),
                chain.intermediate_path.as_os_str(),
                "-noverify".as_ref(),
            ]);
        } else {
            // openssl isn't installed in this env — the in-process
            // ContentInfo/SignedData parse + signer-info assertions
            // above already cover envelope well-formedness. Skip.
            eprintln!(
                "openssl not available; relying on in-process CMS decode to \
                     verify envelope structure"
            );
        }
    }

    #[tokio::test]
    async fn erase_device_swallows_disconnect() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            // Drop the server → socket closes → service reader sees EOF.
            drop(server);
        });
        svc.erase_device(true, true).await.unwrap();
        let _ = server.await;
    }

    /// The device can tear the service socket down *before* the erase
    /// request is written. Tokio reports that as a write-side BrokenPipe,
    /// which must classify as `Disconnected` too — otherwise the operator
    /// is told the reset failed while the device is erasing.
    #[tokio::test]
    async fn erase_device_swallows_a_write_side_broken_pipe() {
        let (a, b) = duplex(64 * 1024);
        // Dropping the peer before any request makes the next write fail
        // with BrokenPipe ("the connection was closed").
        drop(b);
        let svc = MobileConfigService::new(Box::new(a));
        svc.erase_device(true, true).await.unwrap();
    }

    /// The reboot request goes out as `RestartDevice` and the device
    /// tearing the socket down in response is success, not failure —
    /// same contract as `erase_device`, pinned here because the CLI/GUI
    /// both report "restart failed" on any other outcome.
    #[tokio::test]
    async fn restart_device_sends_request_and_swallows_disconnect() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let req = server.read_request().await.unwrap();
            assert_eq!(
                req.get("RequestType").and_then(|v| v.as_string()),
                Some("RestartDevice"),
                "restart must ask for RestartDevice, got {req:?}"
            );
            // Device goes down before acknowledging.
            drop(server);
        });
        svc.restart_device().await.unwrap();
        let _ = server.await;
    }

    /// A write-side BrokenPipe (device already gone) classifies the
    /// same as a read-side disconnect for restart.
    #[tokio::test]
    async fn restart_device_swallows_a_write_side_broken_pipe() {
        let (a, b) = duplex(64 * 1024);
        drop(b);
        let svc = MobileConfigService::new(Box::new(a));
        svc.restart_device().await.unwrap();
    }

    /// The mock service records restart calls so orchestrator-level
    /// tests can assert the wiring without a device.
    #[tokio::test]
    async fn mock_service_records_restart_calls() {
        let svc = MockMobileConfigService::new();
        svc.restart_device().await.unwrap();
        assert_eq!(svc.restart_calls(), 1);
    }

    #[tokio::test]
    async fn unrecognized_error_maps_to_protocol() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            let mut resp = Dictionary::new();
            resp.insert("Status".into(), Value::String("SomeOtherFailure".into()));
            server.write_response(resp).await.unwrap();
        });
        let mut cfg = Dictionary::new();
        cfg.insert("X".into(), Value::Boolean(true));
        let res = svc.set_cloud_configuration(cfg).await;
        server.await.unwrap();
        assert!(matches!(res, Err(MobileConfigError::Protocol(_))));
    }

    #[tokio::test]
    async fn a_network_error_chain_is_classified_as_needs_connectivity() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            let entry = Dictionary::from_iter([
                (
                    String::from("ErrorCode"),
                    Value::Integer(plist::Integer::from(-1009)),
                ),
                (
                    String::from("ErrorDomain"),
                    Value::String("NSURLErrorDomain".into()),
                ),
            ]);
            let resp = Dictionary::from_iter([
                (String::from("Status"), Value::String("Error".into())),
                (
                    String::from("ErrorChain"),
                    Value::Array(vec![Value::Dictionary(entry)]),
                ),
            ]);
            server.write_response(resp).await.unwrap();
        });
        let res = svc.set_cloud_configuration(Dictionary::new()).await;
        server.await.unwrap();
        assert!(matches!(res, Err(MobileConfigError::NeedsConnectivity(_))));
    }

    #[tokio::test]
    async fn an_mdm_domain_error_is_deferred_to_setup_assistant() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            let entry = Dictionary::from_iter([
                (
                    String::from("ErrorCode"),
                    Value::Integer(plist::Integer::from(12021)),
                ),
                (
                    String::from("ErrorDomain"),
                    Value::String("MDMErrorDomain".into()),
                ),
            ]);
            let resp = Dictionary::from_iter([
                (String::from("Status"), Value::String("Error".into())),
                (
                    String::from("ErrorChain"),
                    Value::Array(vec![Value::Dictionary(entry)]),
                ),
            ]);
            server.write_response(resp).await.unwrap();
        });
        let res = svc.set_cloud_configuration(Dictionary::new()).await;
        server.await.unwrap();
        assert!(matches!(
            res,
            Err(MobileConfigError::NeedsSetupAssistant(_))
        ));
    }

    #[tokio::test]
    async fn a_response_without_status_is_not_acknowledged() {
        let (a, b) = duplex(64 * 1024);
        let svc = MobileConfigService::new(Box::new(a));
        let server = tokio::spawn(async move {
            let mut server = ServerHarness::new(Box::new(b));
            let _req = server.read_request().await.unwrap();
            server.write_response(Dictionary::new()).await.unwrap();
        });
        let res = svc.set_cloud_configuration(Dictionary::new()).await;
        server.await.unwrap();
        assert!(matches!(res, Err(MobileConfigError::Protocol(_))));
    }

    #[tokio::test]
    async fn extract_cert_der_pulls_der_from_keybag() {
        let keybag = b"-----BEGIN PRIVATE KEY-----\nfoo\n-----END PRIVATE KEY-----\n\
                       -----BEGIN CERTIFICATE-----\nYmFy\n-----END CERTIFICATE-----\n";
        let der = extract_cert_der(keybag).unwrap();
        // base64("bar") = "YmFy" -> "bar"
        assert_eq!(der, b"bar");
    }

    /// Helper: read one request, write one response.
    struct ServerHarness {
        stream: Box<dyn AsyncReadWrite + Send + Unpin>,
        // Backing buffer used by duplex(); default is 8 pages = 64KB.
    }

    impl ServerHarness {
        fn new(stream: Box<dyn AsyncReadWrite + Send + Unpin>) -> Self {
            Self { stream }
        }
        async fn read_request(&mut self) -> Result<Dictionary, MobileConfigError> {
            // Mirror the real wire format: 4-byte BE length, then that many
            // bytes of plist body. Reading to a parseable plist instead
            // would block forever now that the client sends a prefix.
            let mut len_buf = [0u8; 4];
            self.stream.read_exact(&mut len_buf).await?;
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            self.stream.read_exact(&mut buf).await?;
            plist::from_bytes::<Value>(&buf)
                .map_err(|e| MobileConfigError::Plist(e.to_string()))?
                .into_dictionary()
                .ok_or_else(|| MobileConfigError::Plist("not a dict".into()))
        }
        async fn write_response(&mut self, resp: Dictionary) -> Result<(), MobileConfigError> {
            let mut body = Vec::<u8>::new();
            plist::to_writer_xml(&mut body, &Value::Dictionary(resp))?;
            let mut framed = (body.len() as u32).to_be_bytes().to_vec();
            framed.extend_from_slice(&body);
            self.stream.write_all(&framed).await?;
            self.stream.flush().await?;
            Ok(())
        }
    }
}

/// Mock used by integration tests (Layer 3). Records every call +
/// returns scripted responses. Lives outside the test module so the
/// `MockLockdown::fresh_service` helper (and Phase 4+ integration
/// tests in other crates) can construct it freely.
#[cfg(test)]
#[derive(Default, Clone)]
pub struct MockMobileConfigService {
    inner: Arc<Mutex<MockInner>>,
    /// When set, `script` reads/writes go through this shared script
    /// instead of the per-service one (one scripted device across
    /// the fresh services `start_service` hands out).
    shared_script: Option<Arc<Mutex<MockScript>>>,
}

#[cfg(test)]
#[derive(Default)]
struct MockInner {
    get_cloud_calls: usize,
    set_cloud_calls: usize,
    escalate_calls: usize,
    install_calls: usize,
    install_silent_calls: usize,
    store_calls: usize,
    stored_profiles: Vec<(Vec<u8>, String)>,
    erase_calls: usize,
    restart_calls: usize,
    set_cloud_payload: Option<Dictionary>,
    script: MockScript,
}

/// Scriptable behavior for the mock. Default = every operation
/// succeeds; tests can flip flags before invoking the orchestrator.
#[cfg(test)]
#[derive(Default, Clone)]
pub struct MockScript {
    /// If `Some`, returned by `get_cloud_configuration`. `None` =
    /// the device has no cloud config yet.
    pub get_cloud_response: Option<Dictionary>,
    /// If `true`, `get_cloud_configuration` returns a transport error.
    pub get_cloud_fail: bool,
    /// If `true`, `set_cloud_configuration` returns
    /// [`MobileConfigError::AlreadyPresent`].
    pub set_cloud_already_present: bool,
    /// If `true`, the first `set_cloud_configuration` applies the config
    /// and then answers [`MobileConfigError::Disconnected`] — the device
    /// rebooted to apply supervision before acknowledging. The stored
    /// cloud config is visible through `get_cloud_configuration`, and
    /// later writes behave normally.
    pub set_cloud_disconnect: bool,
    /// If `true`, `set_cloud_configuration` answers with a device
    /// rejection ([`MobileConfigError::Protocol`]) instead. That is not a
    /// teardown and must not be treated as an applied configuration.
    pub set_cloud_protocol_error: bool,
    /// If `true`, `escalate` returns an error.
    pub escalate_fail: bool,
    /// If `true`, `install_profile[_silent]` returns an error.
    pub install_fail: bool,
    /// If `true`, `install_profile[_silent]` returns a structured
    /// network/SCEP connectivity error eligible for post-setup staging.
    pub install_needs_connectivity: bool,
    /// If `true`, `store_profile` returns an error.
    pub store_fail: bool,
}

#[cfg(test)]
impl MockMobileConfigService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wire scripted responses via a builder-style closure.
    pub fn with_script(self, f: impl FnOnce(&mut MockScript)) -> Self {
        f(&mut self.inner.lock().unwrap().script);
        self
    }

    /// Share one script with every service built from it (the
    /// enrollment verify poll reads `get_cloud_response` from a
    /// fresh service per `start_service`).
    pub fn with_shared_script(mut self, script: Arc<Mutex<MockScript>>) -> Self {
        self.shared_script = Some(script);
        self
    }

    /// A snapshot of the effective script (shared when wired, else
    /// this service's own). The trait impls read through a snapshot
    /// so the two mutexes are never held at once.
    fn script_snapshot(&self) -> MockScript {
        match &self.shared_script {
            Some(shared) => shared.lock().unwrap().clone(),
            None => self.inner.lock().unwrap().script.clone(),
        }
    }

    /// Run `f` under the effective script's lock. Used where the
    /// impl must mutate the script (the set-cloud write paths).
    fn with_script_mut<R>(&self, f: impl FnOnce(&mut MockScript) -> R) -> R {
        match &self.shared_script {
            Some(shared) => f(&mut shared.lock().unwrap()),
            None => f(&mut self.inner.lock().unwrap().script),
        }
    }

    /// Number of times `set_cloud_configuration` was called.
    pub fn set_cloud_calls(&self) -> usize {
        self.inner.lock().unwrap().set_cloud_calls
    }

    pub fn store_calls(&self) -> usize {
        self.inner.lock().unwrap().store_calls
    }

    /// Number of times `install_profile_silent` was called.
    pub fn install_silent_calls(&self) -> usize {
        self.inner.lock().unwrap().install_silent_calls
    }

    /// Number of times `restart_device` was called.
    pub fn restart_calls(&self) -> usize {
        self.inner.lock().unwrap().restart_calls
    }

    pub fn stored_profiles(&self) -> Vec<(Vec<u8>, String)> {
        self.inner.lock().unwrap().stored_profiles.clone()
    }
}

#[async_trait]
#[cfg(test)]
impl MobileConfigServiceLike for MockMobileConfigService {
    async fn get_cloud_configuration(&self) -> Result<Option<Dictionary>, MobileConfigError> {
        self.inner.lock().unwrap().get_cloud_calls += 1;
        let script = self.script_snapshot();
        if script.get_cloud_fail {
            return Err(MobileConfigError::Disconnected);
        }
        Ok(script.get_cloud_response.clone())
    }
    async fn set_cloud_configuration(&self, cfg: Dictionary) -> Result<(), MobileConfigError> {
        {
            let mut g = self.inner.lock().unwrap();
            g.set_cloud_calls += 1;
            g.set_cloud_payload = Some(cfg.clone());
        }
        self.with_script_mut(|script| {
            if script.set_cloud_disconnect {
                // The device accepts the write and starts applying supervision,
                // then the service socket dies before the acknowledgement.
                script.set_cloud_disconnect = false;
                script.get_cloud_response = Some(cfg.clone());
                Err(MobileConfigError::Disconnected)
            } else if script.set_cloud_protocol_error {
                // The device rejects the write outright; nothing was applied.
                Err(MobileConfigError::Protocol(
                    "service returned Status=Error (mock)".into(),
                ))
            } else if script.set_cloud_already_present {
                Err(MobileConfigError::AlreadyPresent)
            } else {
                // Mirror the device: an acknowledged cloud config is what
                // GetCloudConfiguration reports back, including supervision.
                // A test that seeded `get_cloud_response` keeps its seed —
                // otherwise a verify-failure script would be overwritten
                // by the push it is meant to outlive.
                if script.get_cloud_response.is_none() {
                    script.get_cloud_response = Some(cfg.clone());
                }
                Ok(())
            }
        })
    }
    async fn escalate(&self, _keybag_bytes: &[u8]) -> Result<(), MobileConfigError> {
        self.inner.lock().unwrap().escalate_calls += 1;
        if self.script_snapshot().escalate_fail {
            Err(MobileConfigError::EscalationFailed("mock".into()))
        } else {
            Ok(())
        }
    }
    async fn install_profile(&self, _payload: &[u8]) -> Result<(), MobileConfigError> {
        self.inner.lock().unwrap().install_calls += 1;
        if self.script_snapshot().install_needs_connectivity {
            Err(MobileConfigError::NeedsConnectivity("mock offline".into()))
        } else if self.script_snapshot().install_fail {
            Err(MobileConfigError::ProfileError("mock".into()))
        } else {
            Ok(())
        }
    }
    async fn install_profile_silent(
        &self,
        _keybag_bytes: &[u8],
        _payload: &[u8],
    ) -> Result<(), MobileConfigError> {
        self.inner.lock().unwrap().install_silent_calls += 1;
        if self.script_snapshot().install_needs_connectivity {
            Err(MobileConfigError::NeedsConnectivity("mock offline".into()))
        } else if self.script_snapshot().install_fail {
            Err(MobileConfigError::ProfileError("mock".into()))
        } else {
            Ok(())
        }
    }
    async fn store_profile(&self, payload: &[u8], purpose: &str) -> Result<(), MobileConfigError> {
        self.inner.lock().unwrap().store_calls += 1;
        if self.script_snapshot().store_fail {
            return Err(MobileConfigError::ProfileError("mock store".into()));
        }
        self.inner
            .lock()
            .unwrap()
            .stored_profiles
            .push((payload.to_vec(), purpose.to_string()));
        Ok(())
    }
    async fn erase_device(
        &self,
        _preserve_data_plan: bool,
        _disallow_proximity_setup: bool,
    ) -> Result<(), MobileConfigError> {
        self.inner.lock().unwrap().erase_calls += 1;
        Ok(())
    }
    async fn restart_device(&self) -> Result<(), MobileConfigError> {
        self.inner.lock().unwrap().restart_calls += 1;
        Ok(())
    }
}
