# Phase 2 — Org + `.mobileconfig` (detailed)

**Status:** implementation-ready
**Builds on:** Phase 0 (Cargo deps for `directories`, `plist`, `rcgen`, `serde`, `uuid`, `chrono` already in plan Tech Stack). Phase 1 not strictly required (OrgStore has no device dependency).
**Specs referenced:** [org-json-schema.md](../specs/org-json-schema.md), [mobileconfig-schema.md](../specs/mobileconfig-schema.md), [cli-reference.md §org](../specs/cli-reference.md).

**Goal recap:** CLI + GUI screen to define orgs (name, UUID, MDM URL, supervision chain reference, skip panes, MDM unremovable flag) and produce a `.mobileconfig` file. **Per-org identity** is locked: each org owns its UUID and its supervision cert chain. Storage under platform config dir via `directories::ProjectDirs::from("com", "CapitalCandy", "configuratorlinux")`.

---

## Task 2.1: Add `directories`, `rcgen`, `plist` features if missing

**Files:** `Cargo.toml`

**Step 1:** Confirm:

```toml
[dependencies]
directories = "5"
plist = "1"
rcgen = "0.13"
```

**Step 2:** `cargo check`. Resolve any version mismatches.

**Commit:** `chore(deps): add directories, plist, rcgen for Phase 2`

---

## Task 2.2: `Org` Rust struct + serde + validation

**Files:** Create `src/org.rs`.

Per [org-json-schema.md](../specs/org-json-schema.md) — Rust representation given there.

**Step 1: Failing test** for each validation rule:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_https_mdm_url() {
        let json = include_str!("../tests/fixtures/orgs/invalid-mdm-url.json");
        let org: Org = serde_json::from_str(json).unwrap();
        assert!(matches!(org.validate(), Err(OrgError::InvalidMdmUrlScheme)));
    }
    #[test]
    fn accepts_minimal_org() { /* … */ }
    #[test]
    fn rejects_empty_name() { /* … */ }
    #[test]
    fn rejects_non_uuid_v4() { /* … */ }
    #[test]
    fn rejects_fingerprint_mismatch() { /* … */ }
}
```

**Step 2: Implement**

```rust
// src/org.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Org { /* fields per spec */ }
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisionChain { /* fields per spec */ }

#[derive(Debug, Error)]
pub enum OrgError {
    #[error("invalid org: {0}")]
    Invalid(String),
    InvalidMdmUrlScheme,
    EmptyName,
    NonUuidV4,
    FingerprintMismatch { expected: String, actual: String },
    Io(#[from] std::io::Error),
}

impl Org {
    pub fn validate(&self) -> Result<(), OrgError> { /* … */ }
}
```

**Step 3:** Tests pass.

**Commit:** `feat(org): Org struct + serde + validate`

---

## Task 2.3: `OrgStore` in `src/org_store.rs`

**Files:** Create `src/org_store.rs`.

**Step 1: Failing test**

```rust
#[tokio::test]
async fn create_then_list() {
    let tmp = tempfile::tempdir().unwrap();
    let store = OrgStore::new(tmp.path());
    let org = store.create("Acme", &"https://mdm.acme.example.com/mdm".parse().unwrap()).await.unwrap();
    let all = store.list().await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, org.id);
}
```

**Step 2: Implement**

```rust
// src/org_store.rs
pub struct OrgStore { config_dir: PathBuf }

