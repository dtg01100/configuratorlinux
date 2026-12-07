# Spec 2 — `.mobileconfig` schema + cloud config payload

**Status:** implementation-ready spec
**Authoritative for:** the `.mobileconfig` XML plist files we generate, the binary plist dict sent to `MobileConfigService.set_cloud_configuration`, and the Rust types/functions that produce both.
**Reference:** Phase 2 (`.mobileconfig` builder) and Phase 4 (`set_cloud_configuration` payload) of the implementation plan.

---

## Overview

Two distinct artifacts use plist syntax:

| Artifact | Format | Consumer | When |
|---|---|---|---|
| `.mobileconfig` profile file | XML plist (`<?xml ... ?><?>?><plist>...</plist>`) | `MobileConfigService.install_profile[_silent]` | Phase 4 — pushed to device at enrollment |
| Cloud config dict | binary plist (`bplist00...`) | `MobileConfigService.set_cloud_configuration` | Phase 4 — sent immediately before profile install |

Both are produced from the same `Org` struct (see [org-json-schema.md](./org-json-schema.md)).

> **Vendor profiles are authoritative.** When `Org.mdm_profile_base64` is present, enrollment uses those exact bytes. The profile's CMS signature, APNs `Topic`, and SCEP challenge are issued by the MDM server and cannot be derived from `ServerURL`. Part A below documents the generic fallback emitted by `profile build` for orgs without a vendor profile; enrollment does **not** install that fallback. It sets `MDMServerURL` in the cloud config and lets Setup Assistant enroll, or installs/stages the imported vendor profile.

> **Managed Wi-Fi is a separate profile.** `src/wifi.rs` builds or preserves a
> `com.apple.wifi.managed` `.mobileconfig` stored as
> `<config_dir>/orgs/<uuid>.wifi.mobileconfig` (0600). Enrollment installs it
> after supervision and before the MDM profile; it is not embedded in the MDM
> profile and is not part of `Org` JSON.

---

## Part A — `.mobileconfig` file

### Top-level structure

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <!-- Standard Apple payload envelope (every payload has these) -->
  <key>PayloadContent</key>
  <array>
    <!-- one or more sub-payloads (MDM + root cert + …) -->
  </array>
  <key>PayloadDisplayName</key>     <string>{{ org.name }} MDM Enrollment</string>
  <key>PayloadIdentifier</key>      <string>com.configuratorlinux.{{ org.id }}</string>
  <key>PayloadOrganization</key>    <string>{{ org.name }}</string>
  <key>PayloadRemovalDisallowed</key><{{ org.mdm_unremovable | ternary: "true", "false" }}/>
  <key>PayloadType</key>            <string>Configuration</string>
  <key>PayloadUUID</key>            <string>{{ upper(uuid v4) }}</string>
  <key>PayloadVersion</key>         <integer>1</integer>
</dict>
</plist>
```

### Sub-payloads (`PayloadContent`)

For a basic MDM-enrollment profile, we ship two sub-payloads:

#### 1. MDM payload (`com.apple.mdm`)

```xml
<dict>
  <key>PayloadType</key>           <string>com.apple.mdm</string>
  <key>PayloadVersion</key>        <integer>1</integer>
  <key>PayloadIdentifier</key>     <string>com.configuratorlinux.{{ org.id }}.mdm</string>
  <key>PayloadUUID</key>           <string>{{ upper(uuid v4) }}</string>
  <key>PayloadDisplayName</key>    <string>MDM</string>

  <!-- Required for MDM enrollment -->
  <key>ServerURL</key>             <string>{{ org.mdm_url }}</string>
  <key>CheckInURL</key>            <string>{{ org.mdm_url }}/checkin</string>
  <key>Topic</key>                 <string>com.apple.mgmt.configuratorlinux.{{ org.id }}</string>

  <!-- 8191 = 0x1FFF = all MDM rights -->
  <key>AccessRights</key>          <integer>8191</integer>

  <!-- The MDM server uses this cert to sign enrollment requests;
       UUID matches the PayloadUUID of the com.apple.security.root payload below -->
  <key>IdentityCertificateUUID</key><string>{{ mdmsigncert_uuid }}</string>
</dict>
```

#### 2. Root cert payload (`com.apple.security.root`)

Holds the org's MDM-signing cert. In v1 this is the same self-signed supervision cert (`root.pem`) used for the supervision identity, not a separate leaf.

```xml
<dict>
  <key>PayloadType</key>           <string>com.apple.security.root</string>
  <key>PayloadVersion</key>        <integer>1</integer>
  <key>PayloadIdentifier</key>     <string>com.configuratorlinux.{{ org.id }}.root</string>
  <key>PayloadUUID</key>           <string>{{ mdmsigncert_uuid }}</string>
  <key>PayloadDisplayName</key>    <string>{{ org.name }} Root CA</string>
  <key>PayloadCertificateFileName</key><string>{{ sanitize(org.name) }}.cer</string>

  <!-- The cert content (DER-encoded; the plist <data> value serializes it as base64) -->
  <key>PayloadContent</key>         <data>{{ root_der }}</data>
