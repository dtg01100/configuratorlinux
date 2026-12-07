# Phase 3 — Supervision cert chain (detailed)

**Status:** implementation-ready
**Builds on:** Phase 2 (OrgStore ready). Phase 1 not required.
**Specs referenced:** [mobileconfig-schema.md §SupervisorHostCertificates](../specs/mobileconfig-schema.md), [cli-reference.md §enroll init](../specs/cli-reference.md).

**Goal recap:** generate the supervision cert chain (root CA + intermediate) that signs the supervision profile. Pure local computation — no device needed.

---

## Task 3.1: `rcgen` API verification

**Files:** `Cargo.toml`.

**Step 1:** Confirm `rcgen = "0.13"` (or update). Look at the API:

```bash
find ~/.cargo/registry/src -path '*rcgen-0.13*' -name 'lib.rs' | xargs head -100
```

Record: `rcgen::CertificateParams::new()`, `Certificate::serialize_pem()`, `KeyPair::generate()`, etc.

**Step 2:** `cargo check` builds.

**Commit:** `chore(deps): confirm rcgen 0.13 API surface`

---

## Task 3.2: `Keychain` module in `src/keychain.rs`

**Files:** Create `src/keychain.rs`.

**Step 1: Failing test**

```rust
#[test]
fn root_signs_intermediate() {
    let chain = generate_chain(KeychainOpts::default()).unwrap();
    let root_pem = std::fs::read(&chain.root_path).unwrap();
    let int_pem = std::fs::read(&chain.intermediate_path).unwrap();
    // openssl verify -CAfile root.pem intermediate.pem
    let status = std::process::Command::new("openssl")
        .args(["verify", "-CAfile"])
        .arg(&chain.root_path)
        .arg(&chain.intermediate_path)
        .status()
        .unwrap();
    assert!(status.success());
}
```

**Step 2: Implement**

```rust
// src/keychain.rs
use chrono::{Duration as ChronoDuration, Utc};
use rcgen::{Certificate, CertificateParams, DistinguishedName, DnType, KeyPair, BasicConstraints, KeyUsagePurpose};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct KeychainOpts {
    pub root_validity: std::time::Duration,  // default: 10 years
    pub intermediate_validity: std::time::Duration,  // default: 1 year
    pub org_name: String,
}

impl Default for KeychainOpts {
    fn default() -> Self {
        Self {
            root_validity: std::time::Duration::from_secs(60 * 60 * 24 * 365 * 10),
            intermediate_validity: std::time::Duration::from_secs(60 * 60 * 24 * 365),
            org_name: "<org-name>".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeychainArtifacts {
    pub root_path: PathBuf,
    pub intermediate_path: PathBuf,
    pub intermediate_key_path: PathBuf,
    pub root_fingerprint_sha256: String,
    pub intermediate_fingerprint_sha256: String,
    pub root_not_after: chrono::DateTime<Utc>,
    pub intermediate_not_after: chrono::DateTime<Utc>,
}

pub fn generate_chain(dir: &Path, opts: KeychainOpts) -> Result<KeychainArtifacts, KeychainError> {
    std::fs::create_dir_all(dir)?;

    // Root
    let root_key = KeyPair::generate()?;
    let mut root_params = CertificateParams::new(vec!["configuratorlinux-supervisor-root".into()])?;
    root_params.distinguished_name = {
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, format!("{} Supervisor Root", opts.org_name));
        dn.push(DnType::OrganizationName, opts.org_name.clone());
        dn
    };
    root_params.is_ca = rcgen::IsCa::Ca(BasicConstraints::constrained());
    root_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let root_not_after = Utc::now() + ChronoDuration::from_std(opts.root_validity).unwrap();
    root_params.not_after = root_not_after;
    let root_cert = root_params.self_signed(&root_key)?;

    // Intermediate (signed by root)
    let int_key = KeyPair::generate()?;
    let mut int_params = CertificateParams::new(vec!["configuratorlinux-supervisor-intermediate".into()])?;
    int_params.distinguished_name = {
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, format!("{} Supervisor Intermediate", opts.org_name));
        dn.push(DnType::OrganizationName, opts.org_name.clone());
        dn
    };
    int_params.is_ca = rcgen::IsCa::Ca(BasicConstraints::constrained());
    int_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
    let int_not_after = Utc::now() + ChronoDuration::from_std(opts.intermediate_validity).unwrap();
    int_params.not_after = int_not_after;
    let int_cert = int_params.signed_by(&int_key, &root_cert, &root_key)?;

    // Write files
    let root_path = dir.join("root.pem");
    let int_path = dir.join("intermediate.pem");
    let int_key_path = dir.join("intermediate.key");
    std::fs::write(&root_path, root_cert.pem())?;
    std::fs::write(&int_path, int_cert.pem())?;
    std::fs::write(&int_key_path, int_key.serialize_pem())?;

    // Fingerprints
    let root_fp = fingerprint_sha256(root_cert.der().as_bytes());
    let int_fp = fingerprint_sha256(int_cert.der().as_bytes());

    Ok(KeychainArtifacts {
        root_path, intermediate_path: int_path, intermediate_key_path: int_key_path,
        root_fingerprint_sha256: root_fp, intermediate_fingerprint_sha256: int_fp,
        root_not_after, intermediate_not_after: int_not_after,
    })
}

fn fingerprint_sha256(der: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(der);
    let out = h.finalize();
    out.iter().map(|b| format!("{:02x}", b)).collect()
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(keychain): generate root + intermediate supervision cert chain`

