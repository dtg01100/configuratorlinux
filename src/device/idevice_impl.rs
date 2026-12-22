/// Production `Idevice` impl backed by `idevice::usbmuxd`.
///
/// Enumeration is usbmuxd-only (no auth). `lockdown` opens a lockdownd
/// session against a paired device: resolve the usbmux device id, build a
/// `UsbmuxdProvider`, connect, then `start_session` with the pair record
/// usbmuxd owns. The trust handshake that *creates* that record lives in
/// `pairing.rs`.
use std::sync::Arc;

use async_trait::async_trait;
use idevice::pairing_file::PairingFile;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::services::lockdown::LockdownClient;
use idevice::IdeviceService;

use crate::device::activation::ActivationError;
use crate::device::idevice_trait::{
    AsyncLockdown, DeviceError, Idevice, LockdownHandle, UsbmuxdClient, UsbmuxdDeviceRecord,
};
use crate::device::list::REFUSED_SESSION;
use crate::device::mobile_config::{AsyncReadWrite, MobileConfigService, MobileConfigServiceLike};

/// usbmuxd connection tag. Must match the one `pairing.rs` uses so both
/// paths talk to the same daemon the same way.
const USBMUXD_TAG: u32 = 1;

/// The label we present to `lockdownd`. Informational — the device echoes
/// it into its own logs and the pair record.
const LOCKDOWN_LABEL: &str = "configuratorlinux";

/// Production Idevice. Holds a single usbmuxd connection.
pub struct ProdIdevice {
    addr: idevice::usbmuxd::UsbmuxdAddr,
    inner: Arc<ProdUsbmuxdClient>,
}

impl ProdIdevice {
    pub fn new() -> Self {
        // `Default` is platform-correct: Unix socket on Unix, localhost:27015
        // on Windows. Naming `UsbmuxdAddr::UnixSocket` here did not compile on
        // Windows, where that variant is cfg'd out.
        Self::with_addr(idevice::usbmuxd::UsbmuxdAddr::from_env_var().unwrap_or_default())
    }

    pub fn with_addr(addr: idevice::usbmuxd::UsbmuxdAddr) -> Self {
        let inner = Arc::new(ProdUsbmuxdClient::new(addr.clone()));
        Self { addr, inner }
    }
}

impl Default for ProdIdevice {
    fn default() -> Self {
        Self::new()
    }
}

impl Idevice for ProdIdevice {
    fn usbmuxd(&self) -> &dyn UsbmuxdClient {
        self.inner.as_ref()
    }

    /// Open a lockdownd session against `udid`.
    ///
    /// The returned handle is a live `LockdownClient` with an established
    /// session — callers can read values straight away. Three failure
    /// modes are worth distinguishing, because the UI reports each one
    /// differently:
    ///
    /// * usbmuxd unreachable → [`DeviceError::UsbmuxdUnavailable`]
    /// * the daemon's socket is not ours to open → [`DeviceError::PermissionDenied`]
    /// * the UDID isn't attached → [`DeviceError::DeviceNotFound`]
    /// * no pair record for it → [`DeviceError::NotPaired`] (the device
    ///   is present but the trust handshake has never completed)
    /// * anything else from `lockdownd` → [`DeviceError::Lockdown`]
    fn lockdown(&self, udid: &str) -> Result<LockdownHandle, DeviceError> {
        // `lockdown()` is called both from plain sync code and from
        // inside a runtime (`enroll status` does
        // `rt.block_on(async { dev.lockdown() })`), where building a
        // runtime and blocking on it panics with "Cannot start a runtime
        // from within a runtime". Dialling from a dedicated thread works
        // for both, and the runtime it creates outlives that thread
        // because the handle owns it.
        let udid = udid.to_string();
        self.blocking_on_a_thread(move |device| device.open_session(&udid))
    }

    /// Read lockdown values from a device that may refuse a session.
    ///
    /// A session failure — stale pair record, locked screen, setup wizard
    /// — does not stop lockdownd from answering plain `get_value` calls:
    /// the 2026-10-22 hardware session read `BoardId` and
    /// `HardwarePlatform` from an iPad7,11 whose session could not be
    /// started.
    ///
    /// So: try the session first, and if it is refused, read the values
    /// anyway. Keys the device does not answer are left out of the
    /// result rather than failing the whole read.
    fn lockdown_values(
        &self,
        udid: &str,
        keys: &[&str],
    ) -> Result<std::collections::HashMap<String, plist::Value>, DeviceError> {
        let owned_udid = udid.to_string();
        let owned_keys: Vec<String> = keys.iter().map(|k| (*k).to_string()).collect();
        self.blocking_on_a_thread(move |device| device.read_values_direct(&owned_udid, &owned_keys))
    }
}