impl OrgStore {
    pub fn new(config_dir: &Path) -> Self { Self { config_dir: config_dir.to_path_buf() } }
    pub fn from_xdg() -> Result<Self, OrgError> {
        let p = directories::ProjectDirs::from("com", "CapitalCandy", "configuratorlinux")
            .ok_or(OrgError::Invalid("no config dir resolution".into()))?;
        Ok(Self::new(p.config_dir()))
    }
    pub fn config_dir(&self) -> &Path { &self.config_dir }
    pub fn orgs_dir(&self) -> PathBuf { self.config_dir.join("orgs") }
    pub async fn list(&self) -> Result<Vec<Org>, OrgError> { /* … */ }
    pub async fn get(&self, id: Uuid) -> Result<Org, OrgError> { /* … */ }
    pub async fn create(&self, name: &str, mdm_url: &url::Url) -> Result<Org, OrgError> { /* … */ }
    pub async fn delete(&self, id: Uuid) -> Result<(), OrgError> { /* … */ }
    pub async fn update(&self, id: Uuid, patch: OrgPatch) -> Result<Org, OrgError> { /* … */ }
}
```

`update` takes an `OrgPatch` struct with `Option` for each mutable field.

**Step 3:** Tests pass.

**Commit:** `feat(org): OrgStore with create/list/get/delete/update`

---

## Task 2.4: `org list` CLI subcommand

**Files:** Modify `src/cli/org.rs`.

**Step 1: Failing test**

```rust
#[tokio::test]
async fn org_list_text_includes_name_and_uuid() {
    let tmp = tempfile::tempdir().unwrap();
    let store = OrgStore::new(tmp.path());
    store.create("Acme", &"https://mdm.acme.example.com/mdm".parse().unwrap()).await.unwrap();
    let out = render_org_list_text(&store).await.unwrap();
    assert!(out.contains("Acme"));
    assert!(out.lines().any(|l| l.contains("not-generated")));
}
```

**Step 2: Implement** text + JSON output per [cli-reference.md §org](../specs/cli-reference.md).

**Step 3:** Tests pass.

**Commit:** `feat(cli): org list subcommand`

---

## Task 2.5: `org create --name <n> --mdm-url <u>` CLI subcommand

**Files:** Modify `src/cli/org.rs`.

**Step 1: Failing test** (validates flags → OrgStore.create)

**Step 2: Implement**

**Step 3:** Tests pass.

**Commit:** `feat(cli): org create subcommand`

---

## Task 2.6: `org delete <uuid>` CLI subcommand

**Files:** Modify `src/cli/org.rs`.

**Step 1: Failing test** — verifies the supervision dir is also removed.

**Step 2: Implement** — calls `OrgStore::delete` which must also `tokio::fs::remove_dir_all(supervision_dir)`.

**Step 3:** Tests pass.

**Commit:** `feat(cli): org delete subcommand`

---

## Task 2.7: `org update <uuid>` CLI subcommand

**Files:** Modify `src/cli/org.rs`.

**Step 1: Failing test** for each flag (--name, --mdm-url, --skip-pane, --no-skip-pane, --mdm-unremovable, --no-mdm-unremovable).

**Step 2: Implement** — builds an `OrgPatch` and passes to `OrgStore::update`.

**Step 3:** Tests pass.

**Commit:** `feat(cli): org update subcommand`

---

## Task 2.8: `ProfileBuilder` in `src/profile.rs`

**Files:** Create `src/profile.rs`.

Per [mobileconfig-schema.md Part A](../specs/mobileconfig-schema.md#part-a--mobileconfig-file).

**Step 1: Failing test**

```rust
#[test]
fn profile_builder_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let chain = setup_test_chain(tmp.path());  // populates root/intermediate files
    let org = setup_test_org(&chain, vec![], false);
    let bytes = ProfileBuilder::new(&org).build_bytes().unwrap();
    // parse back via plist::from_bytes::<plist::Dictionary>
    let parsed: plist::Dictionary = plist::from_bytes(&bytes).unwrap();
    assert!(parsed.contains_key("PayloadContent"));
    assert!(parsed.contains_key("PayloadIdentifier"));
}
```

**Step 2: Implement**

```rust
// src/profile.rs
pub struct ProfileBuilder<'a> { org: &'a Org }

