//! Cloud config dict builder for `MobileConfigService.set_cloud_configuration`.
//!
//! Per [mobileconfig-schema.md §Part B](../docs/specs/mobileconfig-schema.md#part-b--cloud-config-dict-binary-plist):
//! this is a binary plist (`bplist00...`) shipped to the device
//! *immediately before* the .mobileconfig profile install. Its job
//! is to flip the device into supervised mode and tag it with our
//! org's identity.
//!
//! Wire format (sent wrapped in `{"RequestType": "SetCloudConfiguration",
//! "CloudConfiguration": <dict>}` — see [`crate::device::mobile_config`]):
//!
//! ```text
//! {
//!   "AllowPairing": true,
//!   "CloudConfigurationUIComplete": true,
//!   "ConfigurationSource": 2,
//!   "ConfigurationWasApplied": true,
//!   "IsMandatory": true,
//!   "IsMultiUser": false,
//!   "IsSupervised": true,
//!   "OrganizationMagic": "<org.id UUID>",
//!   "OrganizationName": "<org.name>",
//!   "PostSetupProfileWasInstalled": true,
//!   "SupervisorHostCertificates": [<root_der_bytes>],
//!   // Optional:
//!   "MDMServerURL": "<org.mdm_url>",
//!   "SkipSetup": ["AppleID", ...],
//!   "IsMDMUnremovable": true,
//! }
//! ```

use crate::org::Org;
use crate::profile::ProfileError;
use crate::skip_setup;
use plist::{Dictionary, Value};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CloudConfigError {
    #[error("plist serialize error: {0}")]
    Plist(String),
    #[error("skip-setup mapping: {0}")]
    SkipSetup(#[from] skip_setup::SkipSetupError),
    #[error("io error reading {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("pem parse error: {0}")]
    Pem(String),
}

impl From<ProfileError> for CloudConfigError {
    fn from(e: ProfileError) -> Self {
        match e {
            ProfileError::Plist(m) => CloudConfigError::Plist(m),
            ProfileError::Io { path, err } => CloudConfigError::Io { path, source: err },
            ProfileError::NoChain => CloudConfigError::Plist("org has no supervision chain".into()),
            ProfileError::BadPem(m) => CloudConfigError::Pem(m),
            ProfileError::MdmProfile(m) => CloudConfigError::Plist(m),
        }
    }
}

/// Builder for the supervised-enrollment cloud config dict. Holds
/// references so we don't need to clone the whole `Org` or copy large
/// cert blobs around.
pub struct CloudConfigPayload<'a> {
    org: &'a Org,
    skip_panes: Vec<&'a str>,
    include_mdm_url: bool,
    include_mdm_unremovable: bool,
}

impl<'a> CloudConfigPayload<'a> {
    pub fn new(org: &'a Org) -> Self {
        Self {
            org,
            skip_panes: Vec::new(),
            include_mdm_url: true,
            include_mdm_unremovable: false,
        }
    }