---

## Task 3.3: `enroll init --org <uuid>` CLI subcommand

**Files:** Modify `src/cli/enroll.rs`.

**Step 1: Failing test**

```rust
#[tokio::test]
async fn enroll_init_populates_chain_in_org_json() {
    let tmp = tempfile::tempdir().unwrap();
    let store = OrgStore::new(tmp.path());
    let org = store.create("Acme", &"https://mdm.acme.example.com/mdm".parse().unwrap()).await.unwrap();
    enroll::init(&store, org.id, KeychainOpts::default()).await.unwrap();
    let reread = store.get(org.id).await.unwrap();
    let chain = reread.supervision_chain.expect("chain populated");
    assert!(chain.root_path.exists());
    assert!(chain.intermediate_path.exists());
    assert_eq!(chain.intermediate_fingerprint_sha256.len(), 64);
}
```

**Step 2: Implement**

```rust
// src/cli/enroll.rs
pub async fn init(store: &OrgStore, id: Uuid, opts: KeychainOpts) -> Result<Org, EnrollError> {
    let org = store.get(id).await?;
    let chain_dir = store.config_dir().join("supervision").join(org.id.hyphenated().to_string());
    let artifacts = keychain::generate_chain(&chain_dir, KeychainOpts { org_name: org.name.clone(), ..opts })?;
    let new_chain = SupervisionChain { /* fields from artifacts */ };
    store.update(id, OrgPatch { supervision_chain: Some(Some(new_chain)), ..Default::default() }).await
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(cli): enroll init subcommand`

---

## Task 3.4: `OrgStore` validation — fingerprint check

**Files:** Modify `src/org_store.rs`.

**Step 1: Failing test**

```rust
#[tokio::test]
async fn load_fails_if_fingerprint_drifted() {
    let tmp = tempfile::tempdir().unwrap();
    let store = OrgStore::new(tmp.path());
    let mut org = store.create("Acme", &"https://mdm.acme.example.com/mdm".parse().unwrap()).await.unwrap();
    org.supervision_chain = Some(SupervisionChain {
        root_path: tmp.path().join("root.pem"),
        intermediate_path: tmp.path().join("int.pem"),
        intermediate_key_path: tmp.path().join("int.key"),
        root_fingerprint_sha256: "0".repeat(64),  // wrong
        intermediate_fingerprint_sha256: "0".repeat(64),
        root_not_after: Utc::now() + ChronoDuration::days(3650),
        intermediate_not_after: Utc::now() + ChronoDuration::days(365),
    });
    std::fs::write(&org.supervision_chain.as_ref().unwrap().root_path, b"-----BEGIN CERTIFICATE-----\n...fake...\n-----END CERTIFICATE-----\n").unwrap();
    let result = store.get(org.id).await;
    assert!(matches!(result, Err(OrgError::FingerprintMismatch { .. })));
}
```

**Step 2: Implement**

```rust
// in OrgStore::get (and list)
fn verify_chain(chain: &SupervisionChain) -> Result<(), OrgError> {
    let root_der = pem_to_der(&std::fs::read(&chain.root_path)?)?;
    let fp = fingerprint_sha256(&root_der);
    if fp != chain.root_fingerprint_sha256 { return Err(OrgError::FingerprintMismatch { /* … */ }); }
    let int_der = pem_to_der(&std::fs::read(&chain.intermediate_path)?)?;
    let fp = fingerprint_sha256(&int_der);
    if fp != chain.intermediate_fingerprint_sha256 { return Err(OrgError::FingerprintMismatch { /* … */ }); }
    Ok(())
}
```

**Step 3: cargo test passes.**

**Commit:** `feat(org): OrgStore validates cert fingerprints on load`

---

## Task 3.5: GUI Orgs screen — `Generate cert chain` action

**Files:** Modify `src/ui/orgs.rs`.

**Step 1:** When the user clicks `Generate cert chain` on an amber-status org card, run `enroll::init` in a background task. On success, refresh the org list.

**Step 2:** Manually verify by creating an org and clicking.

**Commit:** `feat(ui): Orgs screen cert-chain generation`

---

## Task 3.6: `enroll validate --org <uuid>` CLI subcommand

**Files:** Modify `src/cli/enroll.rs`.

Per [cli-reference.md §enroll validate](../specs/cli-reference.md).

**Step 1: Failing test** (each check — org present, chain present, root exists, fingerprint matches, intermediate exists, fingerprint matches, intermediate not expired)

**Step 2: Implement** each check; aggregate into a pass/fail summary.

**Step 3: cargo test passes.**

**Commit:** `feat(cli): enroll validate subcommand`

---

## Phase 3 acceptance

- `cargo test --lib keychain::` and `cargo test --lib cli::enroll::` — all pass
- `openssl verify -CAfile root.pem intermediate.pem` on a generated chain → exit 0
- `cargo run -- enroll init --org <uuid>` — creates root.pem + intermediate.pem + intermediate.key in the supervision dir; org JSON's `supervision_chain` populated
- `cargo run -- enroll validate --org <uuid>` — every check passes (and reports days-until-expiry)
- Re-running `enroll init` on the same org rotates the chain (new fingerprints) — sanity check that the implementation isn't accidentally reusing existing files
- GUI: Generate-cert-chain button on a new org card turns the cert-status dot from amber to green

When all acceptance boxes are checked, Phase 3 → done.