impl ProdIdevice {
    /// Run `f` on a dedicated thread and wait for it.
    ///
    /// Every session entry point builds and blocks on its own runtime, so
    /// it cannot run on a thread that is already driving one. Doing the
    /// blocking work elsewhere keeps a single code path for sync callers
    /// and for callers already inside `block_on`.
    fn blocking_on_a_thread<T, F>(&self, f: F) -> Result<T, DeviceError>
    where
        T: Send + 'static,
        F: FnOnce(ProdIdevice) -> Result<T, DeviceError> + Send + 'static,
    {
        let device = ProdIdevice::with_addr(self.addr.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("lockdown-session".into())
            .spawn(move || {
                let _ = tx.send(f(device));
            })
            .map_err(DeviceError::Io)?;
        rx.recv()
            .map_err(|_| DeviceError::Lockdown("the lockdown session thread died".into()))?
    }

    /// Open a session and hand back a handle that owns the runtime which
    /// established it.
    ///
    /// A tokio I/O resource belongs to the reactor that created it:
    /// driving the session's TLS socket from a different runtime fails
    /// with "a Tokio 1.x context was found, but it is being shutdown".
    /// So the runtime that dials the device lives as long as the handle,
    /// and every request is spawned onto it — see [`ProdLockdown`].
    /// Multi-threaded (one worker) rather than current_thread because
    /// requests are spawned onto it from *other* runtimes, which a
    /// current_thread runtime would never drive.
    fn open_session(&self, udid: &str) -> Result<LockdownHandle, DeviceError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("lockdown")
            .build()
            .map_err(DeviceError::Io)?;
        let (client, provider, legacy) =
            runtime.block_on(self.lockdown_async_with_provider(udid))?;
        Ok(LockdownHandle::new(Arc::new(ProdLockdown::new(
            client, runtime, provider, legacy,
        ))))
    }

    /// The one-shot value read: connect, try a session, read, done.
    fn read_values_direct(
        &self,
        udid: &str,
        keys: &[String],
    ) -> Result<std::collections::HashMap<String, plist::Value>, DeviceError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(DeviceError::Io)?;
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        rt.block_on(self.lockdown_values_async(udid, &keys))
    }
    /// Dial lockdownd for a device already listed by usbmuxd. Requires no
    /// pair record: lockdownd answers `get_value` without a session, and
    /// only `start_session` needs the record.
    async fn connect_lockdown(
        &self,
        udid: &str,
    ) -> Result<(LockdownClient, UsbmuxdProvider), DeviceError> {
        let mut conn = self
            .addr
            .connect(USBMUXD_TAG)
            .await
            .map_err(map_daemon_error)?;

        // Resolve the usbmux device id. A UDID usbmux doesn't know about
        // is a genuinely-absent device, which callers render differently
        // from a device that is present but unusable.
        let device_id = conn
            .get_devices()
            .await
            .map_err(map_daemon_error)?
            .iter()
            .find(|d| d.udid == udid)
            .map(|d| d.device_id)
            .ok_or_else(|| DeviceError::DeviceNotFound(udid.to_string()))?;

        let provider = UsbmuxdProvider {
            addr: self.addr.clone(),
            tag: USBMUXD_TAG,
            udid: udid.to_string(),
            device_id,
            label: LOCKDOWN_LABEL.to_string(),
        };

        let client = LockdownClient::connect(&provider)
            .await
            .map_err(|e| map_lockdown_error(e, udid))?;
        Ok((client, provider))
    }

    /// Read the pair record for `udid` from usbmuxd.
    async fn pair_record(&self, udid: &str) -> Result<PairingFile, DeviceError> {
        let mut conn = self
            .addr
            .connect(USBMUXD_TAG)
            .await
            .map_err(map_daemon_error)?;
        // A missing pair record is the "device present, never trusted"
        // case, classified by construction: the device is known attached
        // (its mux id resolved above), so a pair-record read that won't
        // yield a usable record means this host has none to offer a
        // session — whatever wording the daemon used.
        conn.get_pair_record(udid)
            .await
            .map_err(|e| map_pair_record_error(e, udid))
    }

    /// [`ProdIdevice::connect_lockdown`] plus the provider it dialled
    /// through, which a caller needs to reach a *service* port on the same
    /// device after `start_service`.
    async fn connect_client_with_provider(
        &self,
        udid: &str,
    ) -> Result<(LockdownClient, PairingFile, UsbmuxdProvider), DeviceError> {
        let (client, provider) = self.connect_lockdown(udid).await?;
        let pair_record = self.pair_record(udid).await?;
        Ok((client, pair_record, provider))
    }

    /// Like [`ProdIdevice::connect_client`], but keeps the provider and the
    /// `legacy` answer so a started service can be dialled later.
    async fn lockdown_async_with_provider(
        &self,
        udid: &str,
    ) -> Result<(LockdownClient, UsbmuxdProvider, bool), DeviceError> {
        let (mut client, pair_record, provider) = self.connect_client_with_provider(udid).await?;

        // `LockdownClient::start_session` returns `Result<bool>` where the
        // bool is *`legacy`* — whether the device needs pre-TLS SSL — not
        // success. Reading it as success makes every modern device look
        // like it refused its session (`false` = not legacy), which is
        // exactly what happened until this was caught against a real
        // iPad7,11 on 18.3.2. Success is `Ok(_)`; failure is `Err`.
        let legacy = client
            .start_session(&pair_record)
            .await
            .map_err(|e| map_session_error(e, udid))?;

        Ok((client, provider, legacy))
    }

    /// Read values, tolerating a device that refuses the session.
    ///
    /// The session is attempted first. If it is refused — the locked /
    /// setup-screen case — the values are read anyway, because
    /// lockdownd answers `get_value` on such a device. Verified on the
    /// real iPad7,11 (2026-10-22): `BoardId` and `HardwarePlatform`
    /// came back from a device whose `start_session` returned false.
    ///
    /// Keys that fail are simply absent from the result. A device that
    /// answers none of them yields an empty map, not an error — the
    /// caller decides whether an empty answer is fatal.
    async fn lockdown_values_async(
        &self,
        udid: &str,
        keys: &[&str],
    ) -> Result<std::collections::HashMap<String, plist::Value>, DeviceError> {
        // No pair-record requirement here: lockdownd answers `get_value`
        // without a session, so a never-paired device can still report
        // BoardId/HardwarePlatform.
        let (mut client, _provider) = self.connect_lockdown(udid).await?;

        // A session failure is not fatal here — see
        // `session_failure_is_fatal`. (`Ok(false)` is *not* a failure:
        // that bool is `legacy`. Only `Err` is.)
        match self.pair_record(udid).await {
            Ok(pair_record) => {
                if let Err(e) = client.start_session(&pair_record).await {
                    tracing::debug!("{udid}: no lockdown session ({e}) — reading values anyway");
                }
            }
            Err(DeviceError::NotPaired(_)) => {
                tracing::debug!("{udid}: no pair record — reading values without a session");
            }
            Err(e) => return Err(e),
        }

        let mut out = std::collections::HashMap::new();
        for key in keys {
            match client.get_value(Some(key), None).await {
                Ok(v) => {
                    out.insert((*key).to_string(), v);
                }
                Err(e) => {
                    tracing::debug!("{udid}: {key} unreadable: {e}");
                }
            }
        }
        Ok(out)
    }
}