    /// Replace the mapped SkipSetup list. The strings are kebab-case
    /// names (see [`crate::skip_setup`]); they're translated to Apple's
    /// PascalCase keys at build time.
    pub fn with_skip_setup<I: IntoIterator<Item = &'a str>>(mut self, panes: I) -> Self {
        self.skip_panes = panes.into_iter().collect();
        self
    }

    /// When true (default), embed the org's `mdm_url` in the dict as
    /// `MDMServerURL`. Disable if the .mobileconfig already carries
    /// the MDM payload and we want to avoid duplication.
    #[cfg(test)]
    pub fn with_mdm_url(mut self, include: bool) -> Self {
        self.include_mdm_url = include;
        self
    }

    /// Mirror `org.mdm_unremovable` to the device as
    /// `IsMDMUnremovable`. The plan leaves this opt-in so v1 (which
    /// doesn't have an org-level default wired into the GUI yet) can
    /// opt out by passing `false`.
    #[cfg(test)]
    pub fn with_mdm_unremovable(mut self, include: bool) -> Self {
        self.include_mdm_unremovable = include;
        self
    }

    /// Compose the dict in memory. Cheap; doesn't touch disk.
    pub fn build(&self) -> Result<Dictionary, CloudConfigError> {
        let chain = self
            .org
            .supervision_chain
            .as_ref()
            .ok_or_else(|| CloudConfigError::Plist("org has no supervision chain".into()))?;

        let root_pem = std::fs::read(&chain.root_path).map_err(|e| CloudConfigError::Io {
            path: chain.root_path.clone(),
            source: e,
        })?;
        let parsed = pem::parse(&root_pem)
            .map_err(|e| CloudConfigError::Pem(format!("{}: {e}", chain.root_path.display())))?;
        let root_der = parsed.into_contents();

        let mut dict = Dictionary::new();
        // Required booleans per Part B. Hardcoded values; the
        // device rejects the cloud config if any of these is wrong.
        dict.insert("AllowPairing".into(), Value::Boolean(true));
        dict.insert("CloudConfigurationUIComplete".into(), Value::Boolean(true));
        dict.insert("ConfigurationSource".into(), Value::Integer(2.into()));
        dict.insert("ConfigurationWasApplied".into(), Value::Boolean(true));
        dict.insert("IsMandatory".into(), Value::Boolean(true));
        dict.insert("IsMultiUser".into(), Value::Boolean(false));
        dict.insert("IsSupervised".into(), Value::Boolean(true));
        dict.insert(
            "OrganizationMagic".into(),
            Value::String(self.org.id.hyphenated().to_string()),
        );
        dict.insert(
            "OrganizationName".into(),
            Value::String(self.org.name.clone()),
        );
        dict.insert("PostSetupProfileWasInstalled".into(), Value::Boolean(true));

        // SupervisorHostCertificates: array of DER cert bytes (NOT PEM).
        // The device walks the chain itself; we just supply the root.
        dict.insert(
            "SupervisorHostCertificates".into(),
            Value::Array(vec![Value::Data(root_der)]),
        );

        if self.include_mdm_url {
            dict.insert(
                "MDMServerURL".into(),
                Value::String(self.org.mdm_url.as_str().to_string()),
            );
        }

        if !self.skip_panes.is_empty() {
            let mut mapped: Vec<Value> = Vec::with_capacity(self.skip_panes.len());
            for &pane in &self.skip_panes {
                mapped.push(Value::String(skip_setup::map(pane)?.to_string()));
            }
            dict.insert("SkipSetup".into(), Value::Array(mapped));
        }

        if self.include_mdm_unremovable || self.org.mdm_unremovable {
            dict.insert("IsMDMUnremovable".into(), Value::Boolean(true));
        }

        Ok(dict)
    }

    /// Build the dict and serialize it as a binary plist. The format
    /// the device expects on the wire.
    #[cfg(test)]
    pub fn to_bytes(&self) -> Result<Vec<u8>, CloudConfigError> {
        let dict = self.build()?;
        let mut buf = Vec::<u8>::new();
        plist::to_writer_binary(&mut buf, &dict)
            .map_err(|e| CloudConfigError::Plist(e.to_string()))?;
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keychain::{generate_chain, KeychainOpts};
    use crate::org::SupervisionChain;
    use chrono::{TimeZone, Utc};
    use url::Url;
    use uuid::Uuid;

    fn seed_full_org(include_skip: bool) -> (Org, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let artifacts = generate_chain(
            tmp.path(),
            KeychainOpts {
                org_name: "Acme".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let chain = SupervisionChain {
            root_path: artifacts.root_path,
            intermediate_path: artifacts.intermediate_path,
            intermediate_key_path: artifacts.intermediate_key_path,
            root_fingerprint_sha256: artifacts.root_fingerprint_sha256,
            intermediate_fingerprint_sha256: artifacts.intermediate_fingerprint_sha256,
            root_not_after: artifacts.root_not_after,
            intermediate_not_after: artifacts.intermediate_not_after,
        };
        let mut skip = Vec::new();
        if include_skip {
            skip.push("appleid".to_string());
            skip.push("tos".to_string());
        }
        let org = Org {
            id: Uuid::parse_str("7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f").unwrap(),
            name: "Acme Corp".into(),
            mdm_url: Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            supervision_chain: Some(chain),
            skip_setup_panes: skip,
            mdm_unremovable: true,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            created_at: Utc.with_ymd_and_hms(2026, 10, 14, 11, 2, 47).unwrap(),
            updated_at: Utc.with_ymd_and_hms(2026, 10, 14, 11, 2, 47).unwrap(),
        };
        (org, tmp)
    }

    #[test]
    fn build_includes_required_keys() {
        let (org, _tmp) = seed_full_org(false);
        let dict = CloudConfigPayload::new(&org).build().unwrap();
        // Required hardcoded booleans
        assert_eq!(dict.get("AllowPairing"), Some(&Value::Boolean(true)));
        assert_eq!(
            dict.get("CloudConfigurationUIComplete"),
            Some(&Value::Boolean(true))
        );
        assert_eq!(
            dict.get("ConfigurationWasApplied"),
            Some(&Value::Boolean(true))
        );
        assert_eq!(dict.get("IsMandatory"), Some(&Value::Boolean(true)));
        assert_eq!(dict.get("IsMultiUser"), Some(&Value::Boolean(false)));
        assert_eq!(dict.get("IsSupervised"), Some(&Value::Boolean(true)));
        assert_eq!(
            dict.get("PostSetupProfileWasInstalled"),
            Some(&Value::Boolean(true))
        );
        // ConfigurationSource must be 2 (Apple constant for Configurator-style).
        assert_eq!(
            dict.get("ConfigurationSource"),
            Some(&Value::Integer(2.into()))
        );
        // Org identity
        assert_eq!(
            dict.get("OrganizationMagic"),
            Some(&Value::String(
                "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f".into()
            ))
        );
        assert_eq!(
            dict.get("OrganizationName"),
            Some(&Value::String("Acme Corp".into()))
        );
    }

    #[test]
    fn build_embeds_root_cert_der() {
        let (org, _tmp) = seed_full_org(false);
        let dict = CloudConfigPayload::new(&org).build().unwrap();
        let certs = dict
            .get("SupervisorHostCertificates")
            .and_then(|v| v.as_array())
            .expect("SupervisorHostCertificates must be an array");
        assert_eq!(certs.len(), 1);
        let cert_bytes = certs[0].as_data().expect("cert slot should be data");
        assert!(!cert_bytes.is_empty());
    }

    #[test]
    fn build_respects_skip_setup_mapping() {
        let (org, _tmp) = seed_full_org(true);
        let dict = CloudConfigPayload::new(&org)
            .with_skip_setup(["appleid", "tos"])
            .build()
            .unwrap();
        let skip = dict
            .get("SkipSetup")
            .and_then(|v| v.as_array())
            .expect("SkipSetup array");
        let strings: Vec<String> = skip
            .iter()
            .map(|v| v.as_string().unwrap().to_string())
            .collect();
        assert_eq!(strings, vec!["AppleID".to_string(), "TOS".to_string()]);
    }

    #[test]
    fn build_rejects_unknown_skip_setup_pane() {
        let (org, _tmp) = seed_full_org(false);
        let dict = CloudConfigPayload::new(&org)
            .with_skip_setup(["not-a-real-pane"])
            .build();
        assert!(matches!(dict, Err(CloudConfigError::SkipSetup(_))));
    }

    #[test]
    fn build_includes_mdm_url_by_default() {
        let (org, _tmp) = seed_full_org(false);
        let dict = CloudConfigPayload::new(&org).build().unwrap();
        assert_eq!(
            dict.get("MDMServerURL"),
            Some(&Value::String("https://mdm.acme.example.com/mdm".into()))
        );
    }

    #[test]
    fn build_can_omit_mdm_url() {
        let (org, _tmp) = seed_full_org(false);
        let dict = CloudConfigPayload::new(&org)
            .with_mdm_url(false)
            .build()
            .unwrap();
        assert!(dict.get("MDMServerURL").is_none());
    }

    #[test]
    fn build_respects_mdm_unremovable_flag() {
        let (org, _tmp) = seed_full_org(false);
        let dict = CloudConfigPayload::new(&org)
            .with_mdm_unremovable(true)
            .build()
            .unwrap();
        assert_eq!(dict.get("IsMDMUnremovable"), Some(&Value::Boolean(true)));
    }

    #[test]
    fn build_fails_when_org_has_no_chain() {
        let (mut org, _tmp) = seed_full_org(false);
        org.supervision_chain = None;
        let res = CloudConfigPayload::new(&org).build();
        assert!(matches!(res, Err(CloudConfigError::Plist(_))));
    }

    #[test]
    fn to_bytes_round_trips_through_plist() {
        let (org, _tmp) = seed_full_org(true);
        let bytes = CloudConfigPayload::new(&org)
            .with_skip_setup(["appleid"])
            .to_bytes()
            .unwrap();
        // Binary plist starts with magic "bplist00".
        assert_eq!(&bytes[..8], b"bplist00");
        let parsed: Value = plist::from_bytes(&bytes).unwrap();
        let dict = parsed.into_dictionary().expect("dict");
        assert_eq!(dict.get("IsSupervised"), Some(&Value::Boolean(true)));
        assert_eq!(
            dict.get("OrganizationMagic"),
            Some(&Value::String(
                "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f".into()
            ))
        );
        let skip = dict.get("SkipSetup").and_then(|v| v.as_array()).unwrap();
        assert_eq!(skip.len(), 1);
        assert_eq!(skip[0].as_string().unwrap(), "AppleID");
    }
}