</dict>
```

> **Note on supervision cert vs MDM signing cert:** the supervision identity (`SupervisorHostCertificates` in the cloud config below) is what makes the device supervised. The MDM signing cert (here, `com.apple.security.root`) is what the MDM server uses to authenticate itself. v1 ships with a single self-signed CA cert (`root.pem` == `intermediate.pem`) used for both roles. v2 may split them.

### Field reference

| Key | Type | Required | Notes |
|---|---|---|---|
| `PayloadContent` | array of dict | yes | One or more sub-payloads |
| `PayloadDisplayName` | string | yes | Shown in Settings |
| `PayloadIdentifier` | string (reverse-DNS) | yes | Must be globally unique across this device |
| `PayloadOrganization` | string | no | Display org name |
| `PayloadRemovalDisallowed` | boolean | no | Honored only if MDM `removable=true`; set per org.mdm_unremovable |
| `PayloadType` | string | yes | Top-level is always `"Configuration"` |
| `PayloadUUID` | string (uppercase UUID) | yes | Unique per profile. Uppercase. |
| `PayloadVersion` | integer | yes | We use `1` |

### MDM payload sub-keys

| Key | Type | Required | Notes |
|---|---|---|---|
| `ServerURL` | string (URL) | yes | MDM endpoint |
| `CheckInURL` | string (URL) | yes | Same host, `/checkin` path |
| `Topic` | string | yes | Reverse-DNS form, stable per org |
| `AccessRights` | integer | yes | `8191` (all rights) for v1 |
| `IdentityCertificateUUID` | string (UUID) | yes | Matches `PayloadUUID` of `com.apple.security.root` payload |
| `CustomAttributes` | array of dict | no | Sent to MDM server at enrollment |

---

## Part B — Cloud config dict (binary plist)

Sent to `MobileConfigService.set_cloud_configuration` after `escalate()` succeeded (or before, depending on call ordering — verified against `pymobiledevice3/services/mobile_config.py`'s `supervise()` implementation).

### Structure

```rust
// represented as plist::Dictionary, serialized as binary plist
{
    "AllowPairing": true,
    "CloudConfigurationUIComplete": true,
    "ConfigurationSource": 2,
    "ConfigurationWasApplied": true,
    "IsMandatory": true,
    "IsMultiUser": false,
    "IsSupervised": true,
    "OrganizationMagic": "<org.id as UUID string>",       // required, identifies the org
    "OrganizationName": "<org.name>",
    "PostSetupProfileWasInstalled": true,
    "SupervisorHostCertificates": [<cert_der_bytes>],      // see below

    // Optional — included when set on the org:
    "MDMServerURL": "<org.mdm_url>",                       // only if not duplicating in .mobileconfig
    "SkipSetup": ["<AppleKey>", ...],                       // mapped from org.skip_setup_panes
    "IsMDMUnremovable": true                                // mirrors org.mdm_unremovable
}
```

### Cloud-config field reference

| Key | Type | Required | Source | Notes |
|---|---|---|---|---|
| `AllowPairing` | boolean | yes | hardcoded `true` | Permits pairing after supervised |
| `CloudConfigurationUIComplete` | boolean | yes | hardcoded `true` | Marks Setup Assistant step done |
| `ConfigurationSource` | integer | yes | hardcoded `2` | Apple-defined constant for Configurator-style |
| `ConfigurationWasApplied` | boolean | yes | hardcoded `true` | |
| `IsMandatory` | true | hardcoded `true` | Required for the device to accept the cloud config |
| `IsMultiUser` | boolean | yes | hardcoded `false` | v1 doesn't support shared iPad |
| `IsSupervised` | boolean | yes | hardcoded `true` | This is what makes the device supervised |
| `OrganizationMagic` | string (UUID) | yes | `org.id` | The org's identity |
| `OrganizationName` | string | yes | `org.name` | |
| `PostSetupProfileWasInstalled` | boolean | yes | hardcoded `true` | |
| `SupervisorHostCertificates` | array of bytes (DER) | yes | `org.supervision_chain.root_path` (DER-encoded) | The root CA that signs the supervision record. Just the root — iOS derives the chain. |
| `MDMServerURL` | string (URL) | optional | `org.mdm_url` | Only if not also embedded in the .mobileconfig MDM payload |
| `SkipSetup` | array of string | optional | mapped from `org.skip_setup_panes` | The Apple-pane keys, not the kebab-case user input. Mapped via `src/skip_setup.rs` (~60 entries, ported from the sibling ios-enroll tool). |
| `IsMDMUnremovable` | boolean | optional | `org.mdm_unremovable` | |

### `SupervisorHostCertificates` format

**DER bytes** of the root CA cert (NOT PEM, NOT the chain). iOS takes the root and walks the chain via the system trust store at enrollment time.

Generation:
```rust
// src/keybag.rs (or src/cert_chain.rs)
fn root_der(org: &Org) -> Result<Vec<u8>, CertError> {
    let pem = std::fs::read(&org.supervision_chain.as_ref().unwrap().root_path)?;
    let cert = openssl::x509::X509::from_pem(&pem)?;
    Ok(cert.to_der()?)
}
```

---

## Production pipeline (Phase 2/4 code structure)

```rust
// src/profile/mod.rs

