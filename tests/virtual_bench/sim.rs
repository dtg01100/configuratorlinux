//! A virtual iOS device bench: usbmuxd + lockdownd + MCInstall, on a
//! Unix socket (or TCP, where usbmuxd is TCP) — no hardware, no real
//! daemon.
//!
//! The production binary talks to a device through three nested
//! protocols, and until now every one of them was only exercised against
//! real hardware (test-strategy Layer 4, monthly, on whoever owns an
//! iPad). This module speaks all three from the *other* side of the
//! socket, so the real binary — unmodified, pointed at
//! `$USBMUXD_SOCKET_ADDRESS` — can be driven end-to-end on a CI worker:
//!
//! 1. **usbmuxd** (`idevice::usbmuxd`) — 16-byte little-endian header
//!    (`size | version | type | tag`) + XML plist body. `ListDevices`
//!    invents the device, `ReadPairRecord` / `SavePairRecord` back a
//!    pair-record store the bench owns, and `Connect` turns the same
//!    socket into a device port.
//! 2. **lockdownd** — 4-byte big-endian length + plist frames, upgraded
//!    to TLS after `StartSession` (the client accepts any server cert:
//!    `idevice` installs a `NoServerNameVerification` verifier, so the
//!    bench's self-signed rcgen certificate completes the handshake).
//!    `Pair` walks the real "Trust This Computer?" conversation,
//!    including `PairingDialogResponsePending` retries.
//! 3. **MCInstall** (`com.apple.mobile.MCInstall`) — the service port
//!    `StartService` hands out, speaking the escalate → set-cloud-config
//!    → install-profile-silent exchange the enrollment orchestrator
//!    drives.
//!
//! The bench is also an **oracle**: it records everything the binary
//! sends (pair requests, saved pair records, signed escalation
//! envelopes, profile payloads, cloud configs), and the tests assert on
//! those bytes. A regression that drifts the wire format fails here
//! before it fails on a bench iPad.
//!
//! State machine, mirroring what a real device does:
//! * a fresh bench is unpaired — usbmuxd has no pair record, so the
//!   binary's lockdown path fails `ReadPairRecord` and reports
//!   `unpaired`;
//! * `device pair` walks the Pair conversation, the bench accepts and
//!   the record the binary saves lands in the bench's store — so the
//!   next `ReadPairRecord` serves it (the save→read round trip the
//!   daemon owns on real hardware);
//! * `SetCloudConfiguration` stores the config and flips `IsSupervised`
//!   (with `OrganizationName` / `OrganizationMagic` served from the
//!   stored config), so the orchestrator's verify poll sees the flip;
//! * a *second* `SetCloudConfiguration` answers with MCInstall error
//!   14002 (`AlreadyPresent`), which the app answers by re-reading and
//!   comparing — the re-enroll path.

use std::collections::HashMap;
#[cfg(unix)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use plist::{Dictionary, Value};
use rsa::pkcs1::{DecodeRsaPublicKey, EncodeRsaPublicKey};
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::{DecodePublicKey, LineEnding};
use rsa::{RsaPrivateKey, RsaPublicKey};
use sha2::Sha256;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio_rustls::TlsAcceptor;
use x509_cert_02::der::{Decode, DecodePem, Encode};
use x509_cert_02::ext::pkix::BasicConstraints;
use x509_cert_02::Certificate;

/// lockdownd's well-known port, as the binary asks usbmuxd to connect.
const LOCKDOWND_PORT: u16 = 62078;
/// Upper bound on one mux plist, matching the daemon's sanity limit.
const MAX_MUX_BODY: usize = 4 * 1024 * 1024;
/// Upper bound on one lockdown/MCInstall frame.
const MAX_SERVICE_BODY: usize = 16 * 1024 * 1024;

/// How long the tests will wait for one CLI invocation before deciding
/// the binary hung. Generous: debug-build RSA keygen inside `device
/// pair` and `enroll init` takes a few seconds.
pub const CLI_DEADLINE: Duration = Duration::from_secs(180);

/// How the virtual device answers the trust prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairOutcome {
    /// Reply `PairingDialogResponsePending` [`BenchConfig::pending_rounds`]
    /// times, then accept and hand back an escrow bag — the operator
    /// tapped Trust after a pause.
    AcceptAfterPending,
    /// The operator tapped "Don't Trust".
    Denied,
    /// Nobody ever answers; the binary's own deadline is the only way
    /// out.
    NeverAnswered,
}

/// One simulated device, as usbmuxd sees it and as lockdownd answers
/// for it.
#[derive(Debug, Clone)]
pub struct DeviceSpec {
    pub udid: String,
    pub device_id: u32,
    /// Static lockdown values. `IsSupervised`, `OrganizationName` and
    /// `OrganizationMagic` are answered from live state instead — a
    /// real device reports supervision from its applied config, not
    /// from a constant.
    pub values: HashMap<String, Value>,
}

impl DeviceSpec {
    /// A realistic modern iPad: every key `src/device/info.rs`
    /// `LOCKDOWN_KEYS` asks for, plus the identity values the pairing
    /// and firmware paths read.
    pub fn ipad(udid: &str, device_name: &str) -> Self {
        let s = |v: &str| Value::String(v.to_string());
        // lockdownd's `WiFiAddress` (pairing) and `WiFiMACAddress`
        // (device info) are the same radio. The firmware screen
        // identifies a device by board + chip; the values below are an
        // iPad7,11 (A10X / t8010).
        let entries: Vec<(&str, Value)> = vec![
            ("DeviceName", s(device_name)),
            ("ProductType", s("iPad7,11")),
            ("ProductVersion", s("18.3.2")),
            ("BuildVersion", s("22D82")),
            ("SerialNumber", s("FCBENCH0000XY")),
            ("ModelNumber", s("MP2F3LL/A")),
            ("HardwareModel", s("J171")),
            ("DeviceClass", s("iPad")),
            ("ActivationState", s("Activated")),
            ("UniqueDeviceID", s(udid)),
            ("WiFiAddress", s("aa:bb:cc:dd:ee:ff")),
            ("WiFiMACAddress", s("aa:bb:cc:dd:ee:ff")),
            ("BrickState", Value::Boolean(false)),
            ("BoardId", Value::Integer(28.into())),
            ("HardwarePlatform", s("t8010")),
        ];
        let values = entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        Self {
            udid: udid.to_string(),
            device_id: 1,
            values,
        }
    }
}

/// Everything the bench serves, per run.
#[derive(Debug, Clone)]
pub struct BenchConfig {
    /// Zero devices = "usbmuxd is running, nothing is plugged in".
    pub devices: Vec<DeviceSpec>,
    pub pair_outcome: PairOutcome,
    /// Pending trust-dialog replies before acceptance (the binary
    /// re-sends its `Pair` request once a second, so each round costs
    /// ~1 s).
    pub pending_rounds: usize,
    /// lockdownd refuses `StartSession` — the locked-screen /
    /// still-in-Setup-Assistant device, which has a pair record but no
    /// session to give.
    pub refuse_sessions: bool,
    /// Lines the bench's syslog relay serves, in order. Empty = the
    /// relay ends immediately (EOF), which is also how a tail of a
    /// quiet device behaves.
    pub syslog_lines: Vec<String>,
    /// AFC tree the bench serves: path → entries at that path. Each
    /// entry is `(name, kind, size)`; `size` is `None` for a stat the
    /// bench does not answer. Empty = no AFC tree (every `ReadDir`
    /// answers `ObjectNotFound`).
    pub afc_tree: std::collections::HashMap<String, Vec<(String, String, Option<u64>)>>,
}

