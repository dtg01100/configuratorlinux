//! lockdown device-info reader (Phase 1).
//!
//! Per `docs/specs/lockdown-keys.md`. The full key list, types, and semantics
//! live in that spec. This module: typed struct + a `fetch` that reads every
//! key through a `LockdownHandle` (the trait wrapper from `idevice_trait.rs`).

use crate::device::idevice_trait::{DeviceError, LockdownHandle};
use plist::Value;
use serde::{Deserialize, Serialize};

/// Parsed result of a lockdown device-info query.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub udid: String,
    pub device_name: Option<String>,
    pub product_type: Option<String>,
    pub product_version: Option<String>,
    pub build_version: Option<String>,
    pub serial_number: Option<String>,
    pub model_number: Option<String>,
    pub hardware_model: Option<String>,
    pub device_class: Option<String>,
    pub activation_state: Option<String>,
    pub is_supervised: Option<bool>,
    pub organization_name: Option<String>,
    pub organization_magic: Option<String>,
    pub wifi_mac_address: Option<String>,
    pub brick_state: Option<bool>,
}

impl DeviceInfo {
    #[cfg(test)]
    pub fn partial(udid: &str) -> Self {
        Self {
            udid: udid.to_string(),
            ..Default::default()
        }
    }

    pub fn render_kv(&self) -> String {
        let mut out = String::new();
        let mut emit = |k: &str, v: &str| {
            out.push_str(&format!("{k:<22}{v}\n"));
        };
        let s = |o: &Option<String>| o.clone().unwrap_or_else(|| "—".into());
        let b = |o: &Option<bool>| match o {
            Some(true) => "true".to_string(),
            Some(false) => "false".to_string(),
            None => "—".to_string(),
        };
        emit("DeviceName", &s(&self.device_name));
        emit("ProductType", &s(&self.product_type));
        emit("ProductVersion", &s(&self.product_version));
        emit("BuildVersion", &s(&self.build_version));
        emit("SerialNumber", &s(&self.serial_number));
        emit("UniqueDeviceID", &self.udid);
        emit("ModelNumber", &s(&self.model_number));
        emit("HardwareModel", &s(&self.hardware_model));
        emit("DeviceClass", &s(&self.device_class));
        emit("ActivationState", &s(&self.activation_state));
        emit("IsSupervised", &b(&self.is_supervised));
        emit("OrganizationName", &s(&self.organization_name));
        emit("OrganizationMagic", &s(&self.organization_magic));
        emit("WiFiMACAddress", &s(&self.wifi_mac_address));
        emit("BrickState", &b(&self.brick_state));
        out
    }
}

/// Read every documented lockdown key. Missing keys are tolerated (set to
/// `None`) so devices with older iOS versions that don't expose newer keys
/// don't fail the whole fetch.
pub async fn fetch(lockdown: &LockdownHandle) -> Result<DeviceInfo, DeviceError> {
    let udid = match lockdown.get_value("UniqueDeviceID").await? {
        Value::String(s) => s,
        v => {
            return Err(DeviceError::Lockdown(format!(
                "UniqueDeviceID was not a string: {v:?}"
            )))
        }
    };
    let mut info = DeviceInfo {
        udid,
        ..Default::default()
    };
    info.device_name = opt_string(lockdown, "DeviceName").await?;
    info.product_type = opt_string(lockdown, "ProductType").await?;
    info.product_version = opt_string(lockdown, "ProductVersion").await?;
    info.build_version = opt_string(lockdown, "BuildVersion").await?;
    info.serial_number = opt_string(lockdown, "SerialNumber").await?;
    info.model_number = opt_string(lockdown, "ModelNumber").await?;
    info.hardware_model = opt_string(lockdown, "HardwareModel").await?;
    info.device_class = opt_string(lockdown, "DeviceClass").await?;
    info.activation_state = opt_string(lockdown, "ActivationState").await?;
    info.is_supervised = opt_bool(lockdown, "IsSupervised").await?;
    info.organization_name = opt_string(lockdown, "OrganizationName").await?;
    info.organization_magic = opt_string(lockdown, "OrganizationMagic").await?;
    info.wifi_mac_address = opt_string(lockdown, "WiFiMACAddress").await?;
    info.brick_state = opt_bool(lockdown, "BrickState").await?;
    Ok(info)
}

