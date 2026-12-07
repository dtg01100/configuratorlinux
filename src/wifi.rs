//! Managed Wi-Fi profile construction and inspection.
//!
//! The device's MCInstall service accepts a standard `.mobileconfig` with
//! a `com.apple.wifi.managed` payload. Enrollment installs it after
//! supervision so the fresh device can reach SCEP/MDM during Setup
//! Assistant without manual Wi-Fi entry.

use base64::Engine;
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WifiError {
    #[error("Wi-Fi SSID is required")]
    EmptySsid,
    #[error("a password is required for {0} Wi-Fi")]
    EmptyPassword(String),
    #[error("unsupported Wi-Fi encryption {0:?} (use WPA, WPA2, WPA3, WEP, or None)")]
    UnknownEncryption(String),
    #[error("stored Wi-Fi profile is not valid base64: {0}")]
    InvalidBase64(String),
    #[error("plist serialization failed: {0}")]
    Plist(String),
}

/// Persisted Wi-Fi configuration. The profile bytes carry the password;
/// only the SSID and encryption type are duplicated as metadata for
/// display and editing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WifiConfig {
    pub profile_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption: Option<String>,
}

impl WifiConfig {
    pub fn from_profile_bytes(bytes: &[u8]) -> Self {
        Self {
            profile_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            ssid: parse_ssid(bytes),
            encryption: parse_encryption(bytes),
        }
    }

    pub fn from_credentials(
        org_name: &str,
        ssid: &str,
        password: &str,
        encryption: &str,
    ) -> Result<Self, WifiError> {
        let bytes = build_profile(org_name, ssid, password, encryption)?;
        Ok(Self {
            profile_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            ssid: Some(ssid.trim().to_string()),
            encryption: Some(normalize_encryption(encryption)?),
        })
    }

    pub fn profile_bytes(&self) -> Result<Vec<u8>, WifiError> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.profile_base64)
            .map_err(|e| WifiError::InvalidBase64(e.to_string()))
    }

    pub fn display_name(&self) -> String {
        self.ssid
            .clone()
            .or_else(|| self.profile_bytes().ok().and_then(|b| parse_ssid(&b)))
            .unwrap_or_else(|| "managed Wi-Fi".to_string())
    }
}

/// Build an unsigned managed Wi-Fi `.mobileconfig`.
pub fn build_profile(
    org_name: &str,
    ssid: &str,
    password: &str,
    encryption: &str,
) -> Result<Vec<u8>, WifiError> {
    let ssid = ssid.trim();
    if ssid.is_empty() {
        return Err(WifiError::EmptySsid);
    }
    let encryption = normalize_encryption(encryption)?;
    let open = encryption == "None";
    if !open && password.is_empty() {
        return Err(WifiError::EmptyPassword(encryption));
    }

    let network_uuid = Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let inner_uuid = Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let identifier = format!("com.apple.wifi.managed.{network_uuid}");

    let mut network = Dictionary::new();
    network.insert(
        "PayloadType".into(),
        Value::String("com.apple.wifi.managed".into()),
    );
    network.insert("PayloadVersion".into(), Value::Integer(1.into()));
    // The wrapper below carries `identifier`; every payload in a profile
    // must have its own identifier (mobileconfig-schema.md: "Must be
    // globally unique across this device"), so the inner Wi-Fi payload
    // gets a suffix.
    network.insert(
        "PayloadIdentifier".into(),
        Value::String(format!("{identifier}.wifi")),
    );
    network.insert("PayloadUUID".into(), Value::String(inner_uuid));
    network.insert("PayloadDisplayName".into(), Value::String(ssid.into()));
    network.insert("AutoJoin".into(), Value::Boolean(true));
    network.insert("EncryptionType".into(), Value::String(encryption.clone()));
    network.insert("SSID_STR".into(), Value::String(ssid.into()));
    if !open {
        network.insert("Password".into(), Value::String(password.into()));
    }

    let mut profile = Dictionary::new();
    profile.insert("PayloadType".into(), Value::String("Configuration".into()));
    profile.insert("PayloadVersion".into(), Value::Integer(1.into()));
    profile.insert("PayloadIdentifier".into(), Value::String(identifier));
    profile.insert("PayloadUUID".into(), Value::String(network_uuid));
    profile.insert("PayloadDisplayName".into(), Value::String(ssid.into()));
    profile.insert("PayloadOrganization".into(), Value::String(org_name.into()));
    profile.insert(
        "PayloadDescription".into(),
        Value::String(format!("Managed Wi-Fi for {org_name}")),
    );
    profile.insert(
        "PayloadContent".into(),
        Value::Array(vec![Value::Dictionary(network)]),
    );

    let mut bytes = Vec::new();
    plist::to_writer_xml(&mut bytes, &Value::Dictionary(profile))
        .map_err(|e| WifiError::Plist(e.to_string()))?;
    Ok(bytes)
}

pub fn normalize_encryption(value: &str) -> Result<String, WifiError> {
    let value = value.trim();
    if value.is_empty() {
        return Ok("WPA".into());
    }
    match value.to_ascii_lowercase().as_str() {
        "wpa" => Ok("WPA".into()),
        "wpa2" => Ok("WPA2".into()),
        "wpa3" => Ok("WPA3".into()),
        "wep" => Ok("WEP".into()),
        "none" | "open" => Ok("None".into()),
        _ => Err(WifiError::UnknownEncryption(value.into())),
    }
}