impl BenchConfig {
    /// The default bench: one fresh, unpaired iPad that accepts the
    /// trust prompt after two pending rounds.
    pub fn single(udid: &str, device_name: &str) -> Self {
        Self {
            devices: vec![DeviceSpec::ipad(udid, device_name)],
            pair_outcome: PairOutcome::AcceptAfterPending,
            pending_rounds: 2,
            refuse_sessions: false,
            syslog_lines: Vec::new(),
            afc_tree: std::collections::HashMap::new(),
        }
    }

    /// A bench with nothing plugged in.
    pub fn empty() -> Self {
        Self {
            devices: Vec::new(),
            pair_outcome: PairOutcome::NeverAnswered,
            pending_rounds: 0,
            refuse_sessions: false,
            syslog_lines: Vec::new(),
            afc_tree: std::collections::HashMap::new(),
        }
    }
}

/// Port the bench hands out for `com.apple.mobile.MCInstall`. Any port
/// the lockdownd side names must be one usbmuxd (the bench) will
/// connect.
const SERVICE_PORT: u16 = 54321;

/// Port for `com.apple.syslog_relay`. Kept distinct from
/// [`SERVICE_PORT`] so the mux can route the connection to the syslog
/// handler instead of the MCInstall one.
const SYSLOG_PORT: u16 = 54322;

/// Port for `com.apple.afc`, distinct for the same reason.
const AFC_PORT: u16 = 54323;

/// One pair-chain validation as the bench saw it — the check a real
/// device makes before it shows "Trust This Computer?".
#[derive(Debug, Clone)]
pub struct PairVerdict {
    pub udid: String,
    /// `None` = the chain verified; `Some(reason)` = the check that
    /// failed (the same reason the bench answers with
    /// `InvalidPairRecord`).
    pub failure: Option<String>,
}

/// State shared by every bench connection.
pub struct Shared {
    devices: Vec<Arc<DeviceSpec>>,
    buid: String,
    service_port: u16,
    syslog_port: u16,
    syslog_lines: Vec<String>,
    afc_port: u16,
    afc_tree: std::collections::HashMap<String, Vec<(String, String, Option<u64>)>>,
    afc_seen: Mutex<Vec<String>>,
    tls: TlsAcceptor,
    pair_outcome: PairOutcome,
    pair_pending_remaining: AtomicUsize,
    /// lockdownd refuses `StartSession` while set — the locked-screen /
    /// still-in-Setup-Assistant device, which has a pair record but no
    /// session to give. Flippable at runtime so a test can pair first
    /// and lock second, the way a real device would.
    refuse_sessions: AtomicBool,
    /// The pair-record store usbmuxd owns on a real host. `device pair`
    /// writes here via `SavePairRecord`; every later lockdown session
    /// reads here via `ReadPairRecord` — the same on-disk store
    /// libimobiledevice writes, in memory.
    pair_records: Mutex<HashMap<String, Vec<u8>>>,
    supervised: AtomicBool,
    erased: AtomicBool,
    cloud_config: Mutex<Option<Dictionary>>,

    // ── oracle: everything the binary sent, recorded for assertions ──
    usbmuxd_seen: Mutex<Vec<String>>,
    pair_requests: Mutex<Vec<Value>>,
    /// Pair-chain verdicts, one per `Pair` request, in order.
    pair_verdicts: Mutex<Vec<PairVerdict>>,
    services_seen: Mutex<Vec<String>>,
    lockdown_requests: Mutex<Vec<String>>,
    mcinstall_seen: Mutex<Vec<String>>,
    cloud_configs_seen: Mutex<Vec<Dictionary>>,
    signed_requests: Mutex<Vec<Vec<u8>>>,
    profile_payloads: Mutex<Vec<Vec<u8>>>,
    escalate_certs: Mutex<Vec<Vec<u8>>>,
}

impl Shared {
    /// The pair record the binary saved via usbmuxd, if any.
    pub fn saved_pair_record(&self, udid: &str) -> Option<Vec<u8>> {
        self.pair_records.lock().unwrap().get(udid).cloned()
    }
    /// Whether MCInstall was asked to `EraseDevice`.
    pub fn erased(&self) -> bool {
        self.erased.load(Ordering::Acquire)
    }
    /// Every lockdown `Pair` request the device accepted or rejected,
    /// verbatim.
    pub fn pair_requests(&self) -> Vec<Value> {
        self.pair_requests.lock().unwrap().clone()
    }
    /// Pair-chain verdicts, one per `Pair` request, in order. The bench
    /// validates the record's certificate chain the way a real device
    /// does and refuses a bad one with `InvalidPairRecord`, so a
    /// pairing-chain regression fails `device pair` against the bench
    /// exactly as it failed on real hardware.
    pub fn pair_verdicts(&self) -> Vec<PairVerdict> {
        self.pair_verdicts.lock().unwrap().clone()
    }
    /// usbmuxd message types seen, in order.
    pub fn usbmuxd_messages(&self) -> Vec<String> {
        self.usbmuxd_seen.lock().unwrap().clone()
    }
    /// `StartService` names requested from lockdownd.
    pub fn service_names(&self) -> Vec<String> {
        self.services_seen.lock().unwrap().clone()
    }
    /// Lockdown `Request`s seen (e.g. `EnterRecovery`), in order.
    pub fn lockdown_requests(&self) -> Vec<String> {
        self.lockdown_requests.lock().unwrap().clone()
    }
    /// MCInstall `RequestType`s seen, in order.
    pub fn mcinstall_requests(&self) -> Vec<String> {
        self.mcinstall_seen.lock().unwrap().clone()
    }
    /// Every cloud config the binary tried to push.
    pub fn cloud_configs(&self) -> Vec<Dictionary> {
        self.cloud_configs_seen.lock().unwrap().clone()
    }
    /// The PKCS#7 `EscalateResponse.SignedRequest` envelopes.
    pub fn signed_requests(&self) -> Vec<Vec<u8>> {
        self.signed_requests.lock().unwrap().clone()
    }
    /// The `.mobileconfig` payloads from `InstallProfileSilent`.
    pub fn profile_payloads(&self) -> Vec<Vec<u8>> {
        self.profile_payloads.lock().unwrap().clone()
    }
    /// The supervisor certificate DER advertised on `Escalate`.
    pub fn escalate_certs(&self) -> Vec<Vec<u8>> {
        self.escalate_certs.lock().unwrap().clone()
    }
    /// Whether the device considers itself supervised.
    pub fn supervised(&self) -> bool {
        self.supervised.load(Ordering::Acquire)
    }
    /// AFC round-trips seen, as `"<opcode>:<path>"`, in order.
    #[allow(dead_code)]
    pub fn afc_requests(&self) -> Vec<String> {
        self.afc_seen.lock().unwrap().clone()
    }
    /// Refuse (or allow) lockdown sessions — the device's lock state.
    pub fn set_locked(&self, locked: bool) {
        self.refuse_sessions.store(locked, Ordering::Release);
    }
}

/// A running bench. Dropping it stops the simulator.
pub struct Bench {
    /// What to put in `$USBMUXD_SOCKET_ADDRESS`: a socket path on Unix, a
    /// `host:port` on Windows (`idevice` uses TCP there).
    address: String,
    state: Arc<Shared>,
    // Keeps the socket's directory alive as long as the bench runs
    // (None when the caller owns the socket path via `spawn_at`, and for
    // TCP benches which have no path).
    _dir: Option<tempfile::TempDir>,
    accept: tokio::task::JoinHandle<()>,
}

