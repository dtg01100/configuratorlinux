//! Skip-setup-pane name resolution.
//!
//! Per [pymobiledevice3's reference SkipSetup values][1] and the
//! `apple_device_cli/supervised.py` `SKIP_SETUP_MAPPING`. Our `Org`
//! struct stores user-friendly kebab-case pane names (e.g. `appleid`)
//! so they survive JSON serialization without quoting; the device
//! expects Apple's PascalCase keys (`AppleID`). This module does the
//! translation and rejects unknown keys so the user gets a clear error
//! rather than a silent oversight on the device.
//!
//! [1]: `pymobiledevice3/services/mobile_config.py` (the canonical `SkipSetup` array inside `MobileConfigService.supervise`).

use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SkipSetupError {
    #[error("unknown skip-setup pane: {0:?}")]
    Unknown(String),
}

/// Look up Apple's pane key for a given kebab-case name.
///
/// Returns `Err(SkipSetupError::Unknown)` for any name we don't
/// recognize. The caller should surface that as a configuration
/// error — silently ignoring would leave a pane on the device that
/// the user thought they were skipping.
pub fn map(kebab: &str) -> Result<&'static str, SkipSetupError> {
    let key = kebab.to_ascii_lowercase();
    let result = match key.as_str() {
        "location" => "Location",
        "restore" => "Restore",
        "sim-setup" => "SIMSetup",
        "android" => "Android",
        "appleid" => "AppleID",
        "intended-user" => "IntendedUser",
        "siri" => "Siri",
        "screentime" => "ScreenTime",
        "diagnostics" => "Diagnostics",
        "software-update" => "SoftwareUpdate",
        "passcode" => "Passcode",
        "touchid" => "Biometric",
        "apple-pay" => "Payment",
        "zoom" => "Zoom",
        "language" => "Language",
        "region" => "Region",
        "appearance" => "Appearance",
        "language-and-locale" => "LanguageAndLocale",
        "express-language" => "ExpressLanguage",
        "true-tone" => "TrueToneDisplay",
        "phone-number-permission" => "MessagingActivationUsingPhoneNumber",
        "home-button" => "HomeButtonSensitivity",
        "screen-saver" => "ScreenSaver",
        "tap-to-setup" => "TapToSetup",
        "preferred-language-setup" => "PreferredLanguage",
        "keyboard-setup" => "Keyboard",
        "dictation-setup" => "SpokenLanguage",
        "watch-migration" => "WatchMigration",
        "feature-highlights" => "DisplayTone",
        "tv-provider" => "TVProviderSignIn",
        "tv-home-screen-sync" => "TVHomeScreenSync",
        "privacy" => "Privacy",
        "where-is-this-apple-tv" => "TVRoom",
        "imessage-and-facetime" => "iMessageAndFaceTime",
        "app-store" => "AppStore",
        "safety" => "Safety",
        "multitasking" => "Multitasking",
        "action-button" => "ActionButton",
        "apple-intelligence" => "Intelligence",
        "camera-controls" => "CameraButton",
        "terms-of-address" => "TermsOfAddress",
        "accessibility-appearance" => "AccessibilityAppearance",
        "welcome" => "Welcome",
        "restore-completed" => "RestoreCompleted",
        "update-completed" => "UpdateCompleted",
        "accessibility" => "Accessibility",
        "tos" => "TOS",
        "cloud-storage" => "CloudStorage",
        "onboarding" => "OnBoarding",
        "wifi" => "WiFi",
        "display" => "Display",
        "tone" => "Tone",
        "filevault" => "FileVault",
        "icloud-storage" => "iCloudStorage",
        "icloud-diagnostics" => "iCloudDiagnostics",
        "registration" => "Registration",
        "device-to-device-migration" => "DeviceToDeviceMigration",
        "unlock-with-watch" => "UnlockWithWatch",
        "all" => "All",
        "avatar" => "Avatar",
        "device-protection" => "DeviceProtection",
        "lockdown-mode" => "LockdownMode",
        "wallpaper" => "Wallpaper",
        "web-content-filtering" => "WebContentFiltering",
        "age-based-safety" => "AgeBasedSafetySettings",
        "tips" => "Tips",
        other => return Err(SkipSetupError::Unknown(other.to_string())),
    };
    Ok(result)
}

/// Common preset sets, mirroring ios-enroll's `skip_panes.py`.
/// `all` contains every real pane name but not the preset keyword itself.
pub fn preset(name: &str) -> Option<&'static [&'static str]> {
    match name.to_ascii_lowercase().as_str() {
        "minimal" => Some(&[
            "appleid",
            "language",
            "region",
            "appearance",
            "language-and-locale",
            "express-language",
            "restore-completed",
            "update-completed",
        ]),
        "standard" => Some(&[
            "restore-completed",
            "update-completed",
            "appleid",
            "passcode",
            "siri",
            "location",
            "home-button",
            "tos",
            "touchid",
            "apple-pay",
            "screentime",
            "diagnostics",
            "software-update",
            "privacy",
            "onboarding",
            "watch-migration",
            "registration",
            "cloud-storage",
            "device-to-device-migration",
        ]),
        "all" => Some(ALL_PANES),
        _ => None,
    }
}