/// A live lockdownd session. Cheap to share (`LockdownHandle` holds an
/// `Arc`), so concurrent readers of the same device share one session.
///
/// Owns the tokio runtime that established the session as well as the
/// client. A tokio I/O resource belongs to the reactor that created it:
/// dropping that runtime leaves the TLS socket registered with a dead
/// driver, and the next read fails with "a Tokio 1.x context was found,
/// but it is being shutdown" — which is what callers see when they build
/// the session in one `block_on` and read in another. Every request is
/// therefore spawned onto this runtime rather than run on the caller's.
pub struct ProdLockdown {
    client: Arc<tokio::sync::Mutex<LockdownClient>>,
    runtime: Arc<BackgroundRuntime>,
    /// Kept so a started service can be dialled: `start_service` hands
    /// back a port, and only the provider knows how to reach that port on
    /// this specific device.
    provider: Arc<UsbmuxdProvider>,
    /// `start_session`'s `legacy` answer, needed again if a service asks
    /// for TLS.
    legacy: bool,
    /// The open syslog relay stream and its read buffer, once tailed.
    /// The relay is a long-lived byte stream (no framing beyond the
    /// per-line `\n\x00`), so the buffer lives here across
    /// `syslog_next_line` calls rather than per call.
    syslog: Arc<tokio::sync::Mutex<SyslogStream>>,
}

impl ProdLockdown {
    pub fn new(
        client: LockdownClient,
        runtime: tokio::runtime::Runtime,
        provider: UsbmuxdProvider,
        legacy: bool,
    ) -> Self {
        Self {
            client: Arc::new(tokio::sync::Mutex::new(client)),
            runtime: Arc::new(BackgroundRuntime::new(runtime)),
            provider: Arc::new(provider),
            legacy,
            syslog: Arc::new(tokio::sync::Mutex::new(SyslogStream::default())),
        }
    }

    /// Open a raw lockdown service stream. MCInstall and mobileactivationd
    /// share the same StartService/dial/TLS path; only the plist client on
    /// top differs. Keeping the transport here means both speak to the same
    /// device session and neither can silently use a different legacy flag.
    async fn connect_service_stream(
        &self,
        name: &str,
    ) -> Result<Box<dyn AsyncReadWrite>, DeviceError> {
        let client = self.client.clone();
        let provider = self.provider.clone();
        let legacy = self.legacy;
        let name = name.to_string();
        self.runtime
            .get()
            .spawn(async move {
                let (port, ssl) = {
                    let mut client = client.lock().await;
                    client
                        .start_service(&name)
                        .await
                        .map_err(|e| map_lockdown_error(e, &provider.udid))?
                };

                let mut idevice = provider
                    .connect(port)
                    .await
                    .map_err(|e| DeviceError::Lockdown(format_error(&e)))?;

                if ssl {
                    let pair = provider
                        .get_pairing_file()
                        .await
                        .map_err(|e| DeviceError::Lockdown(format_error(&e)))?;
                    idevice
                        .start_session(&pair, legacy)
                        .await
                        .map_err(|e| DeviceError::Lockdown(format_error(&e)))?;
                }

                let socket = idevice.get_socket().ok_or_else(|| {
                    DeviceError::Lockdown(
                        "service socket already consumed by the device connection".into(),
                    )
                })?;
                Ok(Box::new(ServiceStream(socket)) as Box<dyn AsyncReadWrite>)
            })
            .await
            .map_err(|e| DeviceError::Lockdown(format!("start_service task failed: {e}")))?
    }
}

/// The open syslog relay: the service socket plus the bytes not yet
/// split into lines. `next_line()` pulls one complete line at a time
/// (see [`crate::device::syslog::split_syslog_lines`]); the socket is
/// opened lazily on the first call, so a handle that never tails
/// syslog never dials the relay.
#[derive(Default)]
struct SyslogStream {
    stream: Option<Box<dyn AsyncReadWrite>>,
    pending: Vec<u8>,
    queued: std::collections::VecDeque<String>,
}

