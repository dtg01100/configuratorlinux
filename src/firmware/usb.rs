//! Raw-USB transport for devices in recovery / DFU mode.
//!
//! A device in recovery mode does **not** speak usbmuxd — it exposes
//! `com.apple.mobile.restored` over raw USB, and the boot chain is driven
//! with iBoot's own command protocol. `idevice` implements that protocol
//! against a [`RecoveryTransport`] trait it leaves for the caller to
//! satisfy, so this module is that missing half.
//!
//! `nusb` does the USB part in pure Rust (usbfs on Linux, WinUSB on
//! Windows, IOKit on macOS) — no libusb, no C, consistent with the
//! project's FFI constraint.
//!
//! Linux access: `assets/linux/99-apple-device.rules` already grants
//! `MODE="0666"` on `05ac:12*`, which covers every recovery and DFU
//! product ID below. Without that rule installed, opening a recovery
//! device fails with a permission error.

use std::time::Duration;

use idevice::services::restore::RestoreError;
use idevice::{
    restore::recovery::{ControlSetup, DeviceInfo, Mode, RecoveryFuture, RecoveryTransport},
    IdeviceError,
};
use nusb::transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, Out, Recipient};

/// Apple's USB vendor ID. Every recovery/DFU device answers to it.
const APPLE_VENDOR_ID: u16 = 0x05AC;

/// The interval between USB re-scans while waiting.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Wrap a USB failure as an `IdeviceError` so it flows through the same
/// error type as every other restore operation.
fn usb_err<E: std::fmt::Display>(e: E) -> IdeviceError {
    IdeviceError::Restore(RestoreError::Recovery(format!("usb: {e}")))
}

/// A [`RecoveryTransport`] backed by an opened `nusb` device.
#[derive(Debug)]
pub struct NusbRecoveryTransport {
    device: nusb::Device,
    /// Held for bulk transfers in recovery mode. Claiming the interface
    /// detaches Apple's kernel driver; dropping this releases it.
    interface: Option<nusb::Interface>,
    product_id: u16,
    serial: String,
}

/// Decode a `bmRequestType` byte into nusb's typed direction / type /
/// recipient. Apple's iBoot code mixes standard, class, and vendor
/// requests, so the translation has to be real rather than defaulted.
fn decode_request_type(bm_request_type: u8) -> (bool, ControlType, Recipient) {
    let is_in = bm_request_type & 0x80 != 0;
    let control_type = match (bm_request_type >> 5) & 0b11 {
        0 => ControlType::Standard,
        1 => ControlType::Class,
        _ => ControlType::Vendor,
    };
    let recipient = match bm_request_type & 0x1F {
        1 => Recipient::Interface,
        2 => Recipient::Endpoint,
        _ => Recipient::Device,
    };
    (is_in, control_type, recipient)
}

impl NusbRecoveryTransport {
    fn timeout(ms: u32) -> Duration {
        Duration::from_millis(ms as u64)
    }
}

impl RecoveryTransport for NusbRecoveryTransport {
    fn control_out<'a>(
        &'a mut self,
        setup: ControlSetup,
        data: &'a [u8],
        timeout_ms: u32,
    ) -> RecoveryFuture<'a, usize> {
        let device = self.device.clone();
        // `nusb` needs its own owned buffer for the transfer, so copy out
        // of the borrow rather than holding `data` across the await.
        let data = data.to_vec();
        Box::pin(async move {
            let (_, control_type, recipient) = decode_request_type(setup.request_type);
            let len = data.len();
            device
                .control_out(
                    ControlOut {
                        control_type,
                        recipient,
                        request: setup.request,
                        value: setup.value,
                        index: setup.index,
                        data: &data,
                    },
                    Self::timeout(timeout_ms),
                )
                .await
                .map_err(usb_err)?;
            Ok(len)
        })
    }

    fn control_in<'a>(
        &'a mut self,
        setup: ControlSetup,
        length: u16,
        timeout_ms: u32,
    ) -> RecoveryFuture<'a, Vec<u8>> {
        let device = self.device.clone();
        Box::pin(async move {
            let (_, control_type, recipient) = decode_request_type(setup.request_type);
            device
                .control_in(
                    ControlIn {
                        control_type,
                        recipient,
                        request: setup.request,
                        value: setup.value,
                        index: setup.index,
                        length,
                    },
                    Self::timeout(timeout_ms),
                )
                .await
                .map_err(usb_err)
        })
    }

    fn bulk_out<'a>(
        &'a mut self,
        endpoint: u8,
        data: &'a [u8],
        timeout_ms: u32,
    ) -> RecoveryFuture<'a, usize> {
        let interface = self.interface.clone();
        let data = data.to_vec();
        Box::pin(async move {
            let interface = interface.ok_or_else(|| {
                IdeviceError::Restore(RestoreError::Recovery(
                    "no claimed interface for bulk transfer".into(),
                ))
            })?;
            let mut ep = interface.endpoint::<Bulk, Out>(endpoint).map_err(usb_err)?;
            let len = data.len();
            ep.submit(Buffer::from(data));
            // A stalled endpoint has no timeout of its own, so without this a
            // bulk upload whose device stopped draining it hangs the restore
            // for ever (and a cooperative cancel is checked only between
            // protocol messages, so it cannot reach a parked transfer).
            let completion =
                match tokio::time::timeout(Self::timeout(timeout_ms), ep.next_complete()).await {
                    Ok(completion) => completion,
                    Err(_) => {
                        return Err(IdeviceError::Restore(RestoreError::Recovery(format!(
                            "usb: bulk transfer to endpoint {endpoint:#04x} timed out after \
                         {timeout_ms} ms"
                        ))));
                    }
                };
            completion.status.map_err(usb_err)?;
            Ok(len)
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
        let device = self.device.clone();
        Box::pin(async move {
            device
                .set_configuration(configuration)
                .await
                .map_err(usb_err)
        })
    }

    fn claim_interface(&mut self, interface: u8, alt_setting: u8) -> RecoveryFuture<'_, ()> {
        let device = self.device.clone();
        Box::pin(async move {
            let iface = device.claim_interface(interface).await.map_err(usb_err)?;
            if alt_setting != 0 {
                iface.set_alt_setting(alt_setting).await.map_err(usb_err)?;
            }
            self.interface = Some(iface);
            Ok(())
        })
    }

    fn reset(&mut self) -> RecoveryFuture<'_, ()> {
        let device = self.device.clone();
        Box::pin(async move { device.reset().await.map_err(usb_err) })
    }
}

