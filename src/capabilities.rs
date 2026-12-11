//! Runtime capability table.
//!
//! Every Configurator-style action is recorded here with its real status on
//! Linux + `idevice`. The UI reads [`Capability::is_available`] to enable /
//! disable buttons, and [`Capability::tooltip`] to explain why a feature is
//! greyed out. No fake buttons.

use serde::Serialize;

/// The platform this binary was built for, as `<os> <arch>` (e.g.
/// `linux x86_64`).
///
/// Printed by `config capabilities` and by the About card; they used to
/// carry byte-identical private copies of this.
pub fn platform_string() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

/// A Configurator action. Capabilities are evaluated lazily where the
/// underlying check needs a connected device; for those the variant carries a
/// `runtime_check` that the UI should run when the relevant device is
/// selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Capability {
    // --- Workbench: all proven via `idevice` ---
    EnumerateDevices,
    DeviceInfo,
    PairDevice,
    AfcBrowse,
    SyslogTail,
    RestartDevice,
    EnterRecovery,

    // --- Enrollment: requires usbmuxd + extra services the GUI does not yet drive ---
    Supervise,
    EnrollMdm,
    StoreWifiProfile,
    DeviceReset,

    // --- Restore: Erase validated on Linux hardware; Update is not validated ---
    FirmwareRestoreIpsw,

    // --- Always impossible on Linux without an Apple Configurator certificate ---
    ConfigureViaAppleConfiguratorCert,
    EnterDfu,
    ExitDfu,
    AppInstallViaConfiguratorSign,
    BlueprintPush,
}

impl Capability {
    /// Returns `true` if the capability is plausibly shippable on this
    /// platform. `false` means: don't expose a working button. The UI may
    /// still render it as greyed with a tooltip.
    pub fn is_available(self) -> bool {
        match self {
            Capability::EnumerateDevices | Capability::DeviceInfo | Capability::PairDevice => true,

            // Restart: MCInstall `RestartDevice` over the same verified
            // transport as `EraseDevice` (DeviceReset). The device drops
            // off the socket as it goes down, which `restart_device`
            // treats as success — protocol-level tests pin both the
            // disconnect swallow and the wire shape. Gated behind
            // `--yes` / a confirm dialog at the call sites because a
            // reboot interrupts in-flight enrollment/restore.
            Capability::RestartDevice => true,

            // Recovery entry: the lockdown `EnterRecovery` request
            // acked over the same session as every other lockdown
            // call (bench wire-tested). Gated behind `--yes` / a
            // confirm dialog at the call sites because a reboot
            // interrupts in-flight enrollment/restore.
            Capability::EnterRecovery => true,

            // Syslog tail: the `com.apple.syslog_relay` stream over the
            // same StartService/dial transport as MCInstall. Lines are
            // framed `<line>\n\x00`; `syslog_next_line` reassembles
            // them across reads (protocol/unit tests pin the split and
            // the ANDed filter; the virtual bench tails it end to end).
            Capability::SyslogTail => true,

            // AFC browse: read-only `list_dir` + per-entry stat over
            // `com.apple.afc` (40-byte packets; codec unit-tested, the
            // bench serves a scripted tree). There is no write path.
            Capability::AfcBrowse => true,

            // Supervised enrollment: the orchestrator (`enrollment::run`), the
            // MCInstall client, and the lockdown→service transport are all
            // wired and verified against a real iPad7,11 (2026-11-12): the
            // device answers `GetCloudConfiguration` with `Acknowledged` over
            // the length-prefixed XML framing it actually speaks.
            Capability::Supervise | Capability::EnrollMdm => true,

            // Managed Wi-Fi ships end to end: `wifi::build_profile` builds the
            // payload, `org set-wifi` / `org clear-wifi` and the org card's
            // Configure… dialog store it beside the org JSON, and enrollment
            // installs it after supervision. `device reset` is wired through
            // MCInstall `EraseDevice` and exposed by both CLI and GUI.
            Capability::StoreWifiProfile => true,
            Capability::DeviceReset => true,

            // IPSW Erase restore over USB is hardware-validated on Linux: a
            // full destructive restore completed on an iPad12,1 on 2026-12-03
            // (preflight → iBEC → restore ramdisk → `restored` → StartRestore
            // → 7.7 GB ASR → boot into 27.2.1/24B156). Data-preserving Update
            // is NOT validated — it needs the preboard/stashbag handshake,
            // which is absent — and the restore entry point refuses it; only
            // Erase is offered.
            #[cfg(target_os = "linux")]
            Capability::FirmwareRestoreIpsw => true,
            // Windows still needs the recovery device bound to WinUSB
            // (Zadig/libwdi), which this build does not set up.
            #[cfg(not(target_os = "linux"))]
            Capability::FirmwareRestoreIpsw => false,

            // Apple-closed: never available on Linux without the macOS tool.
            Capability::ConfigureViaAppleConfiguratorCert
            | Capability::EnterDfu
            | Capability::ExitDfu
            | Capability::AppInstallViaConfiguratorSign
            | Capability::BlueprintPush => false,
        }
    }