impl SyslogStream {
    /// Pull the next complete line, reading more bytes as needed.
    /// `Ok(None)` = EOF (the device dropped the relay).
    async fn next_line(&mut self) -> Result<Option<String>, DeviceError> {
        use tokio::io::AsyncReadExt;
        loop {
            if let Some(line) = self.queued.pop_front() {
                return Ok(Some(line));
            }
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| DeviceError::Syslog("syslog stream was not opened".into()))?;
            let mut buf = [0u8; 8192];
            let n = stream
                .read(&mut buf)
                .await
                .map_err(|e| DeviceError::Syslog(format!("syslog read failed: {e}")))?;
            if n == 0 {
                return Ok(None);
            }
            let (lines, leftover) =
                crate::device::syslog::split_syslog_lines(&buf[..n], &self.pending);
            self.pending = leftover;
            self.queued.extend(lines);
        }
    }
}

/// Join `dir` and `name` for an AFC child lookup. AFC paths are
/// `/`-separated regardless of the host OS; a trailing slash on
/// `dir` does not double.
fn join_afc_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Adapts an `idevice` service socket to the `AsyncRead + AsyncWrite`
/// bound [`MobileConfigService`] takes.
///
/// `idevice::ReadWrite` already implies both, but a `Box<dyn ReadWrite>`
/// cannot be coerced into `Box<dyn AsyncReadWrite + Send + Unpin>`: the
/// blanketed subtrait object needs a concrete implementor at the coercion
/// site. Forwarding through a named type gives it one. `Debug` is
/// forwarded too, because `ReadWrite` requires it.
struct ServiceStream(Box<dyn idevice::ReadWrite>);

impl std::fmt::Debug for ServiceStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceStream").finish_non_exhaustive()
    }
}

impl tokio::io::AsyncRead for ServiceStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for ServiceStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// A runtime that tears down without blocking.
///
/// Dropping a `Runtime` normally joins its worker threads, and doing that
/// from inside an async context panics ("Cannot drop a runtime in a
/// context where blocking is not allowed") — which is exactly where
/// `enroll status` drops the handle, inside its own `block_on`.
/// `shutdown_background` does not block, and by the time the handle is
/// gone the session socket no longer carries anything worth waiting for.
struct BackgroundRuntime(Option<tokio::runtime::Runtime>);

impl BackgroundRuntime {
    fn new(runtime: tokio::runtime::Runtime) -> Self {
        Self(Some(runtime))
    }

    fn get(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().expect("runtime is only taken on drop")
    }
}

impl Drop for BackgroundRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// Render an `idevice` error with its cause chain.
///
/// `Display` stops at the outer variant — "device socket io failed" with
/// no hint of what the socket actually said. The cause is usually the
/// whole story ("a Tokio 1.x context ... is being shutdown"), so keep it.
fn format_error(e: &idevice::IdeviceError) -> String {
    use std::error::Error as _;
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(&format!(": {s}"));
        source = s.source();
    }
    out
}

#[async_trait]
impl AsyncLockdown for ProdLockdown {
    async fn get_value(&self, key: &str) -> Result<plist::Value, DeviceError> {
        let client = self.client.clone();
        let key = key.to_string();
        self.runtime
            .get()
            .spawn(async move {
                let mut client = client.lock().await;
                client.get_value(Some(&key), None).await.map_err(|e| {
                    use idevice::IdeviceError as E;
                    // lockdownd answers a missing or prohibited key with a
                    // plain protocol reply; everything else is a real fault.
                    match &e {
                        E::GetProhibited => DeviceError::MissingKey(key.clone()),
                        E::UnexpectedResponse(msg) if msg.contains("missing Value") => {
                            DeviceError::MissingKey(key.clone())
                        }
                        _ => DeviceError::Lockdown(format_error(&e)),
                    }
                })
            })
            .await
            .map_err(|e| DeviceError::Lockdown(format!("lockdown task failed: {e}")))?
    }

    /// Ask lockdownd to start `name` and hand back a client for it.
    ///
    /// `LockdownClient::start_service` only answers with a *port*; the
    /// stream itself is dialled separately through the usbmuxd provider.
    /// `Idevice::get_socket` then hands us the raw `AsyncRead + AsyncWrite`
    /// that [`MobileConfigService`] wraps. The `ssl` flag in the reply is
    /// false over USB, but when a device does ask for it the service socket
    /// needs the same session handshake the lockdown socket has
    /// (`idevice`'s own `crashreportcopymover` does exactly this), so that
    /// branch is handled rather than assumed away.
    ///
    /// Everything runs on the handle's own runtime: the `LockdownClient`
    /// and the new socket both belong to that reactor, and driving them
    /// from a caller's runtime would strand the socket on a dead driver.
    async fn start_service(
        &self,
        name: &str,
    ) -> Result<Box<dyn MobileConfigServiceLike>, DeviceError> {
        let stream = self.connect_service_stream(name).await?;
        Ok(Box::new(MobileConfigService::new(stream)))
    }