impl<'a> ProfileBuilder<'a> {
    pub fn new(org: &'a Org) -> Self { Self { org } }
    pub fn build_bytes(&self) -> Result<Vec<u8>, ProfileError> {
        let mut payload = plist::Dictionary::new();
        payload.insert("PayloadContent".into(), plist::Value::Array(self.build_sub_payloads()?));
        payload.insert("PayloadDisplayName".into(), format!("{} MDM Enrollment", self.org.name).into());
        payload.insert("PayloadIdentifier".into(), format!("com.configuratorlinux.{}", self.org.id).into());
        payload.insert("PayloadOrganization".into(), self.org.name.clone().into());
        payload.insert("PayloadRemovalDisallowed".into(), self.org.mdm_unremovable.into());
        payload.insert("PayloadType".into(), "Configuration".into());
        payload.insert("PayloadUUID".into(), Uuid::new_v4().hyphenated().to_string().to_uppercase().into());
        payload.insert("PayloadVersion".into(), 1i64.into());
        plist::to_vec_binary(&payload).map_err(Into::into)
    }
    fn build_sub_payloads(&self) -> Result<Vec<plist::Value>, ProfileError> {
        // MDM payload + root cert payload per spec Part A
    }
}
```

**Step 3:** Tests pass.

**Commit:** `feat(profile): ProfileBuilder.build_bytes producing XML plist .mobileconfig`

---

## Task 2.9: `profile build <org-uuid> --out <path>` CLI subcommand

**Files:** Modify `src/cli/profile.rs` (new subdir).

**Step 1: Failing test**

```rust
#[tokio::test]
async fn profile_build_writes_file() {
    let tmp = tempfile::tempdir().unwrap();
    let out_path = tmp.path().join("test.mobileconfig");
    let org = /* set up */;
    let result = profile::build_to_path(&org, &out_path).await.unwrap();
    assert!(out_path.exists());
    assert!(out_path.metadata().unwrap().len() > 0);
}
```

**Step 2: Implement** per [cli-reference.md §profile](../specs/cli-reference.md).

**Step 3:** Tests pass.

**Commit:** `feat(cli): profile build subcommand`

---

## Task 2.10: GUI Orgs screen — wire to OrgStore

**Files:** Modify `src/ui/orgs.rs`.

Per `docs/ui/mockup.html` (the Orgs tab).

**Step 1: Failing widget test**

```rust
#[test]
fn orgs_panel_renders_org_names() {
    let orgs = vec![/* Org fixtures */];
    let output = orgs_panel::render(&orgs, false);
    assert!(output.contains("Acme Corp"));
}
```

**Step 2: Implement** the card layout from the mockup. Use `egui::Frame` for each card.

**Step 3:** cargo test passes.

**Commit:** `feat(ui): Orgs screen renders org cards`

---

## Task 2.11: GUI modal — "+ New org" dialog

**Files:** Modify `src/ui/orgs.rs`.

**Step 1: Implement** a modal form with two text fields (name, MDM URL) + Submit / Cancel buttons. Submit calls `OrgStore::create`.

**Step 2: Manually verify** in the GUI.

**Commit:** `feat(ui): Orgs screen New-org modal`

---

## Task 2.12: GUI Orgs screen actions (Build profile / View certs / Delete)

**Files:** Modify `src/ui/orgs.rs`.

**Step 1:** Wire each button per the mockup's behavior:
- **Build profile** → `profile::build_to_path(org, &Downloads/<name>-<date>.mobileconfig)`
- **View certs** → open a separate panel showing root + intermediate PEM contents
- **Delete** → confirm modal → `OrgStore::delete`

**Step 2:** Tests for each path (the confirm modal logic is testable headless).

**Commit:** `feat(ui): Orgs screen per-card actions`

---

## Phase 2 acceptance

- `cargo test --lib org::` and `cargo test --lib profile::` and `cargo test --lib cli::org::` — all pass
- `cargo run -- org create --name "Acme Corp" --mdm-url https://mdm.acme.example.com/mdm` — exits 0; UUID printed
- `cargo run -- org list` — shows the new org with `chain not-generated`
- `cargo run -- org delete <uuid> --yes` — exits 0; file + supervision dir gone
- `cargo run -- org update <uuid> --skip-pane appleid` — exit 0; JSON updated
- `cargo run -- profile build <uuid> --out /tmp/x.mobileconfig` — exits 0; file opens in Apple Configurator 2 (manual verification if available, otherwise file structure validates against the spec)
- GUI: Orgs screen shows the new org card; New-org modal creates an org; Delete button confirms + removes

When all acceptance boxes are checked, Phase 2 → done. Phase 3 (cert chain) is the natural follow-on — `org create` produces a card with no chain; Phase 3 fills that in.