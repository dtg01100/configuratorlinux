//! Native pairing — the lockdown `Pair` handshake, in-process.
//!
//! Pairing is a four-step conversation with the device's `lockdownd`:
//! the host generates a key pair and a certificate chain, sends them in
//! a `Pair` request, the device shows "Trust This Computer?", and — if
//! the user taps Trust — replies with the escrow bag that completes the
//! pairing record.
//!
//! An earlier revision shelled out to the upstream `idevicepair` CLI
//! (libimobiledevice) for this; the `idevice` crate replaced it. That
//! dependency is gone: pairing no longer requires libimobiledevice to
//! be installed, which mattered most on Windows, where `idevicepair`
//! never shipped with anything the user had.
//!
//! ## Why the flow is spelled out here
//!
//! `idevice` 0.1.65/0.1.68 build a pair record Apple no longer accepts:
//! the host certificate they send *is* the root certificate
//! (`RootCertificate` and `HostCertificate` carry the same bytes) and
//! every certificate in the chain is marked `CA:TRUE`. A modern device
//! rejects that with `InvalidPairRecord` before it ever shows the trust
//! prompt, so pairing could not complete at all. The certificates are
//! built correctly by [`super::pairing_certs`]; what is left is the
//! plist exchange, which is small enough to own — the same approach
//! this codebase already takes for `MobileConfigService`
//! (`src/device/mobile_config.rs`).
//!
//! ## Wire format
//!
//! Every message is a length-prefixed plist: a 4-byte big-endian
//! length, then the plist body. We send XML (what libimobiledevice
//! sends) and accept whatever comes back — lockdownd answers in binary
//! plists.
//!
//! ```text
//! -> {"Label":"configuratorlinux","Request":"GetValue","Key":"DevicePublicKey"}
//! <- {"Key":"DevicePublicKey","Value":<PEM bytes>}
//! -> {"Label":…,"Request":"Pair","HostName":…,"PairRecord":{…},"ProtocolVersion":"2",
//!     "PairingOptions":{"ExtendedPairingErrors":true}}
//! <- {"Request":"Pair","Error":"PairingDialogResponsePending"}   -- dialog up
//! <- {"Request":"Pair","EscrowBag":<data>}                        -- trusted
//! ```
//!
//! The pairing record is handed to usbmuxd, which owns the on-disk
//! store — the same place libimobiledevice's `idevicepair` writes it,
//! so records stay interchangeable between the two tools.
//!
//! ## Key generation cost
//!
//! Two RSA-2048 key pairs are generated per pairing. `pairing_certs`
//! uses `rcgen`'s aws-lc-rs backend rather than the `rsa` crate's own
//! keygen, which takes tens of seconds in a debug build — long enough
//! to look like a hang, and it happens before the trust prompt can
//! appear, so it counts against [`TRUST_TIMEOUT`].

use std::time::Duration;

