//! Booting a recovery-mode device into the restore ramdisk.
//!
//! A device that has just been put into recovery runs ROM iBoot and exposes
//! no `com.apple.mobile.restored`. The restore cannot start until it is
//! running the personalized **iBEC**, and then the personalized
//! **RestoreRamDisk** set. That is two boot cycles, each of which makes the
//! device re-enumerate on USB:
//!
//! 1. upload iBEC, `go`, wait for it to come back (still recovery-mode USB,
//!    but now running the iBEC iBoot);
//! 2. upload the ramdisk set, `bootx`, wait for the restore daemon to expose
//!    `restored` over usbmux.
//!
//! # Why this owns the link
//!
//! `idevice::restore::recovery::RecoveryDevice` implements the same iBoot
//! protocol, but its recovery upload (`send_buffer_recovery`) omits the
//! terminating bulk ZLP that libirecovery sends for a payload whose length
//! is a multiple of 512 bytes. Without it the device waits for more data
//! until the transfer times out. `RecoveryDevice::transport()` is
//! `pub(crate)`, so the gap cannot be closed from outside; [`IbootLink`]
//! therefore speaks the (small) protocol over the public
//! [`RecoveryTransport`] trait itself. That also makes the whole sequence
//! driveable by a fake transport in unit tests, with no device attached.
//!
//! # Command sequence
//!
//! Mirrors `idevicerestore`'s `recovery_send_ibec` / `recovery_enter_restore`:
//!
//! ```text
//! iBEC:              upload -> "go" (bRequest 1) -> 0x21/1
//! loaded by iBoot:   upload -> "firmware"        (one per manifest entry)
//! RestoreRamDisk:    upload -> "ramdisk"         (then a short delay)
//! RestoreDeviceTree: upload -> "devicetree"
//! RestoreSEP:        upload -> "rsepfirmware"    (only if the identity has it)
//! RestoreKernelCache:upload -> 0x21/1 -> setenv boot-args -> "bootx" (bRequest 1)
//! ```

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use idevice::restore::recovery::{
    ControlSetup, DeviceInfo, Mode, RecoveryTransport, TRANSFER_SIZE_RECOVERY, USB_TIMEOUT_MS,
};
use idevice::restore::RestoreCancel;
use idevice::IdeviceError;

use crate::firmware::ipsw::IpswError;

/// Boot arguments the restore kernel expects.
///
/// `rd=md0` roots it on the ramdisk, `nand-enable-reformat=1` lets the
/// restored daemon repartition, `-progress` makes it emit progress. This is
/// the iOS 8+ set `idevicerestore` uses; it is sent to iBoot immediately
/// before `bootx`, not to `restored`.
pub const RESTORE_BOOT_ARGS: &str = "rd=md0 nand-enable-reformat=1 -progress";

/// USB bulk packet size. A payload whose total length is a multiple of this
/// has no short final packet, so the host must send a ZLP to end the transfer.
const BYTES_PER_USB_PACKET: usize = 512;

/// A recovery-mode link the restore owns.
///
/// Opened over any [`RecoveryTransport`] (in production the `nusb` transport
/// in [`crate::firmware::usb`]). The transport is private to this type so the
/// upload path — including the ZLP — is the one implemented here.
#[derive(Debug)]
pub struct IbootLink {
    transport: Box<dyn RecoveryTransport>,
    info: DeviceInfo,
    mode: Mode,
}

impl IbootLink {
    /// Take ownership of an opened recovery/DFU transport and configure it
    /// the way iBoot expects (configuration 1, interface 0, plus interface 1
    /// for the newer recovery product IDs).
    pub async fn open(mut transport: Box<dyn RecoveryTransport>) -> Result<Self, BootError> {
        let mode = Mode::from_product_id(transport.product_id()).ok_or_else(|| {
            BootError::Usb(format!(
                "not an Apple recovery/DFU product id: {:#06x}",
                transport.product_id()
            ))
        })?;
        let serial = transport.serial_number().await.map_err(usb)?;
        let info = DeviceInfo::parse(&serial);

        transport.set_configuration(1).await.map_err(usb)?;
        transport.claim_interface(0, 0).await.map_err(usb)?;
        if mode.is_recovery() && mode.product_id() > Mode::Recovery2.product_id() {
            transport.claim_interface(1, 1).await.map_err(usb)?;
        }

        Ok(Self {
            transport,
            info,
            mode,
        })
    }

    /// What the device reported in its USB serial string.
    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// The recovery-family mode this transport is in.
    #[cfg(test)]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Send an iBoot command (`0x40`, `bRequest = 0`), NUL-terminated.
    pub async fn send_command(&mut self, command: &str) -> Result<(), BootError> {
        self.send_command_breq(command, 0).await
    }