    /// Tail the syslog relay over the service socket opened by
    /// `connect_service_stream(Syslog)`. The stream dial is spawned on
    /// the handle's own runtime like every other service socket (it
    /// belongs to that reactor); the per-line reads run on the
    /// caller's runtime over the resulting `AsyncReadWrite` box, the
    /// same split `MobileConfigService` relies on.
    async fn syslog_next_line(&self) -> Result<Option<String>, DeviceError> {
        // Open the relay on first use: StartService + dial, on the
        // handle's runtime, exactly like an MCInstall service.
        let mut guard = self.syslog.lock().await;
        if guard.stream.is_none() {
            let stream = self
                .connect_service_stream(crate::device::syslog::SERVICE_NAME)
                .await?;
            guard.stream = Some(stream);
        }
        guard.next_line().await
    }

    /// List one AFC directory level. The connection is dialed per
    /// call (a fresh StartService each time, like `start_service`):
    /// a listing is a short burst of request/response pairs, not a
    /// long-lived stream, so there is no held socket to leak when a
    /// walk is abandoned halfway.
    async fn afc_list(&self, path: &str) -> Result<Vec<crate::device::afc::AfcEntry>, DeviceError> {
        use crate::device::afc::{self, AfcEntry};
        let mut stream = self.connect_service_stream(afc::SERVICE_NAME).await?;

        // Names first, then one stat per entry. A failed stat leaves
        // the entry with its bare name (kind/size unknown) — a thin
        // stat must not fail the whole listing.
        let names_resp = afc::exchange(&mut stream, afc::OP_READ_DIR, 0, path.as_bytes())
            .await
            .map_err(|e| DeviceError::Afc(e.to_string()))?;
        let names = afc::split_nul(&names_resp.payload);

        let mut infos: Vec<Option<AfcEntry>> = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            if name == "." || name == ".." {
                infos.push(None);
                continue;
            }
            let child = join_afc_path(path, name);
            match afc::exchange(
                &mut stream,
                afc::OP_GET_FILE_INFO,
                (i + 1) as u64,
                child.as_bytes(),
            )
            .await
            {
                Ok(resp) => {
                    let mut entry = afc::entry_from_info(&child, &resp.payload);
                    entry.name = name.clone();
                    infos.push(Some(entry));
                }
                Err(afc::AfcExchangeError::Status(_)) => infos.push(None),
                Err(e) => return Err(DeviceError::Afc(e.to_string())),
            }
        }
        Ok(afc::entries_from_names(&names, &infos))
    }

    /// Send the lockdown `EnterRecovery` request and wait for the
    /// acknowledgement echo. The device reboots into recovery right
    /// after acking, so the ack is the last thing read — there is no
    /// post-reboot confirmation on this session to wait for.
    async fn enter_recovery(&self) -> Result<(), DeviceError> {
        let client = self.client.clone();
        self.runtime
            .get()
            .spawn(async move {
                let mut client = client.lock().await;
                client
                    .enter_recovery()
                    .await
                    .map_err(|e| DeviceError::Lockdown(format_error(&e)))
            })
            .await
            .map_err(|e| DeviceError::Lockdown(format!("enter_recovery task failed: {e}")))?
    }

    async fn ensure_activated(&self) -> Result<bool, DeviceError> {
        let server = crate::device::activation::AppleActivationServer::try_new()
            .map_err(DeviceError::from)?;
        crate::device::activation::ensure_activated(self, &server)
            .await
            .map_err(DeviceError::from)
    }
}

#[async_trait]
impl crate::device::activation::ActivationTransport for ProdLockdown {
    async fn get_value(&self, key: &str) -> Result<plist::Value, ActivationError> {
        AsyncLockdown::get_value(self, key)
            .await
            .map_err(|e| ActivationError::Protocol(e.to_string()))
    }

    async fn set_value(&self, key: &str, value: plist::Value) -> Result<(), ActivationError> {
        let client = self.client.clone();
        let key = key.to_string();
        self.runtime
            .get()
            .spawn(async move {
                client
                    .lock()
                    .await
                    .set_value(key, value, None)
                    .await
                    .map_err(|e| ActivationError::Protocol(format_error(&e)))
            })
            .await
            .map_err(|e| ActivationError::Protocol(format!("activation write task failed: {e}")))?
    }

    async fn command(
        &self,
        request: plist::Dictionary,
    ) -> Result<plist::Dictionary, ActivationError> {
        let stream = self
            .connect_service_stream(crate::device::activation::SERVICE_NAME)
            .await
            .map_err(|e| ActivationError::Protocol(e.to_string()))?;
        crate::device::activation::exchange_plist(stream, request).await
    }
}

/// Map a `start_session` failure onto [`DeviceError`].
///
/// A session failure is nearly always the operator's to fix: the device
/// is locked, or this host's pair record is stale (the device forgot
/// it). Both arrive here as errors. The stale-record case must stay
/// distinguishable from "locked", because the fix is Pair, not unlocking
/// — so `not paired` shapes keep going through
/// [`map_lockdown_error`] and everything else becomes
/// [`DeviceError::SessionRefused`], which the state column renders as
/// `locked` by variant rather than by reading the message.
fn map_session_error(e: idevice::IdeviceError, udid: &str) -> DeviceError {
    match map_lockdown_error(e, udid) {
        mapped @ (DeviceError::NotPaired(_) | DeviceError::DeviceNotFound(_)) => mapped,
        mapped @ DeviceError::SessionRefused(_) => mapped,
        // A permission problem is about the host, not the device; keep it
        // out of the device-state classification.
        mapped @ DeviceError::PermissionDenied(_) => mapped,
        DeviceError::Lockdown(detail) => {
            DeviceError::SessionRefused(format!("{REFUSED_SESSION} ({detail})"))
        }
        other => other,
    }
}