use idevice::usbmuxd::UsbmuxdAddr;
use plist::{Dictionary, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::device::idevice_trait::DeviceError;
use crate::device::pairing_certs::{self, PairingChain};

/// usbmuxd connection tag. usbmuxd uses it to multiplex clients on
/// one socket; any value works as long as we're consistent inside a
/// single connection.
const USBMUXD_TAG: u32 = 1;

/// lockdownd's port. usbmuxd connects us by device id + port.
const LOCKDOWND_PORT: u16 = 62078;

/// Label the device sees for this client. Cosmetic, but it is what
/// shows up in the device's logs.
const LABEL: &str = "configuratorlinux";

/// Upper bound on one plist frame. A pair record with two RSA keys is
/// ~10 KB; anything near this is a protocol error, not a big message.
const MAX_PLIST_BYTES: usize = 4 * 1024 * 1024;

/// How long we wait for the user to answer the trust prompt before
/// giving up. The device shows the dialog immediately; the user may
/// need to unlock the device first, so this is generous.
pub const TRUST_TIMEOUT: Duration = Duration::from_secs(120);

/// The device's answer while the trust dialog is up and unanswered.
const ERR_DIALOG_PENDING: &str = "PairingDialogResponsePending";
/// The operator tapped "Don't Trust".
const ERR_USER_DENIED: &str = "UserDeniedPairing";
/// The device needs an unlock (or a passcode) before it can pair.
const ERR_PASSWORD_PROTECTED: &str = "PasswordProtected";

/// A live connection to lockdownd that has not started a session.
///
/// Session-less is deliberate: an unpaired device has no session to
/// start, and the `Pair` request is what produces one.
type Socket = Box<dyn idevice::ReadWrite>;

/// Pair the host with `udid`.
///
/// Blocks until the user answers the device's "Trust This Computer?"
/// prompt. On success the pairing record is persisted through
/// usbmuxd, and the device is usable for lockdown sessions.
///
/// Errors are mapped to [`DeviceError`]: the interesting ones are
/// `PairingRejected` (the user said no), `PairingTimeout` (nobody
/// answered), `Lockdown` (the device is locked) and `DeviceNotFound`
/// (no such UDID is attached).
pub async fn pair_device(udid: &str) -> Result<(), DeviceError> {
    pair_device_with_timeout(udid, TRUST_TIMEOUT).await
}

/// [`pair_device`], with a caller-chosen deadline for the trust
/// prompt.
pub async fn pair_device_with_timeout(udid: &str, timeout: Duration) -> Result<(), DeviceError> {
    pair_device_on(udid, usbmuxd_addr(), timeout).await
}

/// [`pair_device`], against an explicit usbmuxd address. Split out so
/// tests can point it at a dead socket.
async fn pair_device_on(
    udid: &str,
    addr: UsbmuxdAddr,
    timeout: Duration,
) -> Result<(), DeviceError> {
    let deadline = tokio::time::Instant::now() + timeout;
    // The deadline has to bound the *whole* conversation, not just the trust
    // prompt. `ask_until_answered` only checks it after a reply arrives, so a
    // peer that accepts the connection and then says nothing — a wedged
    // usbmuxd, a half-open connection to a device that has gone away — left
    // `--timeout` bounding nothing and `device pair` hanging indefinitely.
    // Wrapping the body also bounds certificate generation, which is the slow
    // part in a debug build; `--timeout 300` is the documented answer to that
    // (see the `PairingTimeout` note in `device::run_cli`).
    match tokio::time::timeout_at(deadline, pair_device_body(udid, addr, deadline)).await {
        Ok(result) => result,
        // Nothing to distinguish: the operator's next action is the same
        // whether the frame or the dialog took too long — raise the timeout,
        // or fix the peer.
        Err(_elapsed) => Err(DeviceError::PairingTimeout),
    }
}

/// The pairing conversation itself, run under the deadline established by
/// [`pair_device_on`].
async fn pair_device_body(
    udid: &str,
    addr: UsbmuxdAddr,
    deadline: tokio::time::Instant,
) -> Result<(), DeviceError> {
    // A failure to reach usbmuxd at all is a different problem from a
    // failure mid-conversation with the device, so it gets its own
    // error rather than going through the general mapping.
    let mut conn = addr
        .connect(USBMUXD_TAG)
        .await
        .map_err(map_idevice_error_daemon)?;

    let device_id = select_device_id(
        conn.get_devices()
            .await
            .map_err(|e| map_idevice_error(e, udid))?
            .iter()
            .map(|d| (d.udid.as_str(), d.device_id)),
        udid,
    )
    .ok_or_else(|| DeviceError::DeviceNotFound(udid.to_string()))?;

    // The BUID identifies this host to the device. usbmuxd owns the
    // real one; if the daemon won't tell us, a random UUID serves the
    // same purpose (the device only echoes it into the pair record).
    let system_buid = conn
        .get_buid()
        .await
        .unwrap_or_else(|_| uuid::Uuid::new_v4().to_string());

    // `connect_to_device` consumes the usbmuxd connection, so the pair
    // record is saved over a second one further down.
    let handle = conn
        .connect_to_device(device_id, LOCKDOWND_PORT, LABEL)
        .await
        .map_err(|e| map_idevice_error(e, udid))?;
    let mut socket = handle
        .get_socket()
        .ok_or_else(|| DeviceError::Lockdown("lockdown connection closed early".into()))?;

    // The device's public key goes into its own certificate; the WiFi
    // MAC goes into the record verbatim.
    let device_public_key = get_value(&mut socket, "DevicePublicKey").await?;
    let wifi_mac = get_value(&mut socket, "WiFiAddress").await?;
    let device_public_key = device_public_key
        .as_data()
        .ok_or_else(|| DeviceError::Lockdown("DevicePublicKey was not data".into()))?
        .to_vec();
    let wifi_mac = wifi_mac
        .as_string()
        .ok_or_else(|| DeviceError::Lockdown("WiFiAddress was not a string".into()))?
        .to_string();

    // CPU-bound: two keys and three certificates, on a blocking thread.
    let chain = tokio::task::spawn_blocking(move || pairing_certs::build(&device_public_key))
        .await
        .map_err(|e| DeviceError::Lockdown(format!("certificate task failed: {e}")))?
        .map_err(|e| DeviceError::Lockdown(e.to_string()))?;

    // Uppercase, deliberately. iOS 18 validates the pair record's
    // `HostID` as a canonical UUID *string* and answers a lowercase one
    // with `InvalidPairRecord` before it shows the trust prompt —
    // verified against an iPad7,11 on 18.3.2, where the same record
    // differing only in case pairs successfully.
    let host_id = uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let request = pair_request(&chain, &host_id, &system_buid, &wifi_mac, &host_name());

    let escrow = ask_until_answered(&mut socket, &request, deadline).await?;

    // The host private key belongs in the record only once the device
    // has accepted it — a rejected record must not be persisted.
    let mut record = chain_record(&chain, &host_id, &system_buid, &wifi_mac);
    record.insert(
        "HostPrivateKey".into(),
        Value::Data(chain.host_key_pem.clone()),
    );
    record.insert("EscrowBag".into(), Value::Data(escrow));

    let mut bytes = Vec::new();
    Value::Dictionary(record)
        .to_writer_binary(&mut bytes)
        .map_err(|e| DeviceError::Lockdown(format!("pair record encode: {e}")))?;

    // Fresh connection: the first one was consumed by
    // `connect_to_device` and its socket belongs to lockdownd now.
    let mut saver = addr
        .connect(USBMUXD_TAG)
        .await
        .map_err(map_idevice_error_daemon)?;
    saver
        .save_pair_record(udid, bytes)
        .await
        .map_err(|e| map_idevice_error(e, udid))?;

    Ok(())
}

/// The `Pair` request body. Rebuilt per attempt so a retry after
/// `PairingDialogResponsePending` carries the identical record.
fn pair_request(
    chain: &PairingChain,
    host_id: &str,
    system_buid: &str,
    wifi_mac: &str,
    host_name: &str,
) -> Value {
    let mut options = Dictionary::new();
    options.insert("ExtendedPairingErrors".into(), Value::Boolean(true));

    let mut req = Dictionary::new();
    req.insert("Label".into(), Value::String(LABEL.to_string()));
    req.insert("Request".into(), Value::String("Pair".to_string()));
    req.insert("HostName".into(), Value::String(host_name.to_string()));
    req.insert(
        "PairRecord".into(),
        Value::Dictionary(chain_record(chain, host_id, system_buid, wifi_mac)),
    );
    req.insert("ProtocolVersion".into(), Value::String("2".to_string()));
    req.insert("PairingOptions".into(), Value::Dictionary(options));
    Value::Dictionary(req)
}

/// The record that goes over the wire — everything except the host
/// private key, which the device has not earned yet.
///
/// Bundled in one function so the request and the persisted record
/// cannot drift apart.
fn chain_record(
    chain: &PairingChain,
    host_id: &str,
    system_buid: &str,
    wifi_mac: &str,
) -> Dictionary {
    let mut record = Dictionary::new();
    record.insert(
        "DeviceCertificate".into(),
        Value::Data(chain.device_cert_pem.clone()),
    );
    record.insert(
        "HostCertificate".into(),
        Value::Data(chain.host_cert_pem.clone()),
    );
    record.insert(
        "RootCertificate".into(),
        Value::Data(chain.root_cert_pem.clone()),
    );
    record.insert(
        "RootPrivateKey".into(),
        Value::Data(chain.root_key_pem.clone()),
    );
    record.insert("HostID".into(), Value::String(host_id.to_string()));
    record.insert("SystemBUID".into(), Value::String(system_buid.to_string()));
    record.insert("WiFiMACAddress".into(), Value::String(wifi_mac.to_string()));
    record
}

/// Send `Pair` until the device answers it.
///
/// While the trust dialog is up the device replies
/// `PairingDialogResponsePending`; libimobiledevice re-sends the same
/// request every second, and so do we, until the deadline.
async fn ask_until_answered(
    socket: &mut Socket,
    request: &Value,
    deadline: tokio::time::Instant,
) -> Result<Vec<u8>, DeviceError> {
    loop {
        send_plist(socket, request).await?;
        let response = read_plist(socket).await?;

        if let Some(err) = response.get("Error").and_then(|v| v.as_string()) {
            match err {
                ERR_DIALOG_PENDING => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(DeviceError::PairingTimeout);
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                ERR_USER_DENIED => return Err(DeviceError::PairingRejected),
                ERR_PASSWORD_PROTECTED => {
                    return Err(DeviceError::Lockdown(
                        "the device wants a passcode before it can pair — unlock it and retry"
                            .into(),
                    ))
                }
                other => {
                    return Err(DeviceError::Lockdown(format!(
                        "the device rejected the pairing request ({other})"
                    )))
                }
            }
        }

        if let Some(bag) = response.get("EscrowBag").and_then(|v| v.as_data()) {
            return Ok(bag.to_vec());
        }

        return Err(DeviceError::Lockdown(
            "the device answered Pair without an escrow bag".into(),
        ));
    }
}

/// `GetValue` for one key, returning its `Value` member.
async fn get_value(socket: &mut Socket, key: &str) -> Result<Value, DeviceError> {
    let mut req = Dictionary::new();
    req.insert("Label".into(), Value::String(LABEL.to_string()));
    req.insert("Request".into(), Value::String("GetValue".to_string()));
    req.insert("Key".into(), Value::String(key.to_string()));
    send_plist(socket, &Value::Dictionary(req)).await?;
    let response = read_plist(socket).await?;
    response
        .get("Value")
        .cloned()
        .ok_or_else(|| DeviceError::Lockdown(format!("lockdown returned no value for {key}")))
}

/// Keys whose values must never appear in a log line.
///
/// The `Pair` request carries the supervision root **private key**
/// (`PairRecord.RootPrivateKey`); the device's reply carries the escrow
/// bag; the persisted record also carries the host key. `RUST_LOG=debug`
/// is what an operator reaches for when pairing fails, and the log is the
/// kind of file that gets pasted into a support ticket.
const SECRET_PLIST_KEYS: &[&str] = &[
    "PairRecord",
    "RootPrivateKey",
    "HostPrivateKey",
    "EscrowBag",
];

/// What a redacted entry is replaced with. Plain ASCII: the plist XML
/// writer escapes `<`/`>` into entities, so a marker wrapped in angle
/// brackets would not read back as written.
const REDACTED: &str = "[redacted]";

/// Render a plist for the debug log with secret-bearing entries — and
/// everything nested inside them — replaced by [`REDACTED`].
///
/// Redacting by key name rather than by value shape keeps this honest
/// when the record grows: a new key next to `RootPrivateKey` inside
/// `PairRecord` is redacted too, because the whole sub-dictionary is.
fn redacted_plist_for_log(value: &Value) -> String {
    let mut copy = value.clone();
    redact_value(&mut copy);
    let mut body = Vec::new();
    if copy.to_writer_xml(&mut body).is_err() {
        return "<unrenderable plist>".to_string();
    }
    String::from_utf8_lossy(&body).into_owned()
}

fn redact_value(value: &mut Value) {
    match value {
        Value::Dictionary(dict) => {
            for (key, child) in dict.iter_mut() {
                if SECRET_PLIST_KEYS.contains(&key.as_str()) {
                    *child = Value::String(REDACTED.to_string());
                } else {
                    redact_value(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_value(item);
            }
        }
        _ => {}
    }
}

/// Frame + send one plist. XML on the way out, which is what
/// libimobiledevice sends to lockdownd.
async fn send_plist(socket: &mut Socket, value: &Value) -> Result<(), DeviceError> {
    let mut body = Vec::new();
    value
        .to_writer_xml(&mut body)
        .map_err(|e| DeviceError::Lockdown(format!("plist encode: {e}")))?;
    let len = u32::try_from(body.len())
        .map_err(|_| DeviceError::Lockdown("plist too large to frame".into()))?;
    // Log the redacted shape, never the bytes: the outbound `Pair`
    // request embeds the supervision root private key.
    tracing::debug!(
        target: "pairing",
        len,
        body = %redacted_plist_for_log(value),
        "sending lockdown plist"
    );
    socket
        .write_all(&len.to_be_bytes())
        .await
        .map_err(pairing_transport_error)?;
    socket
        .write_all(&body)
        .await
        .map_err(pairing_transport_error)?;
    socket.flush().await.map_err(pairing_transport_error)?;
    Ok(())
}

/// A socket failure mid-conversation is a pairing/device failure (exit 3),
/// not a generic host I/O error (exit 1).
fn pairing_transport_error(e: std::io::Error) -> DeviceError {
    DeviceError::Lockdown(format!("pairing transport failed: {e}"))
}

/// Read one length-prefixed plist. lockdownd answers in binary plists,
/// so the body is parsed by content rather than by assumption.
async fn read_plist(socket: &mut Socket) -> Result<Dictionary, DeviceError> {
    let mut len_buf = [0u8; 4];
    socket
        .read_exact(&mut len_buf)
        .await
        .map_err(pairing_transport_error)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_PLIST_BYTES {
        return Err(DeviceError::Lockdown(format!(
            "implausible lockdown frame length {len}"
        )));
    }
    let mut body = vec![0u8; len];
    socket
        .read_exact(&mut body)
        .await
        .map_err(pairing_transport_error)?;
    let value: Value = plist::from_bytes(&body)
        .map_err(|e| DeviceError::Lockdown(format!("plist decode: {e}")))?;
    // The reply carries the escrow bag; log the redacted value, after a
    // successful parse so the log line describes something real.
    tracing::debug!(
        target: "pairing",
        len,
        body = %redacted_plist_for_log(&value),
        "received lockdown plist"
    );
    value
        .into_dictionary()
        .ok_or_else(|| DeviceError::Lockdown("lockdown response was not a dictionary".into()))
}

/// Find the usbmuxd device id for `udid`.
fn select_device_id<'a>(
    devices: impl IntoIterator<Item = (&'a str, u32)>,
    udid: &str,
) -> Option<u32> {
    devices
        .into_iter()
        .find(|(candidate, _)| *candidate == udid)
        .map(|(_, id)| id)
}

/// The host name we present to the device. Purely informational —
/// the device shows it in its trust prompt.
fn host_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
        })
        .unwrap_or_else(|| "configuratorlinux".to_string())
}