    /// Send an iBoot command with an explicit `bRequest` (`1` for `go` and
    /// `bootx`).
    pub async fn send_command_breq(
        &mut self,
        command: &str,
        b_request: u8,
    ) -> Result<(), BootError> {
        let mut data = command.as_bytes().to_vec();
        data.push(0);
        self.transport
            .control_out(
                ControlSetup::new(0x40, b_request, 0, 0),
                &data,
                USB_TIMEOUT_MS,
            )
            .await
            .map_err(|e| {
                BootError::Usb(format!("command {command:?} (bRequest {b_request}): {e}"))
            })?;
        Ok(())
    }

    /// The DFU-style zero-length transfer iBoot wants after certain uploads
    /// (`bmRequestType 0x21`, `bRequest 1`).
    pub async fn finish(&mut self) -> Result<(), BootError> {
        self.transport
            .control_out(ControlSetup::new(0x21, 1, 0, 0), &[], USB_TIMEOUT_MS)
            .await
            .map_err(|e| BootError::Usb(format!("finish transfer (0x21,1): {e}")))?;
        Ok(())
    }

    /// Read an iBoot environment variable.
    pub async fn getenv(&mut self, name: &str) -> Result<Vec<u8>, BootError> {
        self.send_command(&format!("getenv {name}")).await?;
        self.transport
            .control_in(ControlSetup::new(0xC0, 0, 0, 0), 255, USB_TIMEOUT_MS)
            .await
            .map_err(usb)
    }

    /// Read an iBoot environment variable as text, with the NUL padding and
    /// stray whitespace removed.
    pub async fn getenv_string(&mut self, name: &str) -> Result<String, BootError> {
        let raw = self.getenv(name).await?;
        let end = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
        Ok(String::from_utf8_lossy(&raw[..end]).trim().to_string())
    }

    /// Set an iBoot environment variable.
    pub async fn setenv(&mut self, name: &str, value: &str) -> Result<(), BootError> {
        self.send_command(&format!("setenv {name} {value}")).await
    }

    /// Set `auto-boot` and persist it (`saveenv`).
    pub async fn set_autoboot(&mut self, enable: bool) -> Result<(), BootError> {
        self.setenv("auto-boot", if enable { "true" } else { "false" })
            .await?;
        self.send_command("saveenv").await
    }

    /// Reboot the device.
    pub async fn reboot(&mut self) -> Result<(), BootError> {
        self.send_command("reboot").await
    }

    /// Upload a payload in recovery mode.
    ///
    /// `0x41` initiates the transfer, then `0x8000`-byte bulk writes on
    /// endpoint `0x04`. When the payload length is a multiple of 512 the
    /// final bulk packet is full-sized, so a zero-length write terminates
    /// the transfer — this is the step `RecoveryDevice` omits.
    pub async fn send_buffer(&mut self, buf: &[u8]) -> Result<(), BootError> {
        if !self.mode.is_recovery() {
            return Err(BootError::Usb(format!(
                "refusing to upload in {:?} mode: only recovery-mode uploads are implemented",
                self.mode
            )));
        }

        self.transport
            .control_out(ControlSetup::new(0x41, 0, 0, 0), &[], USB_TIMEOUT_MS)
            .await
            .map_err(|e| BootError::Usb(format!("initiate upload (0x41): {e}")))?;

        let total_chunks = buf.len().div_ceil(TRANSFER_SIZE_RECOVERY);
        for (index, chunk) in buf.chunks(TRANSFER_SIZE_RECOVERY).enumerate() {
            let written = self
                .transport
                .bulk_out(0x04, chunk, USB_TIMEOUT_MS)
                .await
                .map_err(|e| {
                    BootError::Usb(format!(
                        "bulk chunk {}/{} ({} bytes): {e}",
                        index + 1,
                        total_chunks,
                        chunk.len()
                    ))
                })?;
            if written != chunk.len() {
                return Err(BootError::Usb(format!(
                    "recovery upload short write at chunk {}/{}: {written} of {} bytes",
                    index + 1,
                    total_chunks,
                    chunk.len()
                )));
            }
        }

        if buf.len() % BYTES_PER_USB_PACKET == 0 {
            self.transport
                .bulk_out(0x04, &[], USB_TIMEOUT_MS)
                .await
                .map_err(|e| BootError::Usb(format!("terminating ZLP: {e}")))?;
        }

        Ok(())
    }
}

/// The iBoot command that completes a boot step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootCommand {
    /// `go`, `bRequest = 1`: start the uploaded iBEC.
    Go,
    /// `firmware`: hand a component to the running iBEC.
    Firmware,
    /// `ramdisk`: adopt the uploaded restore ramdisk.
    Ramdisk,
    /// `devicetree`: adopt the uploaded restore device tree.
    DeviceTree,
    /// `rsepfirmware`: hand the restore SEP firmware to iBEC.
    SepFirmware,
    /// `bootx`, `bRequest = 1`: boot the assembled ramdisk set.
    Bootx,
}