/// Map an `idevice` error onto [`DeviceError`]. Mirrors `pairing.rs`'s
/// mapping but adds the not-paired case, which is what a device that has
/// never been trusted actually returns.
///
/// usbmuxd answers a `ReadPairRecord` for an unknown UDID with
/// `IdeviceError::UnexpectedResponse("missing PairRecordData…")` rather
/// than a dedicated variant, so the not-paired case is matched on that
/// message shape. The explicit variants are matched first in case a
/// future release names them.
fn map_lockdown_error(e: idevice::IdeviceError, udid: &str) -> DeviceError {
    use idevice::IdeviceError as E;
    match e {
        E::DeviceNotFound | E::NotFound => DeviceError::DeviceNotFound(udid.to_string()),
        // EACCES arrives as `Socket(io::Error)` when the daemon's socket
        // exists but this user may not open it. Diagnosed from the error
        // kind, so the operator is told to fix the socket's ownership
        // instead of being told to start a daemon that is already running.
        E::Socket(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            DeviceError::PermissionDenied(err.to_string())
        }
        // Any `Usbmuxd(..)` error means the daemon answered us, so it is
        // running; only `ConnectionRefused` is about the device, and the
        // rest are protocol-level complaints that belong in the generic
        // bucket rather than in "usbmuxd is not reachable".
        E::Usbmuxd(
            idevice::usbmuxd::errors::UsbmuxdError::ConnectionRefused
            | idevice::usbmuxd::errors::UsbmuxdError::BadDevice,
        ) => DeviceError::RecoveryMode(udid.to_string()),
        E::Usbmuxd(other) => DeviceError::Lockdown(format!("usbmuxd: {other}")),
        E::PasswordProtected | E::DeviceLocked => {
            DeviceError::SessionRefused(REFUSED_SESSION.into())
        }
        E::UserDeniedPairing => DeviceError::PairingRejected,
        // A missing pair record reads as "this device has never trusted
        // this host". Both the `UnexpectedResponse` usbmuxd actually
        // returns and any error mentioning a pair record mean the same
        // thing to an operator: press Pair.
        //
        // NOTE: the pair-record *read* no longer flows through this
        // arm's wording match — see [`map_pair_record_error`], which
        // classifies by construction. These arms remain for the
        // session path, where the device — not usbmuxd — is speaking.
        // A pairing record that names a different host: the device is
        // attached but has never trusted *this* host, so the fix is Pair.
        E::InvalidHostID => DeviceError::NotPaired(udid.to_string()),
        E::UnexpectedResponse(msg) if msg.contains("PairRecordData") => {
            DeviceError::NotPaired(udid.to_string())
        }
        other if other.to_string().to_lowercase().contains("pair record") => {
            DeviceError::NotPaired(udid.to_string())
        }
        other => DeviceError::Lockdown(other.to_string()),
    }
}

/// Classify a failed pair-record read for a device that is known to be
/// attached — by construction, not by message wording.
///
/// `idevice` reports "usbmuxd has no record for this UDID" as a
/// *string* inside `IdeviceError::UnexpectedResponse` and exposes no
/// typed variant, so the old path matched the wording
/// ("…PairRecordData…"). An upstream rewording would have silently
/// reclassified a never-trusted device from `unpaired` to `locked` —
/// opposite instructions to the operator. The read is classified by
/// what it means instead: `get_pair_record` only produces
/// `UnexpectedResponse` for the two conditions that are genuinely "no
/// usable pair record" (the daemon has none; the record it has does not
/// parse), and at the call site the device is already known attached —
/// so any `UnexpectedResponse` here *is* [`DeviceError::NotPaired`],
/// whatever it says. Transport-level faults (a dead socket, a daemon
/// complaint) keep their own classification through
/// [`map_lockdown_error`].
fn map_pair_record_error(e: idevice::IdeviceError, udid: &str) -> DeviceError {
    use idevice::IdeviceError as E;
    match e {
        E::UnexpectedResponse(_) => DeviceError::NotPaired(udid.to_string()),
        other => map_lockdown_error(other, udid),
    }
}

/// Classify a failure talking to the daemon: connect, enumerate, or a
/// protocol complaint on the mux connection.
///
/// Split out because `DeviceError::UsbmuxdUnavailable` used to absorb every
/// one of these — including EACCES — and told the operator to start a
/// usbmuxd that was already running.
fn map_daemon_error(e: idevice::IdeviceError) -> DeviceError {
    use idevice::IdeviceError as E;
    match e {
        E::Socket(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            DeviceError::PermissionDenied(err.to_string())
        }
        E::Usbmuxd(msg) => DeviceError::UsbmuxdUnavailable(msg.to_string()),
        other => DeviceError::UsbmuxdUnavailable(format_error(&other)),
    }
}

struct ProdUsbmuxdClient {
    addr: idevice::usbmuxd::UsbmuxdAddr,
}

impl ProdUsbmuxdClient {
    fn new(addr: idevice::usbmuxd::UsbmuxdAddr) -> Self {
        Self { addr }
    }

    /// Synchronous wrapper around `UsbmuxdConnection::get_devices`.
    fn list_devices_sync(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(DeviceError::Io)?;
        rt.block_on(self.list_devices_async())
    }