impl Bench {
    /// Bind the bench's usbmuxd endpoint in a fresh temp location and start
    /// serving.
    ///
    /// Unix: a Unix-domain socket in a tempdir, which is what usbmuxd is
    /// there. Windows: TCP on an ephemeral localhost port, because that is
    /// how `idevice` reaches usbmuxd on Windows. Either way the tests drive
    /// the binary through `$USBMUXD_SOCKET_ADDRESS`, unchanged.
    pub async fn spawn(config: BenchConfig) -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir()?;
            let socket = dir.path().join("usbmuxd.sock");
            Self::bind_unix(config, &socket, Some(dir)).await
        }
        #[cfg(not(unix))]
        {
            Self::spawn_tcp(config).await
        }
    }

    /// Bind a TCP bench on an ephemeral localhost port.
    ///
    /// Exposed on every platform so the TCP transport is testable on Linux
    /// too (`idevice` treats a `host:port` value containing ':' as TCP), not
    /// only on the Windows runner.
    pub async fn spawn_tcp(config: BenchConfig) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?.to_string();
        let state = build_state(config)?;
        let accept_state = Arc::clone(&state);
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    serve_mux(stream, state).await;
                });
            }
        });
        Ok(Self {
            address,
            state,
            _dir: None,
            accept,
        })
    }

    /// Bind at an explicit socket path (for long-lived manual benches the
    /// operator points a GUI at). The path's parent must exist; an existing
    /// socket file is replaced.
    #[cfg(unix)]
    pub async fn spawn_at(config: BenchConfig, socket: &Path) -> std::io::Result<Self> {
        if socket.exists() {
            std::fs::remove_file(socket)?;
        }
        Self::bind_unix(config, socket, None).await
    }

    /// The Unix-socket entry point. `dir` keeps the tempdir holding the
    /// socket alive; `None` for `spawn_at`, where the caller owns the path.
    #[cfg(unix)]
    async fn bind_unix(
        config: BenchConfig,
        socket: &Path,
        dir: Option<tempfile::TempDir>,
    ) -> std::io::Result<Self> {
        let listener = UnixListener::bind(socket)?;
        let state = build_state(config)?;

        let accept_state = Arc::clone(&state);
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    serve_mux(stream, state).await;
                });
            }
        });

        Ok(Self {
            address: socket.to_string_lossy().into_owned(),
            state,
            _dir: dir,
            accept,
        })
    }

    /// The value to point `$USBMUXD_SOCKET_ADDRESS` at.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Oracle access: what the binary sent while the bench ran.
    pub fn state(&self) -> &Shared {
        &self.state
    }

    /// Refuse (or allow) lockdown sessions — the device's lock state.
    /// A locked iPad is a *paired* iPad that refuses its session, so
    /// tests pair first and lock second.
    pub fn set_locked(&self, locked: bool) {
        self.state.set_locked(locked);
    }
}