pub struct ProfileBuilder<'a> {
    org: &'a Org,
}

impl<'a> ProfileBuilder<'a> {
    pub fn new(org: &'a Org) -> Self;

    /// Build the .mobileconfig file (XML plist) and write to disk.
    pub fn build_to_path(&self, path: &Path) -> Result<(), ProfileError>;

    /// Return the vendor-signed profile bytes when one was imported;
    /// otherwise build the generic XML plist fallback.
    pub fn build_bytes(&self) -> Result<Vec<u8>, ProfileError>;
}

// src/cloud_config.rs

pub struct CloudConfigPayload<'a> {
    org: &'a Org,
    skip_panes: Vec<&'a str>,
    include_mdm_url: bool,
    include_mdm_unremovable: bool,
}

impl<'a> CloudConfigPayload<'a> {
    pub fn new(org: &'a Org) -> Self;
    pub fn with_skip_setup<I>(self, panes: I) -> Self;
    pub fn with_mdm_url(self, include: bool) -> Self;
    pub fn with_mdm_unremovable(self, include: bool) -> Self;

    /// Build the dict, reading the root cert from disk for
    /// `SupervisorHostCertificates`.
    pub fn build(&self) -> Result<plist::Dictionary, CloudConfigError>;

    /// Serialize the cloud config to bytes (binary plist).
    pub fn to_bytes(&self) -> Result<Vec<u8>, CloudConfigError>;
}
```

### Generation order

1. `profile build <org-id>` produces the `.mobileconfig` from the org + supervision cert + MDM URL.
2. `enroll run` produces the cloud config from the org + (re-reads) supervision cert.
3. When an MDM vendor profile was imported (`Org.mdm_profile_base64`), enrollment installs/stages those exact bytes. Otherwise it sets `MDMServerURL` and lets Setup Assistant enroll; it never builds the fallback `.mobileconfig`.

### Errors

| Error | Cause | CLI exit |
|---|---|---|
| `OrgNotFound` | Store lookup fails before the builder runs | 2 |
| `ProfileError::NoChain` (`EnrollmentError::ChainNotGenerated` in `enroll run`) | `supervision_chain` is null | 5 |
| `ProfileError::Io` | Root PEM unreadable, or the output file cannot be written | 5 |
| `ProfileError::BadPem` | Root PEM is not valid/parseable | 5 |
| `ProfileError::Plist` | plist serialization fails | 5 |
| `ProfileError::MdmProfile` | Stored vendor profile is not valid base64 | 5 |

`profile build` maps every `ProfileError` variant to exit 5; `enroll run` maps `ChainNotGenerated` to exit 5. An invalid `mdm_url` is rejected earlier by `Org::load`/schema validation, not by these builders.

---

## Test fixtures (planned — not present yet)

These directories are not currently in the tree; the builders are exercised by in-module hermetic tests. A future fixture set would be:

`tests/fixtures/profiles/`:
- `valid-basic.mobileconfig` — minimal MDM-only profile, XML plist
- `valid-with-skip.mobileconfig` — has SkipSetup keys
- `valid-with-root.mobileconfig` — includes the `com.apple.security.root` sub-payload
- `invalid-missing-mdm-url.mobileconfig` — fails validation
- `invalid-duplicate-uuid.mobileconfig` — two sub-payloads sharing a UUID

`tests/fixtures/cloud_config/`:
- `valid-minimal.bin` — binary plist with required keys only
- `valid-with-skip.bin`
- `invalid-missing-orgmagic.bin`
- `invalid-bool-as-int.bin`

When added, hermetic tests would round-trip the builders and validate against the fixtures.