const ALL_PANES: &[&str] = &[
    "location",
    "restore",
    "sim-setup",
    "android",
    "appleid",
    "intended-user",
    "siri",
    "screentime",
    "diagnostics",
    "software-update",
    "passcode",
    "touchid",
    "apple-pay",
    "zoom",
    "language",
    "region",
    "appearance",
    "language-and-locale",
    "express-language",
    "true-tone",
    "phone-number-permission",
    "home-button",
    "screen-saver",
    "tap-to-setup",
    "preferred-language-setup",
    "keyboard-setup",
    "dictation-setup",
    "watch-migration",
    "feature-highlights",
    "tv-provider",
    "tv-home-screen-sync",
    "privacy",
    "where-is-this-apple-tv",
    "imessage-and-facetime",
    "app-store",
    "safety",
    "multitasking",
    "action-button",
    "apple-intelligence",
    "camera-controls",
    "terms-of-address",
    "accessibility-appearance",
    "welcome",
    "restore-completed",
    "update-completed",
    "accessibility",
    "tos",
    "cloud-storage",
    "onboarding",
    "wifi",
    "display",
    "tone",
    "filevault",
    "icloud-storage",
    "icloud-diagnostics",
    "registration",
    "device-to-device-migration",
    "unlock-with-watch",
    "avatar",
    "device-protection",
    "lockdown-mode",
    "wallpaper",
    "web-content-filtering",
    "age-based-safety",
    "tips",
];

/// Return the full set of recognized kebab-case names. Useful for
/// `enroll validate` and `--help` listings.
pub fn known_names() -> &'static [&'static str] {
    &[
        "location",
        "restore",
        "sim-setup",
        "android",
        "appleid",
        "intended-user",
        "siri",
        "screentime",
        "diagnostics",
        "software-update",
        "passcode",
        "touchid",
        "apple-pay",
        "zoom",
        "language",
        "region",
        "appearance",
        "language-and-locale",
        "express-language",
        "true-tone",
        "phone-number-permission",
        "home-button",
        "screen-saver",
        "tap-to-setup",
        "preferred-language-setup",
        "keyboard-setup",
        "dictation-setup",
        "watch-migration",
        "feature-highlights",
        "tv-provider",
        "tv-home-screen-sync",
        "privacy",
        "where-is-this-apple-tv",
        "imessage-and-facetime",
        "app-store",
        "safety",
        "multitasking",
        "action-button",
        "apple-intelligence",
        "camera-controls",
        "terms-of-address",
        "accessibility-appearance",
        "welcome",
        "restore-completed",
        "update-completed",
        "accessibility",
        "tos",
        "cloud-storage",
        "onboarding",
        "wifi",
        "display",
        "tone",
        "filevault",
        "icloud-storage",
        "icloud-diagnostics",
        "registration",
        "device-to-device-migration",
        "unlock-with-watch",
        "all",
        "avatar",
        "device-protection",
        "lockdown-mode",
        "wallpaper",
        "web-content-filtering",
        "age-based-safety",
        "tips",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_kebabs_resolve() {
        assert_eq!(map("appleid").unwrap(), "AppleID");
        assert_eq!(map("tos").unwrap(), "TOS");
        assert_eq!(map("touchid").unwrap(), "Biometric");
        assert_eq!(map("wifi").unwrap(), "WiFi");
        assert_eq!(map("filevault").unwrap(), "FileVault");
        assert_eq!(map("icloud-storage").unwrap(), "iCloudStorage");
    }

    #[test]
    fn mapping_is_case_insensitive() {
        assert_eq!(map("AppleID").unwrap(), "AppleID");
        assert_eq!(map("WIFI").unwrap(), "WiFi");
    }

    #[test]
    fn unknown_key_fails() {
        assert_eq!(
            map("not-a-real-pane"),
            Err(SkipSetupError::Unknown("not-a-real-pane".into()))
        );
    }

    #[test]
    fn known_names_list_is_complete() {
        // Defensive: every name in `known_names()` must round-trip
        // through `map()` successfully. Catches accidental mismatches
        // when one side is edited and the other is not.
        let names = known_names();
        for &n in names {
            assert!(
                map(n).is_ok(),
                "known_names() contains {n:?} but map() rejects it"
            );
        }
    }

    #[test]
    fn at_least_sixty_mappings() {
        // The plan requires ~60 entries. We have a defensive minimum
        // — if more are added in the future this still passes; if
        // entries are removed in error, this catches the drift.
        assert!(
            known_names().len() >= 60,
            "expected at least 60 skip-setup entries; got {}",
            known_names().len()
        );
    }
}