    async fn list_devices_async(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
        let mut conn = self.addr.connect(1).await.map_err(map_daemon_error)?;
        let devs = conn.get_devices().await.map_err(map_daemon_error)?;
        Ok(devs
            .into_iter()
            .map(|d| UsbmuxdDeviceRecord { udid: d.udid })
            .collect())
    }
}

impl UsbmuxdClient for ProdUsbmuxdClient {
    fn list_devices(&self) -> Result<Vec<UsbmuxdDeviceRecord>, DeviceError> {
        self.list_devices_sync()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stale pair record must keep reading as `unpaired`, not `locked`.
    ///
    /// Both "this device forgot this host" and "this device is locked"
    /// surface as a `start_session` error, and the operator's fix is
    /// different: Pair versus unlock. The stale-record shape has to
    /// survive `map_session_error` unchanged so the state column and the
    /// Pair button stay right.
    #[test]
    fn stale_pair_record_stays_unpaired() {
        use idevice::IdeviceError as E;

        let mapped = map_session_error(
            E::UnexpectedResponse("missing PairRecordData in ReadPairRecord".into()),
            "udid-a",
        );
        assert!(
            matches!(mapped, DeviceError::NotPaired(_)),
            "expected NotPaired, got {mapped:?}"
        );
    }

    #[test]
    fn invalid_host_id_session_failure_reads_as_not_paired() {
        use idevice::IdeviceError as E;

        let mapped = map_session_error(E::InvalidHostID, "udid-a");
        assert!(
            matches!(mapped, DeviceError::NotPaired(_)),
            "expected NotPaired, got {mapped:?}"
        );
    }

    #[test]
    fn a_refused_lockdown_port_connect_reads_as_recovery() {
        use idevice::IdeviceError as E;
        use idevice::usbmuxd::errors::UsbmuxdError as U;

        for err in [U::ConnectionRefused, U::BadDevice] {
            let mapped = map_lockdown_error(E::Usbmuxd(err), "udid-a");
            assert!(
                matches!(mapped, DeviceError::RecoveryMode(_)),
                "expected RecoveryMode, got {mapped:?}"
            );
        }
    }

    // ── pair-record classification is by construction ──────────────
    //
    // The unpaired classification must survive an upstream rewording:
    // `idevice` reports a missing record as a string inside
    // `UnexpectedResponse`, and the old wording match meant a reword
    // silently moved a device between `unpaired` and `locked`. These
    // pin the by-construction rule: any `UnexpectedResponse` from an
    // attached device's pair-record read is NotPaired, whatever it says.

    /// The known wording still classifies (no behavior change).
    #[test]
    fn the_known_missing_record_wording_still_reads_unpaired() {
        use idevice::IdeviceError as E;

        let mapped = map_pair_record_error(
            E::UnexpectedResponse("missing PairRecordData in ReadPairRecord".into()),
            "udid-a",
        );
        assert!(
            matches!(mapped, DeviceError::NotPaired(_)),
            "expected NotPaired, got {mapped:?}"
        );
    }

    /// The point of the fix: a *reworded* message classifies too.
    #[test]
    fn a_reworded_missing_record_still_reads_unpaired() {
        use idevice::IdeviceError as E;

        let mapped = map_pair_record_error(
            E::UnexpectedResponse("usbmuxd has no pairing information".into()),
            "udid-a",
        );
        assert!(
            matches!(mapped, DeviceError::NotPaired(_)),
            "a reworded missing-record message must still be NotPaired, got {mapped:?}"
        );
    }

    /// A record the daemon *has* but that cannot be parsed is equally
    /// "no usable record" — NotPaired, not a generic lockdown fault.
    #[test]
    fn an_unparsable_record_is_unpaired_not_a_lockdown_fault() {
        use idevice::IdeviceError as E;

        let mapped = map_pair_record_error(
            E::UnexpectedResponse("failed to parse raw pairing file from bytes".into()),
            "udid-a",
        );
        assert!(
            matches!(mapped, DeviceError::NotPaired(_)),
            "an unusable record must offer Pair, got {mapped:?}"
        );
    }

    /// Transport faults must NOT become "press Pair": a wedged daemon
    /// is not an unpaired device, and mislabeling it sends the operator
    /// to pair a device that is already paired.
    #[test]
    fn a_transport_fault_on_the_record_read_is_not_notpaired() {
        use idevice::IdeviceError as E;

        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let mapped = map_pair_record_error(E::Socket(reset), "udid-a");
        assert!(
            !matches!(mapped, DeviceError::NotPaired(_)),
            "a transport fault must keep its own classification, got {mapped:?}"
        );
    }

    /// Anything else that stops a session reads as "unlock and retry".
    #[test]
    fn other_session_failures_read_as_locked() {
        use idevice::IdeviceError as E;

        let mapped = map_session_error(E::DeviceLocked, "udid-a");
        match mapped {
            DeviceError::SessionRefused(detail) => assert!(!detail.is_empty(), "{detail}"),
            other => panic!("expected SessionRefused, got {other:?}"),
        }
    }

    /// The state column keys off the variant, so a detail string that says
    /// nothing about locking still classifies as locked.
    #[test]
    fn a_generic_session_error_is_a_typed_refusal_not_a_phrase() {
        use idevice::IdeviceError as E;

        let mapped = map_session_error(
            E::UnexpectedResponse("some reworded protocol failure".into()),
            "udid-a",
        );
        assert!(
            matches!(mapped, DeviceError::SessionRefused(_)),
            "expected SessionRefused, got {mapped:?}"
        );
    }

    /// EACCES on the daemon's socket is a permission problem, not "usbmuxd
    /// is not running": the daemon is up, this user just may not open its
    /// socket.
    #[test]
    fn a_permission_denied_connect_is_not_reported_as_usbmuxd_missing() {
        use idevice::IdeviceError as E;

        let eacces = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(
            map_daemon_error(E::Socket(eacces)),
            DeviceError::PermissionDenied(_)
        ));

        // And the "not running" case keeps its own variant, with the reason.
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        match map_daemon_error(E::Socket(missing)) {
            DeviceError::UsbmuxdUnavailable(detail) => {
                assert!(!detail.is_empty(), "the reason must be carried: {detail}")
            }
            other => panic!("expected UsbmuxdUnavailable, got {other:?}"),
        }
    }