/// The usbmuxd address to talk to: `$USBMUXD_SOCKET_ADDRESS` when set,
/// otherwise the system default socket.
fn usbmuxd_addr() -> UsbmuxdAddr {
    // `Default` is the platform default: the Unix socket on Unix, and
    // localhost:27015 on Windows. The old fallback named `UnixSocket`
    // directly, which does not exist in the enum on Windows.
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

/// Map an `idevice` error onto our device-error taxonomy. The
/// pairing-specific variants are the ones worth distinguishing —
/// the operator needs to know whether the user said no, the device
/// was locked, or the prompt never got answered.
fn map_idevice_error(e: idevice::IdeviceError, udid: &str) -> DeviceError {
    use idevice::IdeviceError as E;
    match e {
        E::UserDeniedPairing => DeviceError::PairingRejected,
        E::PasswordProtected | E::DeviceLocked => {
            DeviceError::Lockdown("the device is locked — unlock it and retry".into())
        }
        E::DeviceNotFound | E::NotFound => DeviceError::DeviceNotFound(udid.to_string()),
        // The daemon answered, so it is running; `ConnectionRefused` means
        // the device refused us, which is a device state, not a host one.
        E::Usbmuxd(idevice::usbmuxd::errors::UsbmuxdError::ConnectionRefused) => {
            DeviceError::SessionRefused("usbmuxd reported the device refused the connection".into())
        }
        E::Usbmuxd(other) => DeviceError::Lockdown(format!("usbmuxd: {other}")),
        other => DeviceError::Lockdown(other.to_string()),
    }
}

/// Classify a failure to reach usbmuxd from the pairing path.
///
/// Same distinction as `idevice_impl::map_daemon_error`, kept local because
/// `target/debug`-only code paths should not pull the impl module into a
/// test binary for one match arm: EACCES is a permission problem on the
/// daemon's socket, everything else is "the daemon is not there".
fn map_idevice_error_daemon(e: idevice::IdeviceError) -> DeviceError {
    use idevice::IdeviceError as E;
    match e {
        E::Socket(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            DeviceError::PermissionDenied(err.to_string())
        }
        E::Usbmuxd(msg) => DeviceError::UsbmuxdUnavailable(msg.to_string()),
        other => DeviceError::UsbmuxdUnavailable(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs1::EncodeRsaPublicKey;
    use rsa::pkcs8::LineEnding;
    use rsa::{RsaPrivateKey, RsaPublicKey};

    #[tokio::test]
    async fn a_dropped_pairing_socket_is_a_device_error_not_generic_io() {
        let (socket, peer) = tokio::io::duplex(64);
        drop(peer);
        let mut socket: Socket = Box::new(socket);
        let err = read_plist(&mut socket).await.unwrap_err();
        assert!(
            matches!(err, DeviceError::Lockdown(_)),
            "a closed pairing socket must classify as a device error, got {err:?}"
        );

        let (socket, peer) = tokio::io::duplex(64);
        drop(peer);
        let mut socket: Socket = Box::new(socket);
        let err = send_plist(&mut socket, &Value::String("x".into()))
            .await
            .unwrap_err();
        assert!(
            matches!(err, DeviceError::Lockdown(_)),
            "a failed pairing write must classify as a device error, got {err:?}"
        );
    }

    #[test]
    fn select_device_id_matches_the_udid() {
        let devices = [("00008110-001234ABCD", 1u32), ("00008120-001234EF12", 7u32)];
        assert_eq!(select_device_id(devices, "00008120-001234EF12"), Some(7));
    }

    #[test]
    fn select_device_id_returns_none_for_an_unknown_udid() {
        let devices = [("00008110-001234ABCD", 1u32)];
        assert_eq!(select_device_id(devices, "nope"), None);
    }

    #[test]
    fn host_name_is_never_empty() {
        assert!(!host_name().is_empty());
    }

    /// The Pair request carries the supervision root private key inside
    /// `PairRecord`. Logging it put that key in the operator's log file,
    /// which is exactly the file that gets pasted into a ticket.
    #[test]
    fn the_pair_request_log_line_carries_no_key_material() {
        let chain = pairing_certs::build(&test_device_key_pem()).unwrap();
        let req = pair_request(
            &chain,
            "44444444-5555-4666-8777-888888888888",
            "BUID",
            "aa:bb:cc",
            "host",
        );

        let logged = redacted_plist_for_log(&req);

        // No private-key PEM marker, and none of the key bytes.
        assert!(
            !logged.contains("PRIVATE"),
            "a log line must never carry key material: {logged}"
        );
        let root_key_text = String::from_utf8_lossy(&chain.root_key_pem).into_owned();
        let key_body = root_key_text
            .lines()
            .find(|l| !l.starts_with("-----"))
            .unwrap_or("")
            .to_string();
        assert!(
            key_body.is_empty() || !logged.contains(key_body.as_str()),
            "the root key body must not appear in the log line"
        );
        // What the operator needs for debugging is still there.
        assert!(
            logged.contains("Pair"),
            "request type must survive: {logged}"
        );
        assert!(logged.contains("ProtocolVersion"));
        assert!(logged.contains(REDACTED));
    }

    #[test]
    fn redaction_reaches_into_nested_dictionaries_and_arrays() {
        let mut inner = Dictionary::new();
        inner.insert(
            "RootPrivateKey".into(),
            Value::Data(b"-----BEGIN PRIVATE KEY-----secret".to_vec()),
        );
        inner.insert("HostID".into(), Value::String("AB".into()));
        let mut outer = Dictionary::new();
        outer.insert("PairRecord".into(), Value::Dictionary(inner));
        outer.insert("EscrowBag".into(), Value::Data(b"escrow-secret".to_vec()));
        outer.insert(
            "Nested".into(),
            Value::Array(vec![Value::Dictionary({
                let mut d = Dictionary::new();
                d.insert(
                    "HostPrivateKey".into(),
                    Value::Data(b"host-secret".to_vec()),
                );
                d
            })]),
        );

        let logged = redacted_plist_for_log(&Value::Dictionary(outer));

        assert!(!logged.contains("secret"), "leaked: {logged}");
        assert!(logged.contains(REDACTED));
    }

    /// The record shape is what the device validates, so pin it:
    /// distinct host/root certificates, the device certificate, and no
    /// host private key before the device has accepted.
    #[test]
    fn pair_request_carries_the_expected_record() {
        let chain = pairing_certs::build(&test_device_key_pem()).unwrap();
        let req = pair_request(
            &chain,
            "44444444-5555-4666-8777-888888888888",
            "BUID",
            "aa:bb:cc",
            "host",
        );
        let req = req.as_dictionary().expect("request dict");

        assert_eq!(req.get("Request").and_then(|v| v.as_string()), Some("Pair"));
        assert_eq!(
            req.get("ProtocolVersion").and_then(|v| v.as_string()),
            Some("2")
        );
        let record = req
            .get("PairRecord")
            .and_then(|v| v.as_dictionary())
            .expect("PairRecord");
        for key in [
            "DeviceCertificate",
            "HostCertificate",
            "RootCertificate",
            "RootPrivateKey",
            "HostID",
            "SystemBUID",
            "WiFiMACAddress",
        ] {
            assert!(record.contains_key(key), "record missing {key}");
        }
        assert!(
            !record.contains_key("HostPrivateKey"),
            "host private key must not be sent before trust"
        );
        // iOS 18 answers a lowercase HostID with InvalidPairRecord and
        // never shows the trust prompt, so the case is part of the
        // contract, not cosmetics.
        let host_id = record
            .get("HostID")
            .and_then(|v| v.as_string())
            .expect("HostID");
        assert_eq!(host_id, host_id.to_uppercase(), "HostID must be upper-case");
        assert_eq!(host_id.len(), 36, "HostID must be a hyphenated UUID");

        let host = record
            .get("HostCertificate")
            .and_then(|v| v.as_data())
            .expect("HostCertificate");
        let root = record
            .get("RootCertificate")
            .and_then(|v| v.as_data())
            .expect("RootCertificate");
        assert_ne!(host, root, "host certificate must not be the root");
    }

    #[tokio::test]
    async fn unreachable_usbmuxd_surfaces_as_usbmuxd_unavailable() {
        // Port 1 is never a usbmuxd; connecting must fail fast with a
        // transport-level error rather than hanging.
        let addr = UsbmuxdAddr::TcpSocket("127.0.0.1:1".parse().unwrap());
        let res = pair_device_on("udid-x", addr, TRUST_TIMEOUT).await;
        assert!(
            matches!(res, Err(DeviceError::UsbmuxdUnavailable(_))),
            "expected UsbmuxdUnavailable, got {res:?}"
        );
    }

    /// A peer that accepts the connection and never writes is what a wedged
    /// usbmuxd looks like from here.
    ///
    /// Before this, `--timeout` bounded only `ask_until_answered`'s trust
    /// prompt loop — and its deadline was consulted *after* a reply arrived,
    /// so a peer that never sent one left `device pair` awaiting forever. The
    /// loopback listener makes the test hermetic: it cannot be rescued by a
    /// usbmuxd running on the developer's machine, and it needs no device.
    #[tokio::test]
    async fn a_silent_peer_is_bounded_by_the_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback listener");
        let addr = listener.local_addr().expect("local addr");
        // Accept, then hold the connection open and write nothing at all.
        let acceptor = tokio::spawn(async move {
            if let Ok((_socket, _peer)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let started = std::time::Instant::now();
        // The test's own guard, so a regression that removes the wrapper
        // fails in seconds instead of hanging the suite.
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            pair_device_on(
                "udid-x",
                UsbmuxdAddr::TcpSocket(addr),
                Duration::from_millis(150),
            ),
        )
        .await;
        let elapsed = started.elapsed();
        acceptor.abort();

        let res = outcome.expect("pair_device_on must honour its own timeout, not hang");
        assert!(
            matches!(res, Err(DeviceError::PairingTimeout)),
            "a silent peer must surface as PairingTimeout, got {res:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "the 150ms deadline must end the attempt, not the test guard: {elapsed:?}"
        );
    }

    /// A stand-in for the device's advertised public key. 1024 bits is
    /// plenty for a shape test and keeps a debug build quick; the
    /// chain builder only needs it to parse.
    fn test_device_key_pem() -> Vec<u8> {
        let key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).unwrap();
        RsaPublicKey::from(&key)
            .to_pkcs1_pem(LineEnding::LF)
            .unwrap()
            .into_bytes()
    }
}