/// Where a recovery device sits on the USB tree.
///
/// An iBEC boot makes the device detach and re-enumerate. Comparing this
/// before and after is how "the device came back" is proven rather than
/// assumed: a matching ECID on the *same* address is the device that never
/// left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryAddr {
    pub bus_id: String,
    pub address: u8,
}

/// An opened recovery transport plus the USB identity it was opened from.
#[derive(Debug)]
pub struct RecoveryLink {
    pub transport: Box<dyn RecoveryTransport>,
    pub bus_id: String,
    pub address: u8,
}

/// Whether one enumerated USB device is the recovery device being sought.
///
/// Pure, so the filter — including the re-enumeration exclusion, which is a
/// wrong-device guard — is testable without hardware.
#[allow(clippy::too_many_arguments)]
pub fn candidate_matches(
    vendor_id: u16,
    product_id: u16,
    serial: &str,
    ecid: Option<u64>,
    excluded: Option<&RecoveryAddr>,
    bus_id: &str,
    address: u8,
) -> bool {
    if vendor_id != APPLE_VENDOR_ID {
        return false;
    }
    if Mode::from_product_id(product_id).is_none() {
        return false;
    }
    if let Some(want) = ecid {
        match DeviceInfo::parse(serial).ecid {
            Some(found) if found == want => {}
            _ => return false,
        }
    }
    if let Some(excluded) = excluded {
        if excluded.bus_id == bus_id && excluded.address == address {
            return false;
        }
    }
    true
}