    /// Construction only. `ProdIdevice::new` resolves an address and
    /// never dials — and a unit test must not touch the host's real
    /// usbmuxd socket: a developer running `cargo test` with usbmuxd up
    /// and a device attached would otherwise have a "unit" test
    /// enumerate their hardware. The socket — this construction's
    /// downstream behaviour — is the virtual bench's job
    /// (`tests/virtual_bench/`), which runs the real wire without any
    /// daemon.
    #[test]
    fn prod_idevice_constructs_without_dialing() {
        let _p = ProdIdevice::new();
        let _default: &dyn Idevice = &ProdIdevice::default();
    }

    /// Live probe: does `start_service` reach `com.apple.mobile.MCInstall`
    /// on a real device?
    ///
    /// `#[ignore]`d — needs a paired device on the bench. Read-only
    /// (`GetCloudConfiguration`), so it is safe to run against a device in
    /// use. Nothing is written.
    ///
    /// ```sh
    /// CONFIGURATOR_UDID=<udid> cargo test --bin configuratorlinux \
    ///     mcinstall_service_is_reachable -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "needs a real paired device"]
    fn mcinstall_service_is_reachable() {
        let udid =
            std::env::var("CONFIGURATOR_UDID").expect("set CONFIGURATOR_UDID to a paired device");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");

        rt.block_on(async move {
            let dev = ProdIdevice::new();
            let lockdown = dev.lockdown(&udid).expect("lockdown handle");
            let svc = lockdown
                .start_service(crate::device::mobile_config::SERVICE_NAME)
                .await
                .expect("MCInstall service should start");
            println!("started com.apple.mobile.MCInstall");

            let cfg = svc
                .get_cloud_configuration()
                .await
                .expect("read cloud config");
            match cfg {
                Some(d) => println!("device already has a cloud config: {d:?}"),
                None => println!("no cloud config on device (never supervised) — as expected"),
            }
        });
    }

    /// Raw wire probe: what does the service socket actually answer?
    ///
    /// Bypasses `MobileConfigService` so a transport fault and a protocol
    /// fault read differently: it prints the `StartService` port/ssl pair,
    /// then the first bytes the service socket returns.
    #[test]
    #[ignore = "needs a real paired device"]
    fn raw_mcinstall_probe() {
        use idevice::provider::IdeviceProvider;

        let udid =
            std::env::var("CONFIGURATOR_UDID").expect("set CONFIGURATOR_UDID to a paired device");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");

        rt.block_on(async move {
            let dev = ProdIdevice::new();
            let (mut client, pair, provider) = dev
                .connect_client_with_provider(&udid)
                .await
                .expect("connect");
            let legacy = client.start_session(&pair).await.expect("session");
            println!("legacy={legacy}");

            let (port, ssl) = client
                .start_service(crate::device::mobile_config::SERVICE_NAME)
                .await
                .expect("start_service");
            println!("port={port} ssl={ssl}");

            let mut idevice = provider.connect(port).await.expect("dial port");
            if ssl {
                idevice
                    .start_session(&pair, legacy)
                    .await
                    .expect("service session");
                println!("service session started");
            }

            let mut socket = idevice.get_socket().expect("socket");

            let mut req = plist::Dictionary::new();
            req.insert(
                "RequestType".into(),
                plist::Value::String("GetCloudConfiguration".into()),
            );
            // Framed like the real client: 4-byte BE length + XML body.
            let mut body = Vec::new();
            plist::to_writer_xml(&mut body, &plist::Value::Dictionary(req)).unwrap();
            let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(&body);
            println!("sending {} bytes ({} body)", bytes.len(), body.len());

            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            socket.write_all(&bytes).await.expect("write");
            socket.flush().await.ok();

            let mut len_buf = [0u8; 4];
            match socket.read_exact(&mut len_buf).await {
                Ok(_) => println!("len prefix: {:?}", u32::from_be_bytes(len_buf)),
                Err(e) => println!("read prefix error: {e:?}"),
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            match socket.read_exact(&mut buf).await {
                Ok(_) => {
                    println!("read {len} body bytes: {:02x?}", &buf[..len.min(48)]);
                    match plist::from_bytes::<plist::Value>(&buf) {
                        Ok(v) => println!("parsed: {v:?}"),
                        Err(e) => println!("unparseable: {e}"),
                    }
                }
                Err(e) => println!("read body error: {e:?}"),
            }
        });
    }
}