impl BootCommand {
    /// The command string sent to iBoot.
    pub fn wire(self) -> &'static str {
        match self {
            BootCommand::Go => "go",
            BootCommand::Firmware => "firmware",
            BootCommand::Ramdisk => "ramdisk",
            BootCommand::DeviceTree => "devicetree",
            BootCommand::SepFirmware => "rsepfirmware",
            BootCommand::Bootx => "bootx",
        }
    }

    /// The `bRequest` value for this command.
    pub fn b_request(self) -> u8 {
        match self {
            BootCommand::Go | BootCommand::Bootx => 1,
            _ => 0,
        }
    }

    /// Which phase of the boot a failure in this command belongs to.
    pub fn stage(self) -> BootStage {
        match self {
            BootCommand::Go => BootStage::Ibec,
            BootCommand::Firmware => BootStage::Firmware,
            BootCommand::Ramdisk => BootStage::Ramdisk,
            BootCommand::DeviceTree => BootStage::DeviceTree,
            BootCommand::SepFirmware => BootStage::SepFirmware,
            BootCommand::Bootx => BootStage::KernelCache,
        }
    }
}

/// Where the `0x21/1` finish transfer belongs relative to the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// No finish transfer for this step.
    None,
    /// Send it after the upload, before the command (kernelcache).
    Before,
    /// Send it after the command (iBEC).
    After,
}

/// One upload-and-command step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootStep {
    /// Manifest component name; also what the image loader is asked for.
    pub component: String,
    /// The command that completes the step.
    pub command: BootCommand,
    /// Where the `0x21/1` finish transfer goes.
    pub finish: Finish,
    /// How long to wait after the command before the next step. Only the
    /// ramdisk adoption uses this (the device needs a moment before it can
    /// take the next upload).
    pub delay_after: Duration,
}

/// The iBEC step: upload, `go`, then the finish transfer.
pub fn ibec_step() -> BootStep {
    BootStep {
        component: "iBEC".to_string(),
        command: BootCommand::Go,
        finish: Finish::After,
        delay_after: Duration::ZERO,
    }
}

/// The restore-ramdisk plan, executed on the link that is running iBEC.
///
/// Order follows the manifest's `IsLoadedByiBoot` entries first (they are the
/// components the iBEC itself loads), then the ramdisk, device tree, optional
/// restore SEP, and kernelcache. Only components the identity actually names
/// are included; the three that a restore cannot work without are required.
pub fn ramdisk_plan(identity: &plist::Dictionary) -> Result<Vec<BootStep>, BootError> {
    use idevice::restore::ipsw::{component_path, components_loaded_by_iboot};

    let mut steps = Vec::new();

    for component in components_loaded_by_iboot(identity) {
        steps.push(BootStep {
            component,
            command: BootCommand::Firmware,
            finish: Finish::None,
            delay_after: Duration::ZERO,
        });
    }

    let required = [
        (
            "RestoreRamDisk",
            BootCommand::Ramdisk,
            Duration::from_secs(2),
        ),
        ("RestoreDeviceTree", BootCommand::DeviceTree, Duration::ZERO),
    ];
    for (component, command, delay_after) in required {
        if component_path(identity, component).is_err() {
            return Err(BootError::MissingComponent(component.to_string()));
        }
        steps.push(BootStep {
            component: component.to_string(),
            command,
            finish: Finish::None,
            delay_after,
        });
    }

    if component_path(identity, "RestoreSEP").is_ok() {
        steps.push(BootStep {
            component: "RestoreSEP".to_string(),
            command: BootCommand::SepFirmware,
            finish: Finish::None,
            delay_after: Duration::ZERO,
        });
    }

    if component_path(identity, "RestoreKernelCache").is_err() {
        return Err(BootError::MissingComponent(
            "RestoreKernelCache".to_string(),
        ));
    }
    steps.push(BootStep {
        component: "RestoreKernelCache".to_string(),
        command: BootCommand::Bootx,
        finish: Finish::Before,
        delay_after: Duration::ZERO,
    });

    Ok(steps)
}

/// Which part of the boot failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootStage {
    Ibec,
    Firmware,
    Ramdisk,
    DeviceTree,
    SepFirmware,
    KernelCache,
}

impl std::fmt::Display for BootStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            BootStage::Ibec => "iBEC",
            BootStage::Firmware => "firmware component",
            BootStage::Ramdisk => "restore ramdisk",
            BootStage::DeviceTree => "restore device tree",
            BootStage::SepFirmware => "restore SEP",
            BootStage::KernelCache => "restore kernelcache",
        };
        f.write_str(name)
    }
}