/// Scan USB for a recovery/DFU device and return it with its USB address.
///
/// `ecid` narrows the match; `exclude` rejects the address the restore just
/// drove, so waiting for an iBEC boot cannot succeed on the pre-boot device.
/// Retries until `timeout` elapses, because the device disappears from the
/// bus and comes back during a restore.
pub async fn find_recovery_link(
    ecid: Option<u64>,
    exclude: Option<&RecoveryAddr>,
    timeout: Duration,
) -> Result<RecoveryLink, IdeviceError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let devices = nusb::list_devices().await.map_err(usb_err)?;
        for info in devices {
            let serial = info.serial_number().unwrap_or_default().to_string();
            if !candidate_matches(
                info.vendor_id(),
                info.product_id(),
                &serial,
                ecid,
                exclude,
                info.bus_id(),
                info.device_address(),
            ) {
                continue;
            }
            // Right after re-enumeration the OS may still be holding the
            // device (or our own just-dropped handle may not have been
            // released yet). Skip and let the next scan retry rather
            // than failing the whole restore.
            let Ok(device) = info.open().await else {
                continue;
            };
            return Ok(RecoveryLink {
                transport: Box::new(NusbRecoveryTransport {
                    product_id: info.product_id(),
                    serial: serial.clone(),
                    device,
                    interface: None,
                }),
                bus_id: info.bus_id().to_string(),
                address: info.device_address(),
            });
        }

        if std::time::Instant::now() >= deadline {
            return Err(IdeviceError::DeviceNotFound);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Scan USB for a device in recovery / DFU mode.
///
/// Thin wrapper over [`find_recovery_link`] for callers that do not care
/// where on the bus the device was found.
#[cfg(test)]
pub async fn find_recovery_transport(
    ecid: Option<u64>,
    timeout: Duration,
) -> Result<Box<dyn RecoveryTransport>, IdeviceError> {
    Ok(find_recovery_link(ecid, None, timeout).await?.transport)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_standard_device_requests() {
        // 0x00 = host-to-device, standard, device.
        let (is_in, ct, r) = decode_request_type(0x00);
        assert!(!is_in);
        assert!(matches!(ct, ControlType::Standard));
        assert!(matches!(r, Recipient::Device));
    }

    #[test]
    fn decodes_in_vendor_interface_requests() {
        // 0xC1 = device-to-host (0x80), vendor (0b10), interface (0x01).
        let (is_in, ct, r) = decode_request_type(0xC1);
        assert!(is_in);
        assert!(matches!(ct, ControlType::Vendor));
        assert!(matches!(r, Recipient::Interface));
    }

    #[test]
    fn decodes_class_endpoint_requests() {
        // 0x22 = host-to-device, class (0b01), endpoint (0x02).
        let (is_in, ct, r) = decode_request_type(0x22);
        assert!(!is_in);
        assert!(matches!(ct, ControlType::Class));
        assert!(matches!(r, Recipient::Endpoint));
    }

    #[test]
    fn unknown_request_types_decode_to_the_safe_default() {
        // Anything out of the known recipient range falls back to
        // Device, which is the most conservative choice — a control
        // transfer aimed at the wrong target is worse than one aimed
        // at the device itself.
        let (_, _, r) = decode_request_type(0x1F);
        assert!(matches!(r, Recipient::Device));
    }

    // ── recovery-device selection ─────────────────────────────────
    //
    // These are the filters that keep an upload off the wrong device. The
    // address exclusion is what makes an iBEC re-enumeration provable: a
    // matching ECID on the same address is the device that never left.

    const SERIAL: &str = "CPID:8030 BDID:0E ECID:00112233445566AB IBFL:3C SRTG:[iBoot-1]";
    const ECID: u64 = 0x0011_2233_4455_66AB;
    const APPLE: u16 = 0x05AC;

    fn excluded(bus: &str, address: u8) -> RecoveryAddr {
        RecoveryAddr {
            bus_id: bus.to_string(),
            address,
        }
    }

    #[test]
    fn a_matching_apple_recovery_device_is_accepted() {
        assert!(candidate_matches(
            APPLE,
            0x1281,
            SERIAL,
            Some(ECID),
            None,
            "1-1",
            7,
        ));
    }

    #[test]
    fn a_non_apple_or_non_recovery_device_is_rejected() {
        assert!(!candidate_matches(
            0x1234, 0x1281, SERIAL, None, None, "1-1", 7
        ));
        assert!(!candidate_matches(
            APPLE, 0x1234, SERIAL, None, None, "1-1", 7
        ));
        // A normal-mode device is owned by usbmuxd, not this transport.
        assert!(!candidate_matches(
            APPLE, 0x12A8, SERIAL, None, None, "1-1", 7
        ));
    }

    #[test]
    fn the_ecid_filter_is_exact() {
        assert!(!candidate_matches(
            APPLE,
            0x1281,
            SERIAL,
            Some(ECID + 1),
            None,
            "1-1",
            7,
        ));
        // No ECID in the serial is not a match when one was requested.
        assert!(!candidate_matches(
            APPLE,
            0x1281,
            "CPID:8030 BDID:0E",
            Some(ECID),
            None,
            "1-1",
            7,
        ));
        // A caller with no ECID filter accepts any recovery device.
        assert!(candidate_matches(
            APPLE,
            0x1281,
            "no serial tags",
            None,
            None,
            "1-1",
            7
        ));
    }

    #[test]
    fn the_address_we_just_drove_is_excluded() {
        let old = excluded("1-1", 7);
        assert!(!candidate_matches(
            APPLE,
            0x1281,
            SERIAL,
            Some(ECID),
            Some(&old),
            "1-1",
            7,
        ));
        // Re-enumerated to a new address on the same bus: this is the iBEC.
        assert!(candidate_matches(
            APPLE,
            0x1281,
            SERIAL,
            Some(ECID),
            Some(&old),
            "1-1",
            9,
        ));
        // Same address number on a different bus is a different device.
        assert!(candidate_matches(
            APPLE,
            0x1281,
            SERIAL,
            Some(ECID),
            Some(&old),
            "2-1",
            7,
        ));
    }

    #[test]
    fn recovery_finds_nothing_without_a_device_attached() {
        // No iOS device is on the bench in CI, so this must fail rather
        // than hang or panic. Bounded by the timeout.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res = rt.block_on(find_recovery_transport(None, Duration::from_millis(50)));
        assert!(
            matches!(res, Err(IdeviceError::DeviceNotFound)),
            "expected DeviceNotFound with no device attached, got {:?}",
            res.err()
        );
    }

    #[test]
    fn ecid_filter_rejects_when_nothing_matches() {
        // An ECID that cannot match anything must not fall back to
        // "take the first device" — that would drive the wrong phone.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let res = rt.block_on(find_recovery_transport(
            Some(0xdead_beef_dead_beef),
            Duration::from_millis(50),
        ));
        assert!(matches!(res, Err(IdeviceError::DeviceNotFound)));
    }
}