    /// Human-readable explanation shown on hover when the button is disabled.
    pub fn tooltip(self) -> &'static str {
        match self {
            Capability::EnumerateDevices => "Lists iOS devices via usbmuxd.",
            Capability::DeviceInfo => "Reads device info via the lockdown protocol.",
            Capability::PairDevice => "Pairs the host with a device (lockdown trust prompt).",
            // This one is gated off (see `is_available`): the tooltip is
            // the only place the operator learns why, so it has to say what is
            // missing rather than describe a feature that is not there.
            Capability::AfcBrowse => {
                "Browses the device AFC tree read-only (com.apple.afc): lists a directory \
                 and stats each entry. No write path."
            }
            Capability::SyslogTail => {
                "Streams the device syslog relay (com.apple.syslog_relay) live; lines are \
                 framed <line>\\n\\x00 and reassembled across reads."
            }
            Capability::RestartDevice => {
                "Reboots the device via MCInstall (RequestType=RestartDevice). A disconnect \
                 after the request lands is the device going down, not a failure."
            }
            Capability::EnterRecovery => {
                "Reboots the device into recovery mode via the lockdown EnterRecovery \
                 request. The device acks, then reboots; nothing is flashed."
            }

            Capability::Supervise => {
                "Supervised enrollment: pushes supervision cert + .mobileconfig and verifies \
                 IsSupervised. Verified against a real iPad7,11 on 2026-11-12."
            }
            Capability::EnrollMdm => {
                "Install the MDM payload as part of supervised enrollment (set cloud config, \
                 then install the profile silently)."
            }
            Capability::StoreWifiProfile => {
                "Managed Wi-Fi: store a `com.apple.wifi.managed` profile beside the org \
                 (`org set-wifi`, or the org card's Configure… dialog). Enrollment installs it \
                 after supervision so the fresh device has network when SCEP starts."
            }
            Capability::DeviceReset => {
                "Erase all content and settings through MCInstall `EraseDevice`. Keeps the \
                 installed iOS version; no IPSW reflash."
            }

            Capability::ConfigureViaAppleConfiguratorCert => {
                "Disabled: requires an Apple Configurator supervision certificate issued under the MFi program. \
                 This is an Apple-issued secret that cannot be generated on Linux."
            }
            Capability::FirmwareRestoreIpsw => {
                // Enabled for the behavior that was validated. Erase ran end to
                // end on an iPad12,1 on 2026-12-03; Update needs the preboard/
                // stashbag handshake and is refused at the restore entry point
                // (and disabled in the UI), so the tooltip must not imply it
                // works.
                #[cfg(target_os = "linux")]
                {
                    "IPSW restore over USB: preflight, TSS, personalized iBEC + restore ramdisk, \
                     `restored`, StartRestore and ASR. Erase is hardware-validated on an iPad12,1 \
                     (2026-12-03: full restore to 27.2.1/24B156). Data-preserving Update is NOT \
                     validated — it needs the preboard/stashbag handshake — and is refused; only \
                     Erase is offered."
                }
                #[cfg(not(target_os = "linux"))]
                {
                    "Disabled: restore needs raw USB access to a recovery-mode device. On \
                     Windows that means binding WinUSB to it (Zadig or libwdi) as a manual \
                     prerequisite, which this build does not set up. On Linux, Erase is \
                     hardware-validated on an iPad12,1 (2026-12-03); data-preserving Update is \
                     not validated and is refused."
                }
            }
            Capability::EnterDfu | Capability::ExitDfu => {
                "Disabled: DFU mode transitions use Apple's private USB DFU protocol."
            }
            Capability::AppInstallViaConfiguratorSign => {
                "Disabled: App install with Configurator-style re-signing requires an Apple-issued \
                 provisioning certificate."
            }
            Capability::BlueprintPush => {
                "Disabled: Configurator Blueprints orchestrate devices via Apple-private \
                 `MCMetaData` and device-locking protocols."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn firmware_restore_is_enabled_for_validated_erase_only() {
        // Enabled on the strength of one hardware run: full destructive
        // Erase on an iPad12,1, 2026-12-03, booting 27.2.1/24B156.
        assert!(
            Capability::FirmwareRestoreIpsw.is_available(),
            "Erase restore completed on hardware and must no longer be gated"
        );
        let tip = Capability::FirmwareRestoreIpsw.tooltip();
        assert!(
            tip.contains("Erase") && tip.contains("validated on an iPad12,1"),
            "the tooltip must name the validated Erase path, got: {tip}"
        );
        assert!(tip.contains("2026-12-03"), "validation date missing: {tip}");
        assert!(
            tip.contains("Update") && tip.contains("NOT validated"),
            "the tooltip must say Update is not validated, got: {tip}"
        );
        assert!(tip.contains("preboard"), "preboard gap missing: {tip}");
        assert!(
            !tip.contains("Disabled:"),
            "the capability is enabled: {tip}"
        );
        assert!(
            !tip.contains("not implemented"),
            "nothing is missing for Erase; the tooltip must not say it is: {tip}"
        );
    }

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn firmware_restore_stays_disabled_where_the_usb_path_does_not_exist() {
        assert!(!Capability::FirmwareRestoreIpsw.is_available());
        let tip = Capability::FirmwareRestoreIpsw.tooltip();
        assert!(tip.contains("WinUSB"), "prerequisite missing: {tip}");
        assert!(
            tip.contains("Update") && tip.contains("not validated"),
            "{tip}"
        );
    }

    /// The audit's P1: Devices actions were stubs whose capabilities
    /// still reported `available`, so the buttons were live and their
    /// handlers fabricated output. Gate them off, and make the tooltip say
    /// why — a greyed button with a positive tooltip would not have fixed it.
    /// Restart has since gained a real MCInstall path (see
    /// `restart_device` in mobile_config) and left this set; Syslog
    /// likewise (`syslog_next_line`), AFC (`afc_list`), and recovery
    /// entry (`enter_recovery`). No capability remains in the stub set;
    /// this test pins the invariant for a future stub.
    #[test]
    fn the_stub_actions_are_gated_off_and_say_why() {
        // Empty today: every capability above `false` arms documents
        // itself inline. Kept so a future stub lands here instead of
        // reporting `available` with a fabricating handler.
        let stub_set: [Capability; 0] = [];
        for cap in stub_set {
            assert!(
                !cap.is_available(),
                "{cap:?} has no device path in this build and must not be offered"
            );
            let tip = cap.tooltip();
            assert!(
                tip.contains("Not implemented in this build"),
                "the tooltip for {cap:?} must say why it is disabled, got: {tip}"
            );
        }
    }

    #[test]
    fn restore_tooltip_does_not_claim_the_feature_is_impossible() {
        // The old tooltip said restore was impossible off a Mac, which
        // was true of the C idevicerestore and false of the Rust stack we
        // now use. A tooltip that overstates a limitation sends the
        // operator looking for a Mac they do not need.
        let tip = Capability::FirmwareRestoreIpsw.tooltip();
        assert!(
            !tip.contains("impossible") && !tip.contains("break across iOS versions"),
            "stale limitation claim in tooltip: {tip}"
        );
    }

    #[test]
    fn workbench_capabilities_are_available() {
        // Only the ones the build actually implements. EnterRecovery
        // was listed here while its handler was a stub — that
        // assertion was itself the bug (it pinned "available" for a
        // button that fabricated its output).
        // `the_stub_actions_are_gated_off_and_say_why` pins the other half.
        // RestartDevice, SyslogTail, AfcBrowse, and EnterRecovery
        // joined this set once their services shipped real device
        // paths with tests.
        for cap in [
            Capability::EnumerateDevices,
            Capability::DeviceInfo,
            Capability::PairDevice,
            Capability::RestartDevice,
            Capability::SyslogTail,
            Capability::AfcBrowse,
            Capability::EnterRecovery,
        ] {
            assert!(cap.is_available(), "{cap:?} should be available");
        }
    }

    #[test]
    fn apple_closed_capabilities_are_unavailable() {
        for cap in [
            Capability::ConfigureViaAppleConfiguratorCert,
            Capability::EnterDfu,
            Capability::ExitDfu,
            Capability::AppInstallViaConfiguratorSign,
            Capability::BlueprintPush,
        ] {
            assert!(!cap.is_available(), "{cap:?} should be unavailable");
        }
    }

    #[test]
    fn enrollment_capabilities_follow_their_transport() {
        // Supervise/EnrollMdm are only offered because the MCInstall
        // transport exists and was exercised against real hardware
        // (iPad7,11, 2026-11-12: GetCloudConfiguration -> Acknowledged).
        // DeviceReset uses the same MCInstall service (`EraseDevice`).
        for cap in [
            Capability::Supervise,
            Capability::EnrollMdm,
            Capability::DeviceReset,
        ] {
            assert!(
                cap.is_available(),
                "{cap:?} has a verified transport and should be offered"
            );
        }
        // Managed Wi-Fi is built, stored and installed by the orchestrator,
        // so the old "no builder and no UI yet" gate is now a lie.
        let cap = Capability::StoreWifiProfile;
        assert!(
            cap.is_available(),
            "{cap:?} ships (org set-wifi + Configure… dialog + enrollment install)"
        );
        assert!(
            !cap.tooltip().contains("orchestrator")
                && !cap.tooltip().contains("no builder")
                && !cap.tooltip().contains("no UI"),
            "{cap:?} still denies the feature, which now ships: {}",
            cap.tooltip()
        );
    }

    #[test]
    fn tooltips_are_non_empty() {
        for cap in [
            Capability::EnumerateDevices,
            Capability::DeviceInfo,
            Capability::Supervise,
            Capability::FirmwareRestoreIpsw,
        ] {
            assert!(!cap.tooltip().is_empty(), "{cap:?} has no tooltip");
        }
    }

    /// Every variant accounted for by name, so a new capability
    /// cannot land without a row in this test (and therefore a
    /// decision about gating, tooltips, and surfacing).
    const ALL: [Capability; 17] = [
        Capability::EnumerateDevices,
        Capability::DeviceInfo,
        Capability::PairDevice,
        Capability::AfcBrowse,
        Capability::SyslogTail,
        Capability::RestartDevice,
        Capability::EnterRecovery,
        Capability::Supervise,
        Capability::EnrollMdm,
        Capability::StoreWifiProfile,
        Capability::DeviceReset,
        Capability::FirmwareRestoreIpsw,
        Capability::ConfigureViaAppleConfiguratorCert,
        Capability::EnterDfu,
        Capability::ExitDfu,
        Capability::AppInstallViaConfiguratorSign,
        Capability::BlueprintPush,
    ];

    /// The capability table must not drift from reality in either
    /// direction: a feature that reports `available` with no call
    /// site gating on it is a button that fabricates output (the
    /// original P1), and a feature that reports `unavailable` with
    /// a positive tooltip is a greyed button that lies about why.
    /// `SURFACED_CAPABILITIES` (About) plus a named gate arm below
    /// account for every available variant; `FirmwareRestoreIpsw`
    /// is the one cfg-gated arm (available on Linux, where the
    /// restore path is real, unavailable elsewhere).
    #[test]
    fn every_variant_is_gated_or_explained() {
        // Surfaced = listed on About. Available-but-never-surfaced
        // needs a gate arm below naming where the call site is.
        let surfaced = crate::ui::about::SURFACED_CAPABILITIES;
        for cap in ALL {
            if cap.is_available() {
                let on_about = surfaced.iter().any(|(_, c)| *c == cap);
                let gated = matches!(
                    cap,
                    Capability::EnumerateDevices
                        | Capability::DeviceInfo
                        | Capability::PairDevice
                        | Capability::AfcBrowse
                        | Capability::SyslogTail
                        | Capability::RestartDevice
                        | Capability::EnterRecovery
                        | Capability::Supervise
                        | Capability::EnrollMdm
                        | Capability::DeviceReset
                        | Capability::FirmwareRestoreIpsw
                );
                assert!(
                    on_about || gated,
                    "{cap:?} reports available but is neither surfaced on About \
                     nor named with a call-site gate here — pin it to its transport"
                );
                assert!(
                    !cap.tooltip().starts_with("Disabled:"),
                    "{cap:?} is available but its tooltip says Disabled: {}",
                    cap.tooltip()
                );
            } else {
                assert!(
                    cap.tooltip().starts_with("Disabled:"),
                    "{cap:?} is unavailable but its tooltip does not say why: {}",
                    cap.tooltip()
                );
            }
        }
        // The cfg-gated arm: available exactly where the restore
        // transport exists (Linux). Pinned here so a platform flip
        // is a deliberate, reviewed change, not drift.
        #[cfg(target_os = "linux")]
        assert!(Capability::FirmwareRestoreIpsw.is_available());
        #[cfg(not(target_os = "linux"))]
        assert!(!Capability::FirmwareRestoreIpsw.is_available());
    }
}