/// A boot-phase failure, in the categories the restore has to react to.
#[derive(Debug, thiserror::Error)]
pub enum BootError {
    /// The build identity does not name a component the boot needs.
    #[error("the build identity has no `{0}` component")]
    MissingComponent(String),
    /// Reading or personalizing a component from the IPSW failed.
    #[error("firmware image error: {0}")]
    Image(String),
    /// A USB transfer failed (including a stalled or short upload).
    #[error("usb: {0}")]
    Usb(String),
    /// A specific boot step could not be completed.
    #[error("the device rejected the {stage}: {detail}")]
    Failed { stage: BootStage, detail: String },
    /// The operator cancelled before the next send.
    #[error("the restore was cancelled")]
    Cancelled,
}

impl From<IpswError> for BootError {
    fn from(error: IpswError) -> Self {
        match error {
            IpswError::MissingComponent(component) => BootError::MissingComponent(component),
            other => BootError::Image(other.to_string()),
        }
    }
}

/// Supplies the personalized bytes for one component.
///
/// Abstracted so the protocol driver can be tested without an IPSW, and so
/// the production side can read straight out of the archive.
pub type LoadFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<u8>, BootError>> + Send + 'a>>;

/// Loader for personalized component payloads, by manifest name.
pub trait BootImageSource: Send {
    /// Return the personalized IMG4 bytes for `component`.
    #[allow(clippy::type_complexity)]
    fn load<'a>(&'a mut self, component: &'a str) -> LoadFuture<'a>;
}

/// Execute one plan on a link that is running iBEC.
///
/// Cancellation is checked before each upload: a step that has started is
/// finished, because aborting between an upload and its command would leave
/// the device with a payload it cannot use.
pub async fn execute_plan(
    link: &mut IbootLink,
    plan: &[BootStep],
    cancel: &RestoreCancel,
    source: &mut dyn BootImageSource,
) -> Result<(), BootError> {
    for step in plan {
        if cancel.is_cancelled() {
            return Err(BootError::Cancelled);
        }

        let payload = source.load(&step.component).await?;
        let stage = step.command.stage();

        step_send_buffer(link, &payload, stage).await?;

        if step.finish == Finish::Before {
            // Best-effort, exactly as upstream treats it: this iPad's mBoot
            // stalls the 0x21/1 request, and ignoring it lets the kernelcache
            // step continue to `setenv boot-args` + `bootx`.
            let _ = link.finish().await;
        }

        if step.command == BootCommand::Bootx {
            link.setenv("boot-args", RESTORE_BOOT_ARGS)
                .await
                .map_err(|e| failed(stage, e))?;
        }

        link.send_command_breq(step.command.wire(), step.command.b_request())
            .await
            .map_err(|e| failed(stage, e))?;

        if step.finish == Finish::After {
            // The command starts the next boot stage (iBEC `go`), and the
            // device detaches before the finish transfer can complete. The
            // stall this returns is expected; upstream ignores it too. The
            // real success signal is the ECID-verified re-enumeration.
            let _ = link.finish().await;
        }

        if !step.delay_after.is_zero() {
            tokio::time::sleep(step.delay_after).await;
        }
    }

    Ok(())
}

async fn step_send_buffer(
    link: &mut IbootLink,
    payload: &[u8],
    stage: BootStage,
) -> Result<(), BootError> {
    link.send_buffer(payload)
        .await
        .map_err(|e| failed(stage, e))
}

/// Keep non-step failures intact; attribute transport failures to the step
/// that was in flight.
fn failed(stage: BootStage, error: BootError) -> BootError {
    match error {
        BootError::Usb(detail) => BootError::Failed { stage, detail },
        other => other,
    }
}