/// Everything a bench needs before it accepts: the device keypair, the
/// device list, and the TLS acceptor.
fn build_state(config: BenchConfig) -> std::io::Result<Arc<Shared>> {
    // The device's own keypair, advertised as `DevicePublicKey`
    // during pairing. 1024 bits matches what the pairing-cert
    // builder's own tests use; the bench never signs with it.
    let device_key = RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let device_public_pem = RsaPublicKey::from(&device_key)
        .to_pkcs1_pem(LineEnding::LF)
        .expect("device key to PKCS#1 PEM")
        .into_bytes();

    let devices: Vec<Arc<DeviceSpec>> = config
        .devices
        .into_iter()
        .enumerate()
        .map(|(i, mut d)| {
            d.device_id = i as u32 + 1;
            d.values.insert(
                "DevicePublicKey".into(),
                Value::Data(device_public_pem.clone()),
            );
            Arc::new(d)
        })
        .collect();

    Ok(Arc::new(Shared {
        devices,
        buid: uuid::Uuid::new_v4().to_string(),
        service_port: SERVICE_PORT,
        syslog_port: SYSLOG_PORT,
        syslog_lines: config.syslog_lines,
        afc_port: AFC_PORT,
        afc_tree: config.afc_tree,
        afc_seen: Mutex::new(Vec::new()),
        tls: make_tls_acceptor()?,
        pair_outcome: config.pair_outcome,
        pair_pending_remaining: AtomicUsize::new(config.pending_rounds),
        refuse_sessions: AtomicBool::new(config.refuse_sessions),
        pair_records: Mutex::new(HashMap::new()),
        supervised: AtomicBool::new(false),
        erased: AtomicBool::new(false),
        cloud_config: Mutex::new(None),
        usbmuxd_seen: Mutex::new(Vec::new()),
        pair_requests: Mutex::new(Vec::new()),
        pair_verdicts: Mutex::new(Vec::new()),
        services_seen: Mutex::new(Vec::new()),
        lockdown_requests: Mutex::new(Vec::new()),
        mcinstall_seen: Mutex::new(Vec::new()),
        cloud_configs_seen: Mutex::new(Vec::new()),
        signed_requests: Mutex::new(Vec::new()),
        profile_payloads: Mutex::new(Vec::new()),
        escalate_certs: Mutex::new(Vec::new()),
    }))
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// A self-signed server certificate for the post-`StartSession` TLS
/// upgrade. The binary's client accepts any server certificate
/// (`idevice`'s `NoServerNameVerification`), and does not require the
/// server to request its client certificate, so a bare self-signed
/// identity is enough to complete the handshake.
fn make_tls_acceptor() -> std::io::Result<TlsAcceptor> {
    let certified = rcgen::generate_simple_self_signed(vec!["Device".to_string()])
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let key = rustls::pki_types::PrivateKeyDer::try_from(certified.key_pair.serialize_der())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    // The provider is process-global; a second install attempt while
    // another test already installed it is fine (it is the same
    // aws-lc-rs provider the binary itself installs in `main`).
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

// ──────────────────────────── usbmuxd ────────────────────────────

/// Serve one usbmuxd client connection: framed plist messages until a
/// `Connect`, at which point the socket becomes a device port and is
/// handed to the lockdownd or MCInstall handler.
async fn serve_mux<S>(mut stream: S, state: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        let Some((tag, msg)) = read_mux_frame(&mut stream).await else {
            return;
        };
        let kind = msg
            .get("MessageType")
            .and_then(Value::as_string)
            .unwrap_or_default()
            .to_string();
        state.usbmuxd_seen.lock().unwrap().push(kind.clone());

        match kind.as_str() {
            "ListDevices" => {
                let mut list = Vec::new();
                for dev in &state.devices {
                    let mut props = Dictionary::new();
                    props.insert("ConnectionType".into(), Value::String("USB".into()));
                    props.insert("SerialNumber".into(), Value::String(dev.udid.clone()));
                    let mut entry = Dictionary::new();
                    // Real usbmuxd reuses the `Attached` event shape for
                    // ListDevices entries; the `idevice` deserializer
                    // ignores the field, but other clients (pymobiledevice3's
                    // mux walks every entry as a device *state message*)
                    // require it. Caught by pointing a third-party client
                    // at the bench.
                    entry.insert("MessageType".into(), Value::String("Attached".into()));
                    entry.insert("DeviceID".into(), Value::Integer(dev.device_id.into()));
                    entry.insert("Properties".into(), Value::Dictionary(props));
                    list.push(Value::Dictionary(entry));
                }
                let mut reply = Dictionary::new();
                reply.insert("DeviceList".into(), Value::Array(list));
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
            }
            "ReadBUID" => {
                let mut reply = Dictionary::new();
                reply.insert("BUID".into(), Value::String(state.buid.clone()));
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
            }
            "ReadPairRecord" => {
                let udid = msg
                    .get("PairRecordID")
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_string();
                let record = state.pair_records.lock().unwrap().get(&udid).cloned();
                let mut reply = Dictionary::new();
                if let Some(bytes) = record {
                    // The exact shape the client parses: a binary plist
                    // pair record inside `PairRecordData`.
                    reply.insert("PairRecordData".into(), Value::Data(bytes));
                } else {
                    // usbmuxd answers without the field for a device
                    // this host has never trusted; the client turns
                    // that into its "missing PairRecordData" error,
                    // which the app classifies as NotPaired.
                    reply.insert("Number".into(), Value::Integer(1.into()));
                }
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
            }
            "SavePairRecord" => {
                let udid = msg
                    .get("PairRecordID")
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_string();
                let bytes = msg
                    .get("PairRecordData")
                    .and_then(Value::as_data)
                    .map(<[u8]>::to_vec);
                if let Some(bytes) = bytes {
                    state.pair_records.lock().unwrap().insert(udid, bytes);
                }
                let reply = result_reply(0);
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
            }
            "DeletePairRecord" => {
                let udid = msg
                    .get("PairRecordID")
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_string();
                state.pair_records.lock().unwrap().remove(&udid);
                let reply = result_reply(0);
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
            }
            "Connect" => {
                let device_id = msg
                    .get("DeviceID")
                    .and_then(Value::as_unsigned_integer)
                    .unwrap_or(u64::MAX);
                // The client sends the port byte-swapped
                // (`port.to_be()`); recover the real port.
                let raw_port = msg
                    .get("PortNumber")
                    .and_then(Value::as_unsigned_integer)
                    .unwrap_or(0) as u16;
                let port = u16::from_be(raw_port);

                let known: Option<Arc<DeviceSpec>> = state
                    .devices
                    .iter()
                    .find(|d| {
                        u64::from(d.device_id) == device_id
                            && (port == LOCKDOWND_PORT
                                || port == state.service_port
                                || port == state.syslog_port
                                || port == state.afc_port)
                    })
                    .cloned();

                let reply = if known.is_some() {
                    result_reply(0)
                } else {
                    result_reply(2)
                };
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
                let service_port = state.service_port;
                let syslog_port = state.syslog_port;
                let afc_port = state.afc_port;
                match known {
                    Some(dev) if port == LOCKDOWND_PORT => {
                        serve_lockdownd(stream, state, dev).await;
                    }
                    Some(_) if port == service_port => {
                        serve_mcinstall(stream, state).await;
                    }
                    Some(_) if port == syslog_port => {
                        serve_syslog(stream, state).await;
                    }
                    Some(_) if port == afc_port => {
                        serve_afc(stream, state).await;
                    }
                    _ => return,
                }
                return;
            }
            "Listen" => {
                let reply = result_reply(0);
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
                // A real daemon immediately broadcasts one Attached per
                // connected device to a fresh listener.
                for dev in &state.devices {
                    let mut props = Dictionary::new();
                    props.insert("ConnectionType".into(), Value::String("USB".into()));
                    props.insert("SerialNumber".into(), Value::String(dev.udid.clone()));
                    let mut event = Dictionary::new();
                    event.insert("MessageType".into(), Value::String("Attached".into()));
                    event.insert("DeviceID".into(), Value::Integer(dev.device_id.into()));
                    event.insert("Properties".into(), Value::Dictionary(props));
                    if write_mux_frame(&mut stream, tag, &event).await.is_err() {
                        return;
                    }
                }
            }
            other => {
                // Unknown message: answer like the daemon would, with
                // a non-zero result, rather than stranding the client.
                let _ = other;
                let reply = result_reply(1);
                if write_mux_frame(&mut stream, tag, &reply).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The reply shape every usbmuxd *command* gets: a `Result` message
/// with a status number. Real daemons mark command replies with
/// `MessageType: "Result"`; the `idevice` client ignores the field, but
/// other clients (pymobiledevice3's mux raises on anything else) key
/// off it — the shape was caught by pointing a third-party client at
/// the bench.
fn result_reply(number: u32) -> Dictionary {
    let mut reply = Dictionary::new();
    reply.insert("MessageType".into(), Value::String("Result".into()));
    reply.insert("Number".into(), Value::Integer(number.into()));
    reply
}

/// Read one usbmuxd frame: 16-byte LE header, XML plist body.
async fn read_mux_frame<S>(stream: &mut S) -> Option<(u32, Dictionary)>
where
    S: AsyncRead + Unpin,
{
    let mut header = [0u8; 16];
    stream.read_exact(&mut header).await.ok()?;
    let size = u32::from_le_bytes(header[0..4].try_into().ok()?) as usize;
    if !(16..=MAX_MUX_BODY).contains(&size) {
        return None;
    }
    let tag = u32::from_le_bytes(header[12..16].try_into().ok()?);
    let mut body = vec![0u8; size - 16];
    stream.read_exact(&mut body).await.ok()?;
    let value: Value = plist::from_bytes(&body).ok()?;
    value.into_dictionary().map(|d| (tag, d))
}

/// Write one usbmuxd frame. Version 1 / message type 8 are what the
/// client sends and expects.
async fn write_mux_frame<S>(stream: &mut S, tag: u32, dict: &Dictionary) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let mut body = Vec::new();
    Value::Dictionary(dict.clone())
        .to_writer_xml(&mut body)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let mut frame = Vec::with_capacity(16 + body.len());
    let size = (16 + body.len()) as u32;
    frame.extend_from_slice(&size.to_le_bytes());
    frame.extend_from_slice(&1u32.to_le_bytes()); // version: XML plist
    frame.extend_from_slice(&8u32.to_le_bytes()); // message type: plist
    frame.extend_from_slice(&tag.to_le_bytes()); // echo the client's tag
    frame.extend_from_slice(&body);
    stream.write_all(&frame).await
}

// ─────────────────────────── lockdownd ───────────────────────────

/// A device-side stream: plain before `StartSession`, TLS after.
enum DevStream<S> {
    Plain(S),
    Tls(Box<tokio_rustls::server::TlsStream<S>>),
}

impl<S> DevStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn read_frame(&mut self) -> Option<Dictionary> {
        let mut len_buf = [0u8; 4];
        match self {
            DevStream::Plain(s) => s.read_exact(&mut len_buf).await,
            DevStream::Tls(s) => s.read_exact(&mut len_buf).await,
        }
        .ok()?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_SERVICE_BODY {
            return None;
        }
        let mut body = vec![0u8; len];
        match self {
            DevStream::Plain(s) => s.read_exact(&mut body).await,
            DevStream::Tls(s) => s.read_exact(&mut body).await,
        }
        .ok()?;
        let value: Value = plist::from_bytes(&body).ok()?;
        value.into_dictionary()
    }

    async fn write_frame(&mut self, dict: Dictionary) -> std::io::Result<()> {
        let mut body = Vec::new();
        Value::Dictionary(dict)
            .to_writer_xml(&mut body)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&body);
        match self {
            DevStream::Plain(s) => s.write_all(&frame).await,
            DevStream::Tls(s) => s.write_all(&frame).await,
        }
    }
}

/// Serve one lockdownd connection: plist frames, optionally upgraded
/// to TLS after `StartSession`.
async fn serve_lockdownd<S>(stream: S, state: Arc<Shared>, device: Arc<DeviceSpec>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut io = DevStream::Plain(stream);
    loop {
        let Some(dict) = io.read_frame().await else {
            return;
        };
        let request = dict
            .get("Request")
            .and_then(Value::as_string)
            .unwrap_or_default()
            .to_string();
        match request.as_str() {
            "QueryType" => {
                let mut reply = Dictionary::new();
                reply.insert("Request".into(), Value::String("QueryType".into()));
                reply.insert(
                    "Type".into(),
                    Value::String("com.apple.mobile.lockdown".into()),
                );
                if io.write_frame(reply).await.is_err() {
                    return;
                }
            }
            "EnterRecovery" => {
                // The real device acks (echoing the request name,
                // which is what `enter_recovery` validates) and then
                // reboots into recovery, dropping the session. The
                // bench records the request and returns — the drop
                // is the handler returning.
                state
                    .lockdown_requests
                    .lock()
                    .unwrap()
                    .push("EnterRecovery".into());
                let mut reply = Dictionary::new();
                reply.insert("Request".into(), Value::String("EnterRecovery".into()));
                if io.write_frame(reply).await.is_err() {
                    return;
                }
                return;
            }
            "GetValue" => {
                // Real lockdownd echoes the request name — pymobiledevice3
                // validates it — and answers a keyless `GetValue` with the
                // whole value map.
                let key = dict
                    .get("Key")
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_string();
                let value = if key.is_empty() {
                    Some(all_lockdown_values(&state, &device))
                } else {
                    lockdown_value(&state, &device, &key)
                };
                let mut reply = Dictionary::new();
                reply.insert("Request".into(), Value::String("GetValue".into()));
                reply.insert("Key".into(), Value::String(key));
                match value {
                    Some(v) => reply.insert("Value".into(), v),
                    None => reply.insert("Error".into(), Value::String("GetProhibited".into())),
                };
                if io.write_frame(reply).await.is_err() {
                    return;
                }
            }
            "StartSession" => {
                // The locked / setup-wizard device: has a pair record,
                // refuses the session. Real lockdownd says
                // "DeviceLocked", which the client maps to a typed
                // error the app classifies as SessionRefused → "locked".
                if state.refuse_sessions.load(Ordering::Acquire) {
                    let mut reply = Dictionary::new();
                    reply.insert("Request".into(), Value::String("StartSession".into()));
                    reply.insert("Error".into(), Value::String("DeviceLocked".into()));
                    if io.write_frame(reply).await.is_err() {
                        return;
                    }
                    continue;
                }
                // A session must present the HostID this device was
                // paired with. On real hardware a mismatch is answered
                // with "InvalidHostID" — the shape that caught the
                // lowercase-HostID bug on the real iPad.
                let host_id = dict
                    .get("HostID")
                    .and_then(Value::as_string)
                    .map(String::from);
                let record = state
                    .pair_records
                    .lock()
                    .unwrap()
                    .get(&device.udid)
                    .cloned();
                if let Some(bytes) = record {
                    let expected = plist::from_bytes::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v.into_dictionary())
                        .and_then(|d| d.get("HostID").and_then(Value::as_string).map(String::from));
                    if expected.is_some() && host_id != expected {
                        let mut reply = Dictionary::new();
                        reply.insert("Request".into(), Value::String("StartSession".into()));
                        reply.insert("Error".into(), Value::String("InvalidHostID".into()));
                        if io.write_frame(reply).await.is_err() {
                            return;
                        }
                        continue;
                    }
                }
                let mut reply = Dictionary::new();
                reply.insert("Request".into(), Value::String("StartSession".into()));
                reply.insert(
                    "SessionID".into(),
                    Value::String(uuid::Uuid::new_v4().to_string()),
                );
                reply.insert("EnableSessionSSL".into(), Value::Boolean(true));
                if io.write_frame(reply).await.is_err() {
                    return;
                }
                // The client upgrades immediately; so do we.
                let DevStream::Plain(stream) = io else {
                    return;
                };
                let tls = match state.tls.accept(stream).await {
                    Ok(t) => t,
                    Err(_) => return,
                };
                io = DevStream::Tls(Box::new(tls));
            }
            "StartService" => {
                let service = dict
                    .get("Service")
                    .and_then(Value::as_string)
                    .unwrap_or_default()
                    .to_string();
                state.services_seen.lock().unwrap().push(service.clone());
                let mut reply = Dictionary::new();
                reply.insert("Request".into(), Value::String("StartService".into()));
                reply.insert("Service".into(), Value::String(service.clone()));
                let port = if service == "com.apple.syslog_relay" {
                    state.syslog_port
                } else if service == "com.apple.afc" {
                    state.afc_port
                } else {
                    state.service_port
                };
                reply.insert("Port".into(), Value::Integer(port.into()));
                reply.insert("EnableServiceSSL".into(), Value::Boolean(false));
                if io.write_frame(reply).await.is_err() {
                    return;
                }
            }
            "Pair" => {
                state
                    .pair_requests
                    .lock()
                    .unwrap()
                    .push(Value::Dictionary(dict.clone()));

                // A real device validates the record's chain before it
                // shows anything: the iPad7,11 answered the idevice
                // crate's broken chain with InvalidPairRecord on every
                // Pair, before the trust prompt. Same here, so a
                // pairing-chain regression fails `device pair` against
                // the bench instead of on a maintainer's iPad.
                let record = dict
                    .get("PairRecord")
                    .and_then(Value::as_dictionary)
                    .cloned();
                let verdict = match record {
                    Some(record) => match device.values.get("DevicePublicKey") {
                        Some(Value::Data(key)) => verify_pair_chain(&record, key),
                        _ => Err("the bench lost its own device key".into()),
                    },
                    None => Err("the request carried no PairRecord".into()),
                };
                state.pair_verdicts.lock().unwrap().push(PairVerdict {
                    udid: device.udid.clone(),
                    failure: verdict.clone().err(),
                });
                if let Err(reason) = verdict {
                    let mut reply = Dictionary::new();
                    reply.insert("Request".into(), Value::String("Pair".into()));
                    reply.insert("Error".into(), Value::String("InvalidPairRecord".into()));
                    // The app surfaces `Error`; the description is for
                    // whoever reads the bench log or the oracle.
                    reply.insert("ErrorDescription".into(), Value::String(reason.clone()));
                    if io.write_frame(reply).await.is_err() {
                        return;
                    }
                    continue;
                }

                match state.pair_outcome {
                    PairOutcome::NeverAnswered => {
                        let mut reply = Dictionary::new();
                        reply.insert("Request".into(), Value::String("Pair".into()));
                        reply.insert(
                            "Error".into(),
                            Value::String("PairingDialogResponsePending".into()),
                        );
                        if io.write_frame(reply).await.is_err() {
                            return;
                        }
                    }
                    PairOutcome::Denied => {
                        let mut reply = Dictionary::new();
                        reply.insert("Request".into(), Value::String("Pair".into()));
                        reply.insert("Error".into(), Value::String("UserDeniedPairing".into()));
                        if io.write_frame(reply).await.is_err() {
                            return;
                        }
                    }
                    PairOutcome::AcceptAfterPending => {
                        // fetch_sub returns the value *before* the
                        // decrement; anything at zero (or below) means
                        // the dialog was answered.
                        let remaining = state.pair_pending_remaining.fetch_sub(1, Ordering::AcqRel);
                        if remaining > 0 {
                            let mut reply = Dictionary::new();
                            reply.insert("Request".into(), Value::String("Pair".into()));
                            reply.insert(
                                "Error".into(),
                                Value::String("PairingDialogResponsePending".into()),
                            );
                            if io.write_frame(reply).await.is_err() {
                                return;
                            }
                        } else {
                            let mut reply = Dictionary::new();
                            reply.insert("Request".into(), Value::String("Pair".into()));
                            reply.insert("EscrowBag".into(), Value::Data(random_bytes()));
                            if io.write_frame(reply).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
            _ => {
                let mut reply = Dictionary::new();
                reply.insert("Request".into(), Value::String(request.clone()));
                reply.insert("Error".into(), Value::String("InvalidRequest".into()));
                if io.write_frame(reply).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The value lockdownd reports for `key`. Supervision state is live,
/// not a constant: `IsSupervised` follows the applied cloud config, and
/// `OrganizationName` / `OrganizationMagic` come from it.
fn lockdown_value(state: &Shared, device: &DeviceSpec, key: &str) -> Option<Value> {
    match key {
        "IsSupervised" => Some(Value::Boolean(state.supervised.load(Ordering::Acquire))),
        "OrganizationName" | "OrganizationMagic" => {
            let config = state.cloud_config.lock().unwrap().clone();
            config.and_then(|c| c.get(key).cloned())
        }
        _ => device.values.get(key).cloned(),
    }
}

/// The full value map a keyless `GetValue` returns — real lockdownd's
/// "give me everything" answer. Live supervision state overlays the
/// device's static values.
fn all_lockdown_values(state: &Shared, device: &DeviceSpec) -> Value {
    let mut all = device.values.clone();
    all.insert(
        "IsSupervised".into(),
        Value::Boolean(state.supervised.load(Ordering::Acquire)),
    );
    if let Some(config) = state.cloud_config.lock().unwrap().clone() {
        for key in ["OrganizationName", "OrganizationMagic"] {
            if let Some(v) = config.get(key).cloned() {
                all.insert(key.into(), v);
            }
        }
    }
    Value::Dictionary(all.into_iter().collect())
}

// ─────────────── pair-chain verification (what a device checks) ───────────────
//
// A real lockdownd validates the `Pair` record's certificate chain
// before it shows anything to the operator — that check is what caught
// the `idevice` crate's broken chain on the real iPad7,11: the host
// certificate was byte-identical to the root and every certificate was
// marked CA:TRUE, and the device answered every `Pair` with
// `InvalidPairRecord`, never showing the trust prompt (see CHANGELOG).
// The bench verifies the same properties, so a `pairing_certs`
// regression fails `device pair` against the bench the same way it
// failed on hardware — and before a maintainer has to find out.

/// The BasicConstraints extension OID, compared in its dotted-string
/// form (the same idiom `pairing_certs`' own tests use).
const OID_BASIC_CONSTRAINTS: &str = "2.5.29.19";

/// Validate a `Pair` record's certificate chain the way a device does:
///
/// * a **root** that is genuinely self-signed (its TBS signed by its
///   own key) and marked CA:TRUE;
/// * a **host leaf** that is a *different* certificate, signed by the
///   root, not marked CA:TRUE;
/// * a **device leaf** signed by the root, not marked CA:TRUE, and
///   carrying the public key *this device* advertised as
///   `DevicePublicKey` — how the device recognises the record as being
///   about itself.
///
/// Signatures are sha256WithRSAEncryption / PKCS#1 v1.5 — what every
/// pairing implementation in this ecosystem signs with, including
/// pymobiledevice3's, so the bench accepts any of them (the
/// `bench-crosscheck` script pairs pymobiledevice3 against this check).
/// Validity windows are deliberately not checked: the real device's
/// behaviour at clock edges is unverified, and a not-yet-valid race
/// would make the bench flaky rather than more faithful.
fn verify_pair_chain(record: &Dictionary, device_public_key_pem: &[u8]) -> Result<(), String> {
    let cert_pem = |key: &str| -> Result<Vec<u8>, String> {
        record
            .get(key)
            .and_then(Value::as_data)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| format!("{key} missing from the pair record"))
    };
    let root_pem = cert_pem("RootCertificate")?;
    let host_pem = cert_pem("HostCertificate")?;
    let device_pem = cert_pem("DeviceCertificate")?;

    // The historical failure mode first, because signature checks alone
    // cannot catch it: a self-signed certificate is, trivially, signed
    // by its own root.
    if host_pem == root_pem {
        return Err("the host certificate is the root certificate".into());
    }
    // Same story for the device leaf pretending to be the root.
    if device_pem == root_pem {
        return Err("the device certificate is the root certificate".into());
    }

    let root = parse_cert(&root_pem)?;
    let host = parse_cert(&host_pem)?;
    let device_cert = parse_cert(&device_pem)?;

    let root_key = spki_rsa_key(&root)?;
    cert_signed_by(&root, &root_key).map_err(|_| "the root is not self-signed".to_string())?;
    if !is_ca(&root)? {
        return Err("the root certificate is not a CA".into());
    }

    cert_signed_by(&host, &root_key)
        .map_err(|_| "the host certificate is not signed by the root".to_string())?;
    if is_ca(&host)? {
        return Err("the host certificate is marked CA:TRUE".into());
    }

    cert_signed_by(&device_cert, &root_key)
        .map_err(|_| "the device certificate is not signed by the root".to_string())?;
    if is_ca(&device_cert)? {
        return Err("the device certificate is marked CA:TRUE".into());
    }

    let advertised_text = std::str::from_utf8(device_public_key_pem)
        .map_err(|_| "the advertised device key is not UTF-8".to_string())?;
    let advertised = RsaPublicKey::from_pkcs1_pem(advertised_text)
        .map_err(|e| format!("the advertised device key does not parse: {e}"))?;
    if spki_rsa_key(&device_cert)? != advertised {
        return Err("the device certificate does not carry the key the device advertised".into());
    }
    Ok(())
}

/// Parse one certificate from its PEM bytes.
fn parse_cert(pem_bytes: &[u8]) -> Result<Certificate, String> {
    Certificate::from_pem(pem_bytes).map_err(|e| format!("certificate does not parse: {e}"))
}

/// The RSA key a certificate's subject public key info carries.
fn spki_rsa_key(cert: &Certificate) -> Result<RsaPublicKey, String> {
    let der = cert
        .tbs_certificate
        .subject_public_key_info
        .to_der()
        .map_err(|e| format!("SPKI encode: {e}"))?;
    RsaPublicKey::from_public_key_der(&der)
        .map_err(|e| format!("the certificate's SPKI is not RSA: {e}"))
}

/// Verify `cert`'s signature with `issuer_key` (PKCS#1 v1.5, SHA-256).
fn cert_signed_by(cert: &Certificate, issuer_key: &RsaPublicKey) -> Result<(), String> {
    let tbs = cert
        .tbs_certificate
        .to_der()
        .map_err(|e| format!("TBS encode: {e}"))?;
    let sig = cert
        .signature
        .as_bytes()
        .ok_or_else(|| "the signature BIT STRING has unused bits".to_string())?;
    let sig = Signature::try_from(sig).map_err(|e| format!("the signature does not parse: {e}"))?;
    let vk = VerifyingKey::<Sha256>::new(issuer_key.clone());
    use rsa::signature::Verifier as _;
    vk.verify(&tbs, &sig).map_err(|e| format!("signature: {e}"))
}

/// The CA flag from BasicConstraints. A v3 certificate with no
/// BasicConstraints is not a CA (RFC 5280 §4.2.1.9).
fn is_ca(cert: &Certificate) -> Result<bool, String> {
    let Some(extensions) = cert.tbs_certificate.extensions.as_ref() else {
        return Ok(false);
    };
    for ext in extensions {
        if ext.extn_id.to_string() == OID_BASIC_CONSTRAINTS {
            let bc = BasicConstraints::from_der(ext.extn_value.as_bytes())
                .map_err(|e| format!("BasicConstraints does not parse: {e}"))?;
            return Ok(bc.ca);
        }
    }
    Ok(false)
}

// ──────────────────────────── syslog relay ────────────────────────────

/// Serve one `com.apple.syslog_relay` connection: write the scripted
/// lines, each framed `<line>\n\x00` (the delimiter the real relay
/// uses), then drop the socket so the client's tail sees EOF and
/// exits. Half the lines go out in one write, the rest in a second,
/// so a client that splits only on read boundaries still gets every
/// line — the framing is the client's job to reassemble.
async fn serve_syslog<S>(mut stream: S, state: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let lines = state.syslog_lines.clone();
    let mid = lines.len() / 2;
    for chunk in [&lines[..mid], &lines[mid..]] {
        if chunk.is_empty() {
            continue;
        }
        let mut bytes = Vec::new();
        for line in chunk.iter() {
            bytes.extend_from_slice(line.as_bytes());
            bytes.extend_from_slice(b"\n\x00");
        }
        if stream.write_all(&bytes).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
    }
    // Dropping the stream here is the EOF the tail exits on.
}

// ──────────────────────────── AFC ────────────────────────────

/// AFC packet magic ("CFA6LPAA"), mirrored from the crate — the
/// bench duplicated the framing because it cannot import the
/// binary's codec (same reason the pair-chain tests duplicate the
/// cert builder).
const AFC_MAGIC: u64 = 0x4141_504c_3641_4643;
const AFC_HEADER_LEN: usize = 40;
const AFC_OP_STATUS: u64 = 0x01;
const AFC_OP_DATA: u64 = 0x02;
const AFC_OP_READ_DIR: u64 = 0x03;
const AFC_OP_GET_FILE_INFO: u64 = 0x0a;

/// Serve one `com.apple.afc` connection from the scripted tree.
/// `ReadDir` answers the entry names NUL-joined (`.`/`..` first, as
/// a real device does); `GetFileInfo` answers the key/value payload
/// for the entry, or `ObjectNotFound` (code 8) for a path the tree
/// does not carry — the same failure shape a missing file produces.
async fn serve_afc<S>(mut stream: S, state: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn afc_packet(opcode: u64, num: u64, header_payload: &[u8], payload: &[u8]) -> Vec<u8> {
        let total = (AFC_HEADER_LEN + header_payload.len() + payload.len()) as u64;
        let mut out = Vec::with_capacity(total as usize);
        out.extend_from_slice(&AFC_MAGIC.to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&(AFC_HEADER_LEN as u64 + header_payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&num.to_le_bytes());
        out.extend_from_slice(&opcode.to_le_bytes());
        out.extend_from_slice(header_payload);
        out.extend_from_slice(payload);
        out
    }

    fn status_packet(num: u64, code: u64) -> Vec<u8> {
        afc_packet(AFC_OP_STATUS, num, &code.to_le_bytes(), b"")
    }

    loop {
        let mut header = [0u8; AFC_HEADER_LEN];
        if stream.read_exact(&mut header).await.is_err() {
            return;
        }
        let u64_at = |off: usize| u64::from_le_bytes(header[off..off + 8].try_into().unwrap());
        let entire_len = u64_at(8) as usize;
        let header_len = u64_at(16) as usize;
        let num = u64_at(24);
        let opcode = u64_at(32);
        if entire_len < AFC_HEADER_LEN || header_len < AFC_HEADER_LEN || header_len > entire_len {
            return;
        }
        let mut rest = vec![0u8; entire_len - AFC_HEADER_LEN];
        if stream.read_exact(&mut rest).await.is_err() {
            return;
        }
        let path = String::from_utf8_lossy(&rest[..header_len - AFC_HEADER_LEN]).into_owned();
        state
            .afc_seen
            .lock()
            .unwrap()
            .push(format!("{opcode}:{path}"));

        let reply = match opcode {
            AFC_OP_READ_DIR => match state.afc_tree.get(&path) {
                Some(entries) => {
                    let mut payload = Vec::new();
                    for n in [".", ".."] {
                        payload.extend_from_slice(n.as_bytes());
                        payload.push(0);
                    }
                    for (name, _, _) in entries {
                        payload.extend_from_slice(name.as_bytes());
                        payload.push(0);
                    }
                    afc_packet(AFC_OP_DATA, num, b"", &payload)
                }
                None => status_packet(num, 8),
            },
            AFC_OP_GET_FILE_INFO => {
                // The entry is addressed by its full path; find it in
                // its parent's listing.
                let (parent, name) = match path.rsplit_once('/') {
                    Some(("", n)) => ("/".to_string(), n.to_string()),
                    Some((p, n)) => (p.to_string(), n.to_string()),
                    None => (String::new(), path.clone()),
                };
                match state
                    .afc_tree
                    .get(&parent)
                    .and_then(|es| es.iter().find(|(n, _, _)| *n == name))
                {
                    Some((_, kind, size)) => {
                        let mut payload = Vec::new();
                        let mut kv = |k: &str, v: &str| {
                            payload.extend_from_slice(k.as_bytes());
                            payload.push(0);
                            payload.extend_from_slice(v.as_bytes());
                            payload.push(0);
                        };
                        kv("st_size", &size.map(|s| s.to_string()).unwrap_or_default());
                        kv("st_blocks", "0");
                        kv("st_birthtime", "0");
                        kv("st_mtime", "0");
                        kv("st_nlink", "1");
                        kv("st_ifmt", kind);
                        afc_packet(AFC_OP_DATA, num, b"", &payload)
                    }
                    None => status_packet(num, 8),
                }
            }
            _ => status_packet(num, 8),
        };
        if stream.write_all(&reply).await.is_err() {
            return;
        }
        let _ = stream.flush().await;
    }
}

// ──────────────────────────── MCInstall ────────────────────────────

/// Serve one `com.apple.mobile.MCInstall` connection: the service
/// port `StartService` handed out.
async fn serve_mcinstall<S>(stream: S, state: Arc<Shared>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut io = DevStream::Plain(stream);
    loop {
        let Some(dict) = io.read_frame().await else {
            return;
        };
        let request = dict
            .get("RequestType")
            .and_then(Value::as_string)
            .unwrap_or_default()
            .to_string();
        state.mcinstall_seen.lock().unwrap().push(request.clone());

        let reply = match request.as_str() {
            "GetCloudConfiguration" => {
                let config = state.cloud_config.lock().unwrap().clone();
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                if let Some(config) = config {
                    reply.insert("CloudConfiguration".into(), Value::Dictionary(config));
                }
                reply
            }
            "SetCloudConfiguration" => {
                let config = dict
                    .get("CloudConfiguration")
                    .and_then(Value::as_dictionary)
                    .cloned();
                if let Some(config) = &config {
                    state
                        .cloud_configs_seen
                        .lock()
                        .unwrap()
                        .push(config.clone());
                }
                let mut slot = state.cloud_config.lock().unwrap();
                if slot.is_some() {
                    // A real supervised device refuses a second config
                    // with MCInstall error 14002; the app answers by
                    // re-reading and comparing (the re-enroll path).
                    let mut chain = Vec::new();
                    let mut entry = Dictionary::new();
                    entry.insert("ErrorCode".into(), Value::Integer(14_002.into()));
                    entry.insert(
                        "ErrorDomain".into(),
                        Value::String("MCInstallErrorDomain".into()),
                    );
                    entry.insert(
                        "ErrorDescription".into(),
                        Value::String("MDM cloud configuration already present".into()),
                    );
                    chain.push(Value::Dictionary(entry));
                    let mut reply = Dictionary::new();
                    reply.insert("Status".into(), Value::String("Error".into()));
                    reply.insert("ErrorChain".into(), Value::Array(chain));
                    reply
                } else {
                    *slot = config;
                    drop(slot);
                    state.supervised.store(true, Ordering::Release);
                    let mut reply = Dictionary::new();
                    reply.insert("Status".into(), Value::String("Acknowledged".into()));
                    reply
                }
            }
            "Escalate" => {
                if let Some(cert) = dict.get("SupervisorCertificate").and_then(Value::as_data) {
                    state.escalate_certs.lock().unwrap().push(cert.to_vec());
                }
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                reply.insert("Challenge".into(), Value::Data(random_bytes()));
                reply
            }
            "EscalateResponse" => {
                if let Some(signed) = dict.get("SignedRequest").and_then(Value::as_data) {
                    state.signed_requests.lock().unwrap().push(signed.to_vec());
                }
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                reply
            }
            "ProceedWithKeybagMigration" => {
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                reply
            }
            "InstallProfileSilent" | "InstallProfile" => {
                if let Some(payload) = dict.get("Payload").and_then(Value::as_data) {
                    state
                        .profile_payloads
                        .lock()
                        .unwrap()
                        .push(payload.to_vec());
                }
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                reply
            }
            "EraseDevice" => {
                state.erased.store(true, Ordering::Release);
                state.supervised.store(false, Ordering::Release);
                *state.cloud_config.lock().unwrap() = None;
                state.profile_payloads.lock().unwrap().clear();
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                reply
            }
            _ => {
                // Unknown requests are acknowledged so an unknown caller
                // sees a protocol-level answer rather than a hang.
                let mut reply = Dictionary::new();
                reply.insert("Status".into(), Value::String("Acknowledged".into()));
                reply
            }
        };
        if io.write_frame(reply).await.is_err() {
            return;
        }
    }
}

/// 32 bytes of randomness (two v4 UUIDs): enough to stand in for an
/// escrow bag or an escalation challenge.
fn random_bytes() -> Vec<u8> {
    let a = uuid::Uuid::new_v4();
    let b = uuid::Uuid::new_v4();
    let mut out = Vec::with_capacity(32);
    out.extend_from_slice(a.as_bytes());
    out.extend_from_slice(b.as_bytes());
    out
}

/// The pair-chain verifier's own tests: each failure shape this repo
/// has already hit on hardware, plus the good chain. Built with the same
/// `x509_cert_02` builder machinery `pairing_certs` signs with, because
/// the bench test target cannot import the binary's modules — the
/// duplication is the price of testing the oracle itself.
#[cfg(test)]
mod chain_tests {
    use super::*;
    use rsa::pkcs1::EncodeRsaPublicKey;
    use rsa::pkcs1v15::SigningKey;
    use x509_cert_02::builder::{Builder, CertificateBuilder, Profile};
    use x509_cert_02::der::asn1::GeneralizedTime;
    use x509_cert_02::der::EncodePem;
    use x509_cert_02::name::Name;
    use x509_cert_02::serial_number::SerialNumber;
    use x509_cert_02::spki::SubjectPublicKeyInfoOwned;
    use x509_cert_02::time::{Time, Validity};

    fn rsa_key() -> RsaPrivateKey {
        RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 1024).expect("test key")
    }

    /// A PKCS#1 PEM public key, the form lockdownd hands out as
    /// `DevicePublicKey`.
    fn public_pem(key: &RsaPrivateKey) -> Vec<u8> {
        RsaPublicKey::from(key)
            .to_pkcs1_pem(LineEnding::LF)
            .expect("PKCS#1 PEM")
            .into_bytes()
    }

    fn spki_of(key: &RsaPrivateKey) -> SubjectPublicKeyInfoOwned {
        SubjectPublicKeyInfoOwned::from_key(RsaPublicKey::from(key)).expect("SPKI")
    }

    fn validity() -> Validity {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock post-epoch");
        let time = |offset: std::time::Duration| {
            Time::GeneralTime(GeneralizedTime::from_unix_duration(now + offset).expect("time"))
        };
        Validity {
            not_before: time(std::time::Duration::ZERO),
            not_after: time(std::time::Duration::from_secs(10 * 365 * 86_400)),
        }
    }

    /// Build + sign one certificate, PEM-encoded.
    fn sign_cert(
        profile: Profile,
        signing_key: &RsaPrivateKey,
        subject: &RsaPrivateKey,
    ) -> Vec<u8> {
        let serial = SerialNumber::new(&[0x01]).expect("serial");
        let signer = SigningKey::<Sha256>::new(signing_key.clone());
        let cert = CertificateBuilder::new(
            profile,
            serial,
            validity(),
            Name::default(),
            spki_of(subject),
            &signer,
        )
        .expect("builder")
        .build()
        .expect("signed cert");
        cert.to_pem(LineEnding::LF).expect("PEM").into_bytes()
    }

    fn record(root: &[u8], host: &[u8], device: &[u8]) -> Dictionary {
        let mut record = Dictionary::new();
        record.insert("RootCertificate".into(), Value::Data(root.to_vec()));
        record.insert("HostCertificate".into(), Value::Data(host.to_vec()));
        record.insert("DeviceCertificate".into(), Value::Data(device.to_vec()));
        record
    }

    /// A chain with exactly the shape a device requires.
    struct Chain {
        root_key: RsaPrivateKey,
        root: Vec<u8>,
        host: Vec<u8>,
        device: Vec<u8>,
        advertised: Vec<u8>,
    }

    fn good_chain() -> Chain {
        let root_key = rsa_key();
        let host_key = rsa_key();
        let device_key = rsa_key();
        let root = sign_cert(Profile::Root, &root_key, &root_key);
        let leaf = |key: &RsaPrivateKey| {
            sign_cert(
                Profile::Leaf {
                    issuer: Name::default(),
                    enable_key_agreement: false,
                    enable_key_encipherment: true,
                    include_subject_key_identifier: false,
                },
                &root_key,
                key,
            )
        };
        let host = leaf(&host_key);
        let device = leaf(&device_key);
        Chain {
            root_key,
            root,
            host,
            device,
            advertised: public_pem(&device_key),
        }
    }

    #[test]
    fn accepts_the_chain_pairing_certs_produces() {
        let chain = good_chain();
        let verdict = verify_pair_chain(
            &record(&chain.root, &chain.host, &chain.device),
            &chain.advertised,
        );
        assert!(verdict.is_ok(), "a proper chain must verify: {verdict:?}");
    }

    /// The exact idevice-crate bug the real iPad rejected: the host
    /// certificate *was* the root. Signature checks alone cannot catch
    /// a self-signed cert claiming to be a leaf, so the byte check is
    /// explicit.
    #[test]
    fn rejects_the_historical_host_is_root_bug() {
        let chain = good_chain();
        let verdict = verify_pair_chain(
            &record(&chain.root, &chain.root, &chain.device),
            &chain.advertised,
        );
        let reason = verdict.expect_err("host == root must be rejected");
        assert!(
            reason.contains("host certificate is the root"),
            "got: {reason}"
        );
    }

    /// A leaf "signed" by a different key than the root it is claimed
    /// against.
    #[test]
    fn rejects_a_leaf_signed_by_someone_else() {
        let chain = good_chain();
        let imposter_key = rsa_key();
        let forged_host = sign_cert(
            Profile::Leaf {
                issuer: Name::default(),
                enable_key_agreement: false,
                enable_key_encipherment: true,
                include_subject_key_identifier: false,
            },
            &imposter_key,
            &rsa_key(),
        );
        let verdict = verify_pair_chain(
            &record(&chain.root, &forged_host, &chain.device),
            &chain.advertised,
        );
        let reason = verdict.expect_err("a forged leaf must be rejected");
        assert!(
            reason.contains("host certificate is not signed by the root"),
            "got: {reason}"
        );
    }

    /// A leaf marked CA:TRUE — the other half of the idevice-crate bug
    /// (every certificate in that chain was a CA).
    #[test]
    fn rejects_a_ca_leaf() {
        let chain = good_chain();
        // Signed by the real root so the signature checks pass — the CA
        // flag is what must fail.
        let ca_host = sign_cert(
            Profile::SubCA {
                issuer: Name::default(),
                path_len_constraint: None,
            },
            &chain.root_key,
            &rsa_key(),
        );
        let verdict = verify_pair_chain(
            &record(&chain.root, &ca_host, &chain.device),
            &chain.advertised,
        );
        let reason = verdict.expect_err("a CA leaf must be rejected");
        assert!(reason.contains("marked CA:TRUE"), "got: {reason}");
    }

    /// The device leaf must certify *this* device's key — a record about
    /// some other device is not this device's record.
    #[test]
    fn rejects_a_device_leaf_for_someone_elses_key() {
        let chain = good_chain();
        // Properly signed by the root, carrying some *other* device's
        // key: the signature checks pass, the identity check must fail.
        let wrong_device = sign_cert(
            Profile::Leaf {
                issuer: Name::default(),
                enable_key_agreement: false,
                enable_key_encipherment: true,
                include_subject_key_identifier: false,
            },
            &chain.root_key,
            &rsa_key(),
        );
        let verdict = verify_pair_chain(
            &record(&chain.root, &chain.host, &wrong_device),
            &chain.advertised,
        );
        let reason = verdict.expect_err("a device leaf for another key must be rejected");
        assert!(
            reason.contains("does not carry the key the device advertised"),
            "got: {reason}"
        );
    }
}