async fn opt_string(lockdown: &LockdownHandle, key: &str) -> Result<Option<String>, DeviceError> {
    match lockdown.get_value(key).await {
        Ok(Value::String(s)) => Ok(Some(s)),
        Ok(_) => Ok(None),
        Err(DeviceError::MissingKey(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn opt_bool(lockdown: &LockdownHandle, key: &str) -> Result<Option<bool>, DeviceError> {
    match lockdown.get_value(key).await {
        Ok(Value::Boolean(b)) => Ok(Some(b)),
        Ok(_) => Ok(None),
        Err(DeviceError::MissingKey(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

impl std::fmt::Display for DeviceInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.render_kv())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::idevice_trait::MockIdevice;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn build_handle(udid: &str, kvs: &[(&str, Value)]) -> LockdownHandle {
        let mut responses: HashMap<(String, String), Value> = HashMap::new();
        responses.insert(
            (udid.into(), "UniqueDeviceID".into()),
            Value::String(udid.into()),
        );
        for (k, v) in kvs {
            responses.insert((udid.into(), (*k).into()), v.clone());
        }
        let m = MockIdevice::default();
        m.build_handle(udid, responses)
    }

    #[tokio::test]
    async fn fetch_populates_every_key() {
        let h = build_handle(
            "udid-x",
            &[
                ("DeviceName", Value::String("Acme-iPad".into())),
                ("ProductType", Value::String("iPad13,4".into())),
                ("ProductVersion", Value::String("17.5.1".into())),
                ("IsSupervised", Value::Boolean(true)),
                ("OrganizationMagic", Value::String("7f3a1e62".into())),
            ],
        );
        let info = fetch(&h).await.unwrap();
        assert_eq!(info.udid, "udid-x");
        assert_eq!(info.device_name.as_deref(), Some("Acme-iPad"));
        assert_eq!(info.product_type.as_deref(), Some("iPad13,4"));
        assert_eq!(info.is_supervised, Some(true));
    }

    #[tokio::test]
    async fn fetch_tolerates_missing_keys() {
        let h = build_handle("udid-y", &[]);
        let info = fetch(&h).await.unwrap();
        assert_eq!(info.udid, "udid-y");
        assert!(info.device_name.is_none());
        assert!(info.is_supervised.is_none());
    }

    #[tokio::test]
    async fn a_transport_failure_is_not_swallowed_as_a_missing_key() {
        struct FailingLockdown;
        #[async_trait::async_trait]
        impl crate::device::idevice_trait::AsyncLockdown for FailingLockdown {
            async fn get_value(&self, key: &str) -> Result<Value, DeviceError> {
                if key == "UniqueDeviceID" {
                    return Ok(Value::String("udid-z".into()));
                }
                Err(DeviceError::Lockdown("device socket io failed".into()))
            }
            async fn start_service(
                &self,
                _name: &str,
            ) -> Result<
                Box<dyn crate::device::mobile_config::MobileConfigServiceLike>,
                DeviceError,
            > {
                Err(DeviceError::NotImplemented("stub"))
            }
            async fn syslog_next_line(&self) -> Result<Option<String>, DeviceError> {
                Err(DeviceError::NotImplemented("stub"))
            }
            async fn afc_list(
                &self,
                _path: &str,
            ) -> Result<Vec<crate::device::afc::AfcEntry>, DeviceError> {
                Err(DeviceError::NotImplemented("stub"))
            }
            async fn enter_recovery(&self) -> Result<(), DeviceError> {
                Err(DeviceError::NotImplemented("stub"))
            }
            async fn ensure_activated(&self) -> Result<bool, DeviceError> {
                Err(DeviceError::NotImplemented("stub"))
            }
        }
        let h = crate::device::LockdownHandle::new(Arc::new(FailingLockdown));
        let err = fetch(&h).await.unwrap_err();
        assert!(
            matches!(err, DeviceError::Lockdown(_)),
            "expected the transport error to propagate, got {err:?}"
        );
    }
}