fn usb(error: IdeviceError) -> BootError {
    BootError::Usb(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use idevice::restore::recovery::RecoveryFuture;
    use idevice::restore::RestoreError;
    use idevice::IdeviceError;

    /// One call the protocol made on the transport, in order.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Op {
        SetConfiguration(u8),
        ClaimInterface(u8, u8),
        ControlOut {
            request_type: u8,
            request: u8,
            data: Vec<u8>,
        },
        ControlIn {
            request_type: u8,
            request: u8,
            length: u16,
        },
        BulkOut {
            endpoint: u8,
            data: Vec<u8>,
        },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BulkFailure {
        Short,
        Stall,
    }

    #[derive(Debug, Clone)]
    struct FakeTransport {
        log: Arc<Mutex<Vec<Op>>>,
        product_id: u16,
        serial: String,
        bulk_failure: Option<BulkFailure>,
        fail_finish: bool,
        fail_command: Option<&'static str>,
        getenv_reply: Vec<u8>,
    }

    impl FakeTransport {
        fn recovery() -> Self {
            Self {
                log: Arc::new(Mutex::new(Vec::new())),
                product_id: Mode::Recovery2.product_id(),
                serial:
                    "CPID:8030 BDID:0E ECID:00112233445566AB IBFL:3C SRTG:[iBoot-1] NONC:00112233"
                        .to_string(),
                bulk_failure: None,
                fail_finish: false,
                fail_command: None,
                getenv_reply: b"2\0".to_vec(),
            }
        }

        fn log(&self) -> Arc<Mutex<Vec<Op>>> {
            self.log.clone()
        }
    }

    impl RecoveryTransport for FakeTransport {
        fn control_out<'a>(
            &'a mut self,
            setup: ControlSetup,
            data: &'a [u8],
            _timeout_ms: u32,
        ) -> RecoveryFuture<'a, usize> {
            let log = self.log.clone();
            let data = data.to_vec();
            let fail_finish = self.fail_finish;
            let fail_command = self.fail_command;
            Box::pin(async move {
                if fail_finish && setup.request_type == 0x21 && setup.request == 1 {
                    return Err(IdeviceError::Restore(RestoreError::Recovery(
                        "device rejected finish transfer".into(),
                    )));
                }
                if setup.request_type == 0x40 {
                    let text = String::from_utf8_lossy(&data);
                    let text = text.trim_end_matches('\0');
                    if fail_command == Some(text) {
                        return Err(IdeviceError::Restore(RestoreError::Recovery(
                            "device rejected command".into(),
                        )));
                    }
                }
                let len = data.len();
                log.lock().unwrap().push(Op::ControlOut {
                    request_type: setup.request_type,
                    request: setup.request,
                    data,
                });
                Ok(len)
            })
        }

        fn control_in<'a>(
            &'a mut self,
            setup: ControlSetup,
            length: u16,
            _timeout_ms: u32,
        ) -> RecoveryFuture<'a, Vec<u8>> {
            let log = self.log.clone();
            let reply = self.getenv_reply.clone();
            Box::pin(async move {
                log.lock().unwrap().push(Op::ControlIn {
                    request_type: setup.request_type,
                    request: setup.request,
                    length,
                });
                Ok(reply)
            })
        }

        fn bulk_out<'a>(
            &'a mut self,
            endpoint: u8,
            data: &'a [u8],
            _timeout_ms: u32,
        ) -> RecoveryFuture<'a, usize> {
            let log = self.log.clone();
            let data = data.to_vec();
            let failure = self.bulk_failure;
            Box::pin(async move {
                match failure {
                    Some(BulkFailure::Stall) => Err(IdeviceError::Restore(RestoreError::Recovery(
                        "bulk endpoint stalled".into(),
                    ))),
                    Some(BulkFailure::Short) => Ok(data.len().saturating_sub(1)),
                    None => {
                        let len = data.len();
                        log.lock().unwrap().push(Op::BulkOut { endpoint, data });
                        Ok(len)
                    }
                }
            })
        }

        fn serial_number(&mut self) -> RecoveryFuture<'_, String> {
            let serial = self.serial.clone();
            Box::pin(async move { Ok(serial) })
        }

        fn product_id(&self) -> u16 {
            self.product_id
        }

        fn set_configuration(&mut self, configuration: u8) -> RecoveryFuture<'_, ()> {
            let log = self.log.clone();
            Box::pin(async move {
                log.lock()
                    .unwrap()
                    .push(Op::SetConfiguration(configuration));
                Ok(())
            })
        }

        fn claim_interface(&mut self, interface: u8, alt_setting: u8) -> RecoveryFuture<'_, ()> {
            let log = self.log.clone();
            Box::pin(async move {
                log.lock()
                    .unwrap()
                    .push(Op::ClaimInterface(interface, alt_setting));
                Ok(())
            })
        }

        fn reset(&mut self) -> RecoveryFuture<'_, ()> {
            Box::pin(async move { Ok(()) })
        }
    }

    /// A loader over already-personalized bytes, keyed by component name.
    struct MapSource(std::collections::HashMap<String, Vec<u8>>);

    impl MapSource {
        fn new(pairs: &[(&str, Vec<u8>)]) -> Self {
            Self(
                pairs
                    .iter()
                    .map(|(name, data)| ((*name).to_string(), data.clone()))
                    .collect(),
            )
        }
    }

    impl BootImageSource for MapSource {
        fn load<'a>(&'a mut self, component: &'a str) -> LoadFuture<'a> {
            Box::pin(async move {
                self.0
                    .get(component)
                    .cloned()
                    .ok_or_else(|| BootError::MissingComponent(component.to_string()))
            })
        }
    }

    fn zero_delay(mut steps: Vec<BootStep>) -> Vec<BootStep> {
        for step in &mut steps {
            step.delay_after = Duration::ZERO;
        }
        steps
    }

    fn identity(components: &[(&str, &str)]) -> plist::Dictionary {
        let mut manifest = plist::Dictionary::new();
        for (name, path) in components {
            let mut info = plist::Dictionary::new();
            info.insert("Path".into(), (*path).into());
            let mut node = plist::Dictionary::new();
            node.insert("Info".into(), info.into());
            manifest.insert((*name).to_string(), node.into());
        }
        let mut id = plist::Dictionary::new();
        id.insert("Manifest".into(), manifest.into());
        id
    }

    fn control_commands(log: &Arc<Mutex<Vec<Op>>>) -> Vec<(u8, String)> {
        log.lock()
            .unwrap()
            .iter()
            .filter_map(|op| match op {
                Op::ControlOut {
                    request_type,
                    request,
                    data,
                } if request_type == &0x40 => {
                    let text = String::from_utf8_lossy(data)
                        .trim_end_matches('\0')
                        .to_string();
                    Some((*request, text))
                }
                _ => None,
            })
            .collect()
    }

    fn bulk_payloads(log: &Arc<Mutex<Vec<Op>>>) -> Vec<Vec<u8>> {
        log.lock()
            .unwrap()
            .iter()
            .filter_map(|op| match op {
                Op::BulkOut { data, .. } => Some(data.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn open_configures_the_transport_and_parses_the_serial() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let link = IbootLink::open(Box::new(transport)).await.unwrap();

        assert_eq!(link.mode(), Mode::Recovery2);
        assert_eq!(link.info().ecid, Some(0x0011_2233_4455_66AB));
        assert_eq!(link.info().cpid, Some(0x8030));

        let ops = log.lock().unwrap();
        assert_eq!(ops[0], Op::SetConfiguration(1));
        assert_eq!(ops[1], Op::ClaimInterface(0, 0));
        // Recovery2 does not need the second interface.
        assert_eq!(ops.len(), 2);
    }

    #[tokio::test]
    async fn an_aligned_upload_ends_with_a_zlp() {
        // 1024 is a multiple of the 512-byte packet size: the final bulk
        // packet is full, so iBoot waits for a zero-length terminator.
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        link.send_buffer(&[0xAA; 1024]).await.unwrap();

        let ops = log.lock().unwrap().clone();
        let bulk: Vec<&Op> = ops
            .iter()
            .filter(|o| matches!(o, Op::BulkOut { .. }))
            .collect();
        assert_eq!(bulk.len(), 2, "{ops:?}");
        match bulk[1] {
            Op::BulkOut { data, endpoint } => {
                assert_eq!(*endpoint, 0x04);
                assert!(data.is_empty(), "expected a ZLP");
            }
            other => panic!("unexpected op {other:?}"),
        }
        assert!(
            matches!(ops.last(), Some(Op::BulkOut { data, .. }) if data.is_empty()),
            "the ZLP must be the last transfer: {ops:?}"
        );
    }

    #[tokio::test]
    async fn an_upload_starts_with_the_0x41_initiate_request() {
        // The bulk write has no length header; iBoot only starts accepting
        // data after the 0x41 control request.
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        link.send_buffer(&[0x11; 64]).await.unwrap();

        let ops = log.lock().unwrap().clone();
        let initiate = ops
            .iter()
            .position(|op| {
                matches!(
                    op,
                    Op::ControlOut {
                        request_type: 0x41,
                        request: 0,
                        ..
                    }
                )
            })
            .expect("the 0x41 initiate request must be sent");
        assert!(
            matches!(
                ops.get(initiate + 1),
                Some(Op::BulkOut { endpoint: 0x04, .. })
            ),
            "bulk data must follow the initiate request: {ops:?}"
        );
    }

    #[tokio::test]
    async fn an_unaligned_upload_has_no_zlp() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        link.send_buffer(&[0xAA; 1000]).await.unwrap();

        let bulk = bulk_payloads(&log);
        assert_eq!(bulk.len(), 1);
        assert_eq!(bulk[0].len(), 1000);
    }

    #[tokio::test]
    async fn a_large_payload_is_split_into_transfer_chunks() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        let len = TRANSFER_SIZE_RECOVERY + 100;
        let payload = vec![0x5A; len];
        link.send_buffer(&payload).await.unwrap();

        let bulk = bulk_payloads(&log);
        assert_eq!(bulk.len(), 2);
        assert_eq!(bulk[0].len(), TRANSFER_SIZE_RECOVERY);
        assert_eq!(bulk[1].len(), 100, "the short tail is the terminator");
    }

    #[tokio::test]
    async fn autoboot_is_written_and_saved() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        link.set_autoboot(false).await.unwrap();
        link.set_autoboot(true).await.unwrap();

        assert_eq!(
            control_commands(&log),
            vec![
                (0, "setenv auto-boot false".to_string()),
                (0, "saveenv".to_string()),
                (0, "setenv auto-boot true".to_string()),
                (0, "saveenv".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn getenv_string_trims_the_nul_padding() {
        let transport = FakeTransport::recovery();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        assert_eq!(link.getenv_string("boot-stage").await.unwrap(), "2");
    }

    #[tokio::test]
    async fn an_ibec_plan_is_upload_go_then_finish() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let payload = vec![0xAB; 700];
        let mut source = MapSource::new(&[("iBEC", payload.clone())]);

        execute_plan(
            &mut link,
            &[ibec_step()],
            &RestoreCancel::new(),
            &mut source,
        )
        .await
        .unwrap();

        assert_eq!(
            control_commands(&log),
            vec![(1, "go".to_string())],
            "go must use bRequest 1"
        );
        let ops = log.lock().unwrap().clone();
        let go_index = ops
            .iter()
            .position(|o| matches!(o, Op::ControlOut { request: 1, .. }))
            .unwrap();
        assert_eq!(
            ops.last(),
            Some(&Op::ControlOut {
                request_type: 0x21,
                request: 1,
                data: vec![],
            }),
            "the 0x21/1 finish must follow `go`: {ops:?}"
        );
        assert!(go_index < ops.len() - 1);
    }

    #[tokio::test]
    async fn the_ramdisk_plan_orders_components_the_way_iboot_expects() {
        let id = identity(&[
            ("iBEC", "iBEC"),
            ("RestoreTrustCache", "trustcache"),
            ("RestoreRamDisk", "ramdisk"),
            ("RestoreDeviceTree", "devicetree"),
            ("RestoreSEP", "sep"),
            ("RestoreKernelCache", "kernelcache"),
        ]);
        // Give the trust cache the `IsLoadedByiBoot` flag, as a real manifest does.
        let mut manifest = id.get("Manifest").unwrap().as_dictionary().unwrap().clone();
        let mut trust = manifest
            .get("RestoreTrustCache")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .clone();
        let mut info = trust.get("Info").unwrap().as_dictionary().unwrap().clone();
        info.insert("IsLoadedByiBoot".into(), true.into());
        trust.insert("Info".into(), info.into());
        manifest.insert("RestoreTrustCache".into(), trust.into());
        let mut id2 = plist::Dictionary::new();
        id2.insert("Manifest".into(), manifest.into());

        let plan = ramdisk_plan(&id2).unwrap();
        let shape: Vec<(String, BootCommand)> = plan
            .iter()
            .map(|s| (s.component.clone(), s.command))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("RestoreTrustCache".to_string(), BootCommand::Firmware),
                ("RestoreRamDisk".to_string(), BootCommand::Ramdisk),
                ("RestoreDeviceTree".to_string(), BootCommand::DeviceTree),
                ("RestoreSEP".to_string(), BootCommand::SepFirmware),
                ("RestoreKernelCache".to_string(), BootCommand::Bootx),
            ]
        );
        assert_eq!(plan[1].delay_after, Duration::from_secs(2));
        assert_eq!(plan.last().unwrap().finish, Finish::Before);
    }

    #[tokio::test]
    async fn the_ramdisk_plan_names_a_missing_required_component() {
        let id = identity(&[
            ("RestoreRamDisk", "ramdisk"),
            ("RestoreDeviceTree", "devicetree"),
        ]);
        let err = ramdisk_plan(&id).unwrap_err();
        assert!(
            matches!(&err, BootError::MissingComponent(name) if name == "RestoreKernelCache"),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn the_full_plan_runs_boot_args_before_bootx() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let plan = zero_delay(vec![
            BootStep {
                component: "RestoreRamDisk".into(),
                command: BootCommand::Ramdisk,
                finish: Finish::None,
                delay_after: Duration::ZERO,
            },
            BootStep {
                component: "RestoreKernelCache".into(),
                command: BootCommand::Bootx,
                finish: Finish::Before,
                delay_after: Duration::ZERO,
            },
        ]);
        let mut source = MapSource::new(&[
            ("RestoreRamDisk", vec![1; 700]),
            ("RestoreKernelCache", vec![2; 700]),
        ]);

        execute_plan(&mut link, &plan, &RestoreCancel::new(), &mut source)
            .await
            .unwrap();

        assert_eq!(
            control_commands(&log),
            vec![
                (0, "ramdisk".to_string()),
                (0, format!("setenv boot-args {RESTORE_BOOT_ARGS}")),
                (1, "bootx".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn cancellation_before_a_step_stops_the_plan() {
        let transport = FakeTransport::recovery();
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let plan = zero_delay(vec![
            BootStep {
                component: "RestoreRamDisk".into(),
                command: BootCommand::Ramdisk,
                finish: Finish::None,
                delay_after: Duration::ZERO,
            },
            BootStep {
                component: "RestoreDeviceTree".into(),
                command: BootCommand::DeviceTree,
                finish: Finish::None,
                delay_after: Duration::ZERO,
            },
        ]);
        let mut source = MapSource::new(&[
            ("RestoreRamDisk", vec![1; 700]),
            ("RestoreDeviceTree", vec![2; 700]),
        ]);

        let cancel = RestoreCancel::new();
        cancel.cancel();
        let err = execute_plan(&mut link, &plan, &cancel, &mut source)
            .await
            .unwrap_err();

        assert!(matches!(err, BootError::Cancelled), "got {err:?}");
        assert!(
            control_commands(&log).is_empty(),
            "nothing may be sent after cancellation"
        );
    }

    #[tokio::test]
    async fn a_short_write_is_a_transport_failure() {
        let mut transport = FakeTransport::recovery();
        transport.bulk_failure = Some(BulkFailure::Short);
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        let err = link.send_buffer(&[0; 100]).await.unwrap_err();
        match err {
            BootError::Usb(detail) => assert!(detail.contains("short write"), "{detail}"),
            other => panic!("expected a short-write Usb error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_stalled_endpoint_is_a_transport_failure() {
        let mut transport = FakeTransport::recovery();
        transport.bulk_failure = Some(BulkFailure::Stall);
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        let err = link.send_buffer(&[0; 100]).await.unwrap_err();
        assert!(matches!(err, BootError::Usb(detail) if detail.contains("stalled")));
    }

    #[tokio::test]
    async fn a_failed_bootx_is_attributed_to_the_step() {
        // A command failure in the kernelcache step is a real step failure.
        let mut transport = FakeTransport::recovery();
        transport.fail_command = Some("bootx");
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let plan = [BootStep {
            component: "RestoreKernelCache".into(),
            command: BootCommand::Bootx,
            finish: Finish::Before,
            delay_after: Duration::ZERO,
        }];
        let mut source = MapSource::new(&[("RestoreKernelCache", vec![0xAA; 700])]);

        let err = execute_plan(&mut link, &plan, &RestoreCancel::new(), &mut source)
            .await
            .unwrap_err();

        match err {
            BootError::Failed { stage, detail } => {
                assert_eq!(stage, BootStage::KernelCache);
                assert!(detail.contains("bootx"), "{detail}");
            }
            other => panic!("expected a step failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_finish_failure_before_bootx_is_not_fatal() {
        // This iPad's mBoot stalls the 0x21/1 request at the kernelcache
        // step. Upstream ignores it; the step must still reach `bootx`.
        let mut transport = FakeTransport::recovery();
        transport.fail_finish = true;
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let plan = [BootStep {
            component: "RestoreKernelCache".into(),
            command: BootCommand::Bootx,
            finish: Finish::Before,
            delay_after: Duration::ZERO,
        }];
        let mut source = MapSource::new(&[("RestoreKernelCache", vec![0xAA; 700])]);

        execute_plan(&mut link, &plan, &RestoreCancel::new(), &mut source)
            .await
            .expect("the pre-bootx finish stall must not fail the step");

        assert_eq!(
            control_commands(&log),
            vec![
                (0, format!("setenv boot-args {RESTORE_BOOT_ARGS}")),
                (1, "bootx".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn a_finish_failure_after_go_is_not_fatal() {
        // `go` makes the device detach; the 0x21/1 transfer that follows can
        // stall. Upstream ignores that return value, and so must this: the
        // success signal is the re-enumeration the caller waits for.
        let mut transport = FakeTransport::recovery();
        transport.fail_finish = true;
        let log = transport.log();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let mut source = MapSource::new(&[("iBEC", vec![0xAA; 700])]);

        execute_plan(
            &mut link,
            &[ibec_step()],
            &RestoreCancel::new(),
            &mut source,
        )
        .await
        .expect("the post-`go` finish stall must not fail the step");

        assert_eq!(control_commands(&log), vec![(1, "go".to_string())]);
    }

    #[tokio::test]
    async fn a_missing_component_from_the_loader_is_reported_by_name() {
        let transport = FakeTransport::recovery();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();
        let mut source = MapSource::new(&[]);

        let err = execute_plan(
            &mut link,
            &[ibec_step()],
            &RestoreCancel::new(),
            &mut source,
        )
        .await
        .unwrap_err();

        assert!(
            matches!(&err, BootError::MissingComponent(name) if name == "iBEC"),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn an_upload_in_wtf_mode_is_refused() {
        // DFU/WTF uploads are a different protocol (`send_buffer_dfu` is
        // `pub(super)` and unreachable here); this link must not pretend.
        let mut transport = FakeTransport::recovery();
        transport.product_id = Mode::Wtf.product_id();
        let mut link = IbootLink::open(Box::new(transport)).await.unwrap();

        let err = link.send_buffer(&[0; 16]).await.unwrap_err();
        assert!(
            matches!(&err, BootError::Usb(detail) if detail.contains("recovery")),
            "{err:?}"
        );
    }
}