pub fn is_managed_wifi_profile(bytes: &[u8]) -> bool {
    wifi_payload(bytes).is_some()
}

pub fn parse_ssid(bytes: &[u8]) -> Option<String> {
    wifi_payload(bytes).and_then(|payload| {
        payload
            .get("SSID_STR")
            .and_then(Value::as_string)
            .map(str::to_string)
            .or_else(|| {
                payload
                    .get("PayloadDisplayName")
                    .and_then(Value::as_string)
                    .map(str::to_string)
            })
    })
}

pub fn parse_encryption(bytes: &[u8]) -> Option<String> {
    wifi_payload(bytes).and_then(|payload| {
        payload
            .get("EncryptionType")
            .and_then(Value::as_string)
            .map(str::to_string)
    })
}

fn wifi_payload(bytes: &[u8]) -> Option<Dictionary> {
    let value = plist::from_bytes::<Value>(bytes).ok()?;
    let profile = value.into_dictionary()?;
    let content = profile.get("PayloadContent")?.as_array()?;
    content
        .iter()
        .filter_map(Value::as_dictionary)
        .find(|payload| {
            payload
                .get("PayloadType")
                .and_then(Value::as_string)
                .is_some_and(|kind| kind == "com.apple.wifi.managed")
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(bytes: &[u8]) -> Dictionary {
        let value = plist::from_bytes::<Value>(bytes).unwrap();
        value
            .into_dictionary()
            .unwrap()
            .get("PayloadContent")
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_dictionary()
            .unwrap()
            .clone()
    }

    #[test]
    fn credentials_build_a_managed_wifi_payload() {
        let bytes = build_profile("Acme", "Acme-Corp", "secret", "wpa2").unwrap();
        let network = payload(&bytes);
        assert_eq!(
            network.get("PayloadType").and_then(Value::as_string),
            Some("com.apple.wifi.managed")
        );
        assert_eq!(
            network.get("SSID_STR").and_then(Value::as_string),
            Some("Acme-Corp")
        );
        assert_eq!(
            network.get("EncryptionType").and_then(Value::as_string),
            Some("WPA2")
        );
        assert_eq!(
            network.get("Password").and_then(Value::as_string),
            Some("secret")
        );
        assert_eq!(parse_ssid(&bytes).as_deref(), Some("Acme-Corp"));
        assert_eq!(parse_encryption(&bytes).as_deref(), Some("WPA2"));
    }

    /// Both payloads are installed by the device; a shared
    /// PayloadIdentifier makes the profile invalid (the schema requires
    /// every payload identifier to be unique on the device).
    #[test]
    fn wrapper_and_wifi_payload_have_distinct_identifiers() {
        let bytes = build_profile("Acme", "Acme-Corp", "secret", "wpa2").unwrap();
        let value: Value = plist::from_bytes(&bytes).unwrap();
        let profile = value.as_dictionary().unwrap();
        let network = payload(&bytes);
        let wrapper_id = profile
            .get("PayloadIdentifier")
            .and_then(Value::as_string)
            .unwrap();
        let network_id = network
            .get("PayloadIdentifier")
            .and_then(Value::as_string)
            .unwrap();
        assert_ne!(wrapper_id, network_id);
        assert!(network_id.starts_with(wrapper_id));
        assert_eq!(network_id, format!("{wrapper_id}.wifi"));
        // UUIDs were already distinct and must stay that way.
        assert_ne!(
            profile.get("PayloadUUID").and_then(Value::as_string),
            network.get("PayloadUUID").and_then(Value::as_string),
        );
    }

    #[test]
    fn open_network_omits_the_password() {
        let bytes = build_profile("Acme", "Guest", "", "none").unwrap();
        let network = payload(&bytes);
        assert_eq!(
            network.get("EncryptionType").and_then(Value::as_string),
            Some("None")
        );
        assert!(network.get("Password").is_none());
    }

    #[test]
    fn secured_network_requires_a_password() {
        assert_eq!(
            build_profile("Acme", "Acme-Corp", "", "WPA").unwrap_err(),
            WifiError::EmptyPassword("WPA".into())
        );
    }

    #[test]
    fn unknown_encryption_is_rejected() {
        assert!(matches!(
            build_profile("Acme", "Acme-Corp", "secret", "rot13"),
            Err(WifiError::UnknownEncryption(_))
        ));
    }

    #[test]
    fn signed_or_garbage_profiles_still_round_trip_byte_for_byte() {
        let config = WifiConfig::from_profile_bytes(b"not-a-plist-cms");
        assert_eq!(config.profile_bytes().unwrap(), b"not-a-plist-cms".to_vec());
        assert_eq!(config.ssid, None);
    }

    #[test]
    fn parse_ssid_returns_none_for_garbage() {
        assert_eq!(parse_ssid(b"not-a-plist"), None);
        assert!(!is_managed_wifi_profile(b"not-a-plist"));
    }

    #[test]
    fn a_plist_without_a_wifi_payload_is_not_a_wifi_profile() {
        let value = Value::Dictionary(Dictionary::from_iter([(
            String::from("PayloadContent"),
            Value::Array(vec![Value::Dictionary(Dictionary::from_iter([(
                String::from("PayloadType"),
                Value::String("com.apple.mdm".into()),
            )]))]),
        )]));
        let mut bytes = Vec::new();
        plist::to_writer_xml(&mut bytes, &value).unwrap();
        assert!(!is_managed_wifi_profile(&bytes));
    }
}
