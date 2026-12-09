//! Virtual-bench end-to-end validation: the production binary against
//! a simulated iOS device — no hardware, no usbmuxd daemon.
//!
//! Everything here runs the *real* binary (`CARGO_BIN_EXE_…`) with
//! `USBMUXD_SOCKET_ADDRESS` pointed at the bench — a Unix socket on
//! Unix, an ephemeral TCP port where usbmuxd is TCP (Windows) — so the
//! bytes on the wire are the bytes a real device would see:
//! `ProdIdevice` → usbmuxd protocol → lockdownd (incl. the TLS session
//! upgrade) → MCInstall. The mock-trait tests cover the layers above
//! the socket; these cover the socket itself — the layer that until
//! now needed a bench iPad (test-strategy Layer 4).
//!
//! The bench also records what the binary sent (see `sim::Shared`), so
//! these tests double as wire-format oracles: the saved pair record
//! must parse through the same `PairingFile` loader the lockdown path
//! uses, the escalation envelope must be a real DER SignedData, and
//! the installed profile must be the `.mobileconfig` this org would
//! actually ship.
//!
//! Run them alone:
//!
//! ```sh
//! cargo test --test virtual_bench -- --nocapture
//! ```
//!
//! Or everything a release needs, device-less:
//!
//! ```sh
//! ./scripts/virtual-smoke.sh
//! ```

mod sim;

use std::path::Path;
use std::time::Duration;

use plist::Value;
use sim::{Bench, BenchConfig, PairOutcome, CLI_DEADLINE};
use tokio::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_configuratorlinux");
const UDID: &str = "00008110-001234ABCD";
/// The MDM server the test org enrolls against. Not reachable — nothing
/// in the enrollment flow contacts it (the app pushes the URL to the
/// device; the device would check in later).
const MDM_URL: &str = "https://mdm.bench.example/enroll";

/// One CLI invocation against the bench. Fails the test if the binary
/// does not finish inside [`CLI_DEADLINE`] — the point of these tests
/// is that the binary terminates, not just that it works.
async fn cli(address: &str, args: &[&str]) -> (i32, String, String) {
    let attempt = Command::new(BIN)
        .args(args)
        .env("USBMUXD_SOCKET_ADDRESS", address)
        .output();
    let output = tokio::time::timeout(CLI_DEADLINE, attempt)
        .await
        .expect("the binary must terminate")
        .expect("the binary must start");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// SSID from a Wi-Fi `.mobileconfig` payload, or None for the MDM profile.
fn payload_ssid(bytes: &[u8]) -> Option<String> {
    let value = plist::from_bytes::<Value>(bytes).ok()?;
    let profile = value.into_dictionary()?;
    let content = profile.get("PayloadContent")?.as_array()?;
    content.iter().find_map(|item| {
        let payload = item.as_dictionary()?;
        (payload.get("PayloadType").and_then(Value::as_string) == Some("com.apple.wifi.managed"))
            .then(|| {
                payload
                    .get("SSID_STR")
                    .and_then(Value::as_string)
                    .map(str::to_string)
            })
            .flatten()
    })
}

/// A CLI invocation with the global `--config-dir` flag — global flags
/// go before the verb, per the CLI contract.
async fn cli_in(address: &str, config_dir: &Path, args: &[&str]) -> (i32, String, String) {
    let dir = config_dir.display().to_string();
    let mut all = vec!["--config-dir".to_string(), dir];
    all.extend(args.iter().map(|s| (*s).to_string()));
    let refs: Vec<&str> = all.iter().map(String::as_str).collect();
    cli(address, &refs).await
}

// ───────────────── the fresh-device lifecycle ─────────────────

/// The same lifecycle over TCP.
///
/// `idevice` treats a `USBMUXD_SOCKET_ADDRESS` containing ':' as a TCP daemon,
/// and that is the only usbmuxd transport it has on Windows. Running this on
/// every platform means a Windows-only failure is reproducible on the Linux
/// box, and the client's TCP path is no longer untested until someone boots
/// Windows.
#[tokio::test]
async fn the_tcp_transport_carries_the_same_lifecycle() {
    let bench = Bench::spawn_tcp(BenchConfig::single(UDID, "Bench iPad"))
        .await
        .expect("the TCP bench spawns");
    assert!(
        bench.address().contains(':'),
        "a TCP bench advertises host:port, got {:?}",
        bench.address()
    );

    let (code, out, err) = cli(bench.address(), &["device", "list"]).await;
    assert_eq!(code, 0, "device list over TCP failed: {err}");
    assert!(out.contains(UDID), "the device is listed: {out}");

    let (code, _out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "pairing over TCP failed: {err}");

    let (code, out, err) = cli(bench.address(), &["device", "info", UDID]).await;
    assert_eq!(code, 0, "device info over TCP failed: {err}");
    assert!(out.contains("Bench iPad"), "lockdown readout: {out}");
}

/// The full out-of-the-box journey over the real wire: a fresh device
/// lists as unpaired, refuses sessions, pairs through the real trust
/// handshake, and then serves a full lockdown readout over TLS.
#[tokio::test]
async fn fresh_device_lists_unpaired_then_pairs_then_reads_full_info() {
    let bench = Bench::spawn(BenchConfig::single(UDID, "Bench iPad"))
        .await
        .expect("bench spawns");

    // Fresh device: usbmuxd lists it, but there is no pair record, so
    // lockdown fails and the state column says the actionable thing.
    // The state is matched tab-delimited: "unpaired" *contains* "paired",
    // so a bare substring match would pass on the wrong state (proven by
    // mutating the classifier — only the JSON sibling caught it).
    let (code, out, err) = cli(bench.address(), &["device", "list"]).await;
    assert_eq!(code, 0, "device list must exit 0; stderr: {err}");
    assert!(
        out.contains(UDID),
        "the bench device must be listed, got: {out}"
    );
    assert!(
        out.contains("\tunpaired\t"),
        "a never-trusted device must read as unpaired, got: {out}"
    );

    // And `device info` must refuse, by variant: NotPaired, exit 3.
    let (code, out, err) = cli(bench.address(), &["device", "info", UDID]).await;
    assert_eq!(code, 3, "unpaired info must exit 3; stdout: {out}");
    assert!(
        err.contains("not paired with this host"),
        "the refusal must name pairing, got: {err}"
    );

    // The trust handshake: the bench answers pending twice (the binary
    // must keep re-sending its Pair request, once a second) and then
    // accepts and hands back an escrow bag.
    let (code, out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "device pair must exit 0; stderr: {err}");
    assert!(
        out.contains(&format!("✓ paired {UDID}")),
        "pair must report success, got: {out}"
    );

    // Now the pair record exists in the bench's usbmuxd store: the
    // device lists as paired with its full identity. Tab-delimited for
    // the same reason as above — "unpaired" contains "paired".
    let (code, out, err) = cli(bench.address(), &["device", "list"]).await;
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("\tpaired\t"),
        "a paired device must read as paired, got: {out}"
    );
    assert!(
        out.contains("iPad7,11") && out.contains("18.3.2"),
        "the list must carry product + version over lockdown, got: {out}"
    );

    // Full readout over the TLS lockdown session.
    let (code, out, err) = cli(bench.address(), &["device", "info", UDID]).await;
    assert_eq!(code, 0, "device info must exit 0; stderr: {err}");
    for expected in ["Bench iPad", "iPad7,11", "18.3.2", "Activated", "MP2F3LL/A"] {
        assert!(
            out.contains(expected),
            "device info must report {expected:?}, got: {out}"
        );
    }
    assert!(
        out.contains("IsSupervised") && out.contains("false"),
        "a pre-enrollment device must report IsSupervised=false, got: {out}"
    );

    // The documented `--json` row for the same device.
    let (code, out, err) = cli(bench.address(), &["--json", "device", "list"]).await;
    assert_eq!(code, 0, "stderr: {err}");
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(&out).expect("device list --json parses");
    let row = &rows[0];
    assert_eq!(row["udid"], UDID);
    assert_eq!(row["state"], "paired");
    assert_eq!(row["device_name"], "Bench iPad");
    assert_eq!(row["is_supervised"], false);
    assert_eq!(row["product_type"], "iPad7,11");

    // ── wire-format oracle: what the binary actually sent ──
    assert_pair_wire_is_correct(bench.state()).await;
}

#[tokio::test]
async fn device_reset_requires_yes_and_sends_erase_device() {
    let bench = Bench::spawn(BenchConfig::single(UDID, "Bench iPad"))
        .await
        .expect("bench spawns");
    let (code, out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "pair must exit 0; stdout: {out}; stderr: {err}");

    // Without --yes, no request reaches the device.
    let (code, _out, err) = cli(bench.address(), &["device", "reset", UDID]).await;
    assert_eq!(code, 2, "reset without --yes must refuse");
    assert!(
        err.contains("--yes") && err.contains("no IPSW is flashed"),
        "the refusal must name the confirmation and what is kept, got: {err}"
    );
    assert!(!bench.state().erased(), "a refused reset must send nothing");

    let (code, out, err) = cli(
        bench.address(),
        &["--json", "device", "reset", UDID, "--yes"],
    )
    .await;
    assert_eq!(code, 0, "reset must exit 0; stderr: {err}");
    let report: serde_json::Value = serde_json::from_str(&out).expect("reset JSON parses");
    assert_eq!(report["udid"], UDID);
    assert_eq!(report["reset"], "ok");
    assert!(
        bench.state().erased(),
        "reset must send MCInstall EraseDevice over the wire"
    );
    assert!(
        bench
            .state()
            .mcinstall_requests()
            .contains(&"EraseDevice".to_string()),
        "the bench must have seen EraseDevice, got: {:?}",
        bench.state().mcinstall_requests()
    );
}

/// Everything the bench recorded during pairing, checked against the
/// shape a real device validates.
async fn assert_pair_wire_is_correct(state: &sim::Shared) {
    // usbmuxd saw the whole conversation, including the record save.
    let mux = state.usbmuxd_messages();
    assert!(
        mux.iter().any(|m| m == "SavePairRecord"),
        "pairing must save the record with the daemon, saw: {mux:?}"
    );
    assert!(
        mux.iter().any(|m| m == "ReadPairRecord"),
        "a later lockdown session must read the record back"
    );

    // And the bench validated the chain the way a real device does —
    // every certificate check, not just the shape. A `pairing_certs`
    // regression is refused with InvalidPairRecord before the trust
    // prompt, so `device pair` fails loudly instead of reporting a
    // success no device would honour.
    let verdicts = state.pair_verdicts();
    assert!(
        !verdicts.is_empty(),
        "the bench must have validated the pair chain"
    );
    for verdict in &verdicts {
        assert_eq!(verdict.udid, UDID, "the verdict must be about our device");
        assert_eq!(
            verdict.failure,
            None,
            "the pair chain must cryptographically verify: {}",
            verdict.failure.clone().unwrap_or_default()
        );
    }

    // The Pair request carried the full record — before trust, so with
    // no host private key in it.
    let requests = state.pair_requests();
    assert!(
        requests.len() >= 3,
        "the binary must re-send Pair while the dialog is pending, saw {} requests",
        requests.len()
    );
    let first = requests[0].as_dictionary().expect("Pair request is a dict");
    assert_eq!(
        first.get("Request").and_then(Value::as_string),
        Some("Pair")
    );
    assert_eq!(
        first.get("ProtocolVersion").and_then(Value::as_string),
        Some("2")
    );
    let record = first
        .get("PairRecord")
        .and_then(Value::as_dictionary)
        .expect("PairRecord in the request");
    for key in [
        "DeviceCertificate",
        "HostCertificate",
        "RootCertificate",
        "RootPrivateKey",
        "HostID",
        "SystemBUID",
        "WiFiMACAddress",
    ] {
        assert!(record.contains_key(key), "PairRecord missing {key}");
    }
    assert!(
        !record.contains_key("HostPrivateKey"),
        "the host private key must not be sent before the device has accepted"
    );
    // The two real-hardware regressions this repo has already hit (see
    // CHANGELOG): identical host/root certs, and a lowercase HostID.
    let host = record
        .get("HostCertificate")
        .and_then(Value::as_data)
        .expect("HostCertificate data");
    let root = record
        .get("RootCertificate")
        .and_then(Value::as_data)
        .expect("RootCertificate data");
    assert_ne!(
        host, root,
        "the host certificate must not be the root certificate"
    );
    let host_id = record
        .get("HostID")
        .and_then(Value::as_string)
        .expect("HostID string");
    assert_eq!(
        host_id,
        host_id.to_uppercase(),
        "iOS 18 rejects a lowercase HostID before showing the trust prompt"
    );
    assert_eq!(host_id.len(), 36, "HostID must be a hyphenated UUID");

    // The record the binary handed to usbmuxd must load through the
    // very parser the lockdown path uses — the save→read round trip a
    // real daemon owns.
    let saved = state
        .saved_pair_record(UDID)
        .expect("the bench's usbmuxd store holds the saved record");
    idevice::pairing_file::PairingFile::from_bytes(&saved)
        .expect("the saved pair record must parse as a PairingFile");
    let saved_dict = plist::from_bytes::<Value>(&saved)
        .expect("saved record plist")
        .into_dictionary()
        .expect("saved record dict");
    for key in ["HostPrivateKey", "EscrowBag"] {
        assert!(
            saved_dict.contains_key(key),
            "the persisted record must carry {key} (added only after trust)"
        );
    }
}

// ───────────────── the enrollment lifecycle ─────────────────

/// The whole point of the app: supervised enrollment, driven over the
/// real wire — org + supervision chain on disk, pairing, then
/// `enroll run`'s four steps: lockdown, cloud-config push, PKCS#7
/// escalation + silent profile install, and the IsSupervised verify
/// poll. Then a re-run exercises the "already supervised by this org"
/// comparison path.
#[tokio::test]
async fn enroll_run_completes_supervised_enrollment_over_the_wire() {
    let bench = Bench::spawn(BenchConfig::single(UDID, "Bench iPad"))
        .await
        .expect("bench spawns");
    let config_dir = tempfile::tempdir().expect("config dir");

    // Org + supervision chain, all on-disk state (no device involved).
    let (code, out, err) = cli_in(
        bench.address(),
        config_dir.path(),
        &["org", "create", "--name", "BenchOrg", "--mdm-url", MDM_URL],
    )
    .await;
    assert_eq!(code, 0, "org create must exit 0; stderr: {err}");
    let org_id = out
        .lines()
        .find_map(|l| {
            l.split_whitespace()
                .find(|t| uuid::Uuid::parse_str(t).is_ok())
        })
        .expect("org create prints the org UUID")
        .to_string();

    let (code, out, err) = cli_in(
        bench.address(),
        config_dir.path(),
        &["enroll", "init", "--org", &org_id],
    )
    .await;
    assert_eq!(code, 0, "enroll init must exit 0; stderr: {err}");
    // The chain generation must have run *for this org* — not just
    // exited 0. (`|| err.is_empty()` here used to make the left side
    // unreachable: exit 0 with empty stderr vacuously passed.)
    assert!(
        out.contains("Generating cert for BenchOrg"),
        "enroll init must name the org it generated for, got: {out}"
    );
    assert!(
        out.contains("✓ chain ready"),
        "enroll init must report the chain is ready, got: {out}"
    );

    // The org carries a vendor-signed profile. Enrollment must send those
    // exact CMS bytes rather than synthesizing an APNs topic from the URL.
    let vendor_profile = b"0\x82\x01\x00vendor-signed-profile";
    {
        use base64::Engine;
        let org_json_path = config_dir
            .path()
            .join("orgs")
            .join(format!("{org_id}.json"));
        let mut org_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&org_json_path).unwrap()).unwrap();
        org_json["mdm_profile_base64"] = serde_json::Value::String(
            base64::engine::general_purpose::STANDARD.encode(vendor_profile),
        );
        std::fs::write(org_json_path, serde_json::to_vec_pretty(&org_json).unwrap()).unwrap();
    }

    // Managed Wi-Fi is installed before the MDM profile.
    let (code, out, err) = cli_in(
        bench.address(),
        config_dir.path(),
        &[
            "org",
            "set-wifi",
            &org_id,
            "--ssid",
            "BenchWiFi",
            "--password",
            "bench-secret",
            "--encryption",
            "WPA2",
        ],
    )
    .await;
    assert_eq!(code, 0, "org set-wifi must exit 0; stderr: {err}");
    assert!(out.contains("Wi-Fi configured"), "got: {out}");

    // Setup Assistant skip panes are part of the cloud configuration.
    let (code, out, err) = cli_in(
        bench.address(),
        config_dir.path(),
        &["org", "update", &org_id, "--skip-preset", "minimal"],
    )
    .await;
    assert_eq!(
        code, 0,
        "org update --skip-preset must exit 0; stderr: {err}"
    );
    assert!(out.contains("updated org"), "got: {out}");

    // The device has to be paired before it can be enrolled.
    let (code, out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "device pair must exit 0; stderr: {err}");
    assert!(out.contains("✓ paired"), "got: {out}");

    // The four steps, against the bench's lockdownd and MCInstall.
    let (code, out, err) = cli_in(
        bench.address(),
        config_dir.path(),
        &[
            "enroll",
            "run",
            "--org",
            &org_id,
            "--udid",
            UDID,
            "--timeout",
            "10",
            // A completed MDM step must not trip the strict exit code.
            "--fail-on-mdm-error",
            // The bench is non-interactive; --yes skips the prompt.
            "--yes",
        ],
    )
    .await;
    assert_eq!(code, 0, "enroll run must exit 0; stderr: {err}");
    assert!(
        out.contains("[1/5] Pair") && out.contains("✓ already paired"),
        "step 1 must report the paired device, got: {out}"
    );
    assert!(
        out.contains("[2/5] Push cert + supervision ✓ push"),
        "step 2 (cloud config + escalation + install) must pass, got: {out}"
    );
    assert!(
        out.contains("[3/5] Wi-Fi") && out.contains("✓ managed Wi-Fi installed"),
        "step 3 must install the org's Wi-Fi profile, got: {out}"
    );
    assert!(
        out.contains("[4/5] Verify supervised     ✓ IsSupervised=true"),
        "step 4 must observe the supervision flip, got: {out}"
    );
    assert!(
        out.contains("✓ enrollment complete"),
        "the run must complete, got: {out}"
    );

    // The device reports its new state through a fresh lockdown read.
    let (code, out, err) = cli(bench.address(), &["enroll", "status", "--udid", UDID]).await;
    assert_eq!(code, 0, "enroll status must exit 0; stderr: {err}");
    assert!(
        out.contains("IsSupervised     true"),
        "the enrolled device must report supervision, got: {out}"
    );
    assert!(
        out.contains("Organization     BenchOrg"),
        "the org the device was enrolled under must be reported, got: {out}"
    );

    // A second run hits the device's "already supervised" refusal
    // (MCInstall error 14002), which the app answers by re-reading and
    // comparing — the re-enroll path, over the wire.
    let (code, out, err) = cli_in(
        bench.address(),
        config_dir.path(),
        &[
            "--json",
            "enroll",
            "run",
            "--org",
            &org_id,
            "--udid",
            UDID,
            "--timeout",
            "10",
            "--yes",
        ],
    )
    .await;
    assert_eq!(code, 0, "re-enroll must exit 0; stderr: {err}");
    let report: serde_json::Value = serde_json::from_str(&out).expect("enroll run --json parses");
    assert_eq!(report["pair"], "ok", "got: {out}");
    assert_eq!(
        report["push"], "ok",
        "the compare path must pass, got: {out}"
    );
    assert_eq!(report["verify"], "ok");
    assert_eq!(
        report["errors"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(usize::MAX),
        0,
        "a re-enroll against the same org must report no errors, got: {out}"
    );

    // ── wire-format oracle: what enrollment actually sent ──
    let state = bench.state();

    // lockdownd started the right service exactly once per run.
    let services = state.service_names();
    assert!(
        services.iter().all(|s| s == "com.apple.mobile.MCInstall"),
        "only MCInstall may be started, saw: {services:?}"
    );

    // The full MCInstall conversation happened, in order, twice (one
    // per run — the re-run pushes again after the 14002 compare).
    let mc = state.mcinstall_requests();
    for step in ["Escalate", "EscalateResponse", "ProceedWithKeybagMigration"] {
        assert!(
            mc.iter().filter(|r| *r == step).count() >= 2,
            "{step} must run once per enrollment, saw: {mc:?}"
        );
    }
    assert!(
        mc.iter().filter(|r| *r == "SetCloudConfiguration").count() >= 2,
        "each run pushes a cloud config, saw: {mc:?}"
    );
    assert!(
        mc.iter().filter(|r| *r == "GetCloudConfiguration").count() >= 1,
        "the 14002 compare path re-reads the config, saw: {mc:?}"
    );

    // The escalation envelope is a real DER SignedData, not the empty
    // placeholder that shipped before the PKCS#7 work.
    let signed = state.signed_requests();
    assert!(
        signed.len() >= 2,
        "each enrollment signs the challenge, saw {}",
        signed.len()
    );
    for envelope in &signed {
        assert!(
            envelope.first() == Some(&0x30),
            "the SignedRequest must be a DER SEQUENCE"
        );
        assert!(
            envelope.len() > 200,
            "a signed envelope with the supervisor cert is never this small: {} bytes",
            envelope.len()
        );
    }
    // And it answered a challenge derived from the supervisor cert we
    // advertised from the org's keybag.
    assert!(
        !state.escalate_certs().is_empty(),
        "Escalate must advertise the supervisor certificate"
    );

    // The pushed cloud config is this org's.
    let configs = state.cloud_configs();
    assert!(!configs.is_empty(), "a cloud config must have been pushed");
    let config = &configs[0];
    assert_eq!(
        config.get("OrganizationName").and_then(Value::as_string),
        Some("BenchOrg")
    );
    assert_eq!(
        config.get("IsSupervised"),
        Some(&Value::Boolean(true)),
        "the pushed config supervises the device"
    );
    let url = config.get("MDMServerURL").and_then(Value::as_string);
    assert!(
        url.is_some_and(|u| u.contains("mdm.bench.example")),
        "the MDM URL must be pushed to the device, got: {url:?}"
    );
    let skip: Vec<String> = config
        .get("SkipSetup")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_string)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    assert!(
        skip.iter().any(|p| p == "AppleID") && skip.iter().any(|p| p == "Language"),
        "the minimal skip preset must reach cloud config, got: {skip:?}"
    );

    // The silently-installed profiles are the managed Wi-Fi payload and
    // the vendor-signed MDM CMS, each sent unchanged.
    let payloads = state.profile_payloads();
    assert!(
        payloads.len() >= 4,
        "each enrollment installs Wi-Fi + MDM, saw {}",
        payloads.len()
    );
    assert!(
        payloads
            .iter()
            .filter(|payload| payload_ssid(payload).as_deref() == Some("BenchWiFi"))
            .count()
            >= 2,
        "each enrollment must install the org's Wi-Fi profile"
    );
    assert!(
        payloads.iter().any(|payload| payload == vendor_profile),
        "the vendor MDM profile must be installed unchanged"
    );

    // The bench's device-side state flipped exactly as a real device
    // would after the config was applied.
    assert!(
        state.supervised(),
        "SetCloudConfiguration must flip the device's supervision flag"
    );
}

// ───────────────── device-state edge cases ─────────────────

/// A device that refuses the lockdown session is "locked", never
/// "unpaired" — the operator's fix differs, and the state column is
/// keyed off the typed refusal, not off error text.
///
/// The device pairs while willing, then the bench starts refusing
/// sessions — the way a real iPad behaves once its screen locks.
#[tokio::test]
async fn a_session_refusing_device_reports_locked_not_unpaired() {
    let bench = Bench::spawn(BenchConfig::single(UDID, "Locked iPad"))
        .await
        .expect("bench spawns");

    // Pair while the device is still willing, so the pair record exists
    // and the only thing between the host and a session is the lock.
    let (code, out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "device pair must exit 0; stderr: {err}");
    assert!(out.contains("✓ paired"), "got: {out}");

    // The screen locks; lockdownd answers sessions with DeviceLocked.
    bench.set_locked(true);

    let (code, out, err) = cli(bench.address(), &["device", "list"]).await;
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        out.contains("\tlocked\t"),
        "a pair record + refused session must read as locked, got: {out}"
    );
    assert!(
        !out.contains("unpaired"),
        "telling the operator to pair a paired device is the bug these lines guard: {out}"
    );

    let (code, out, err) = cli(bench.address(), &["device", "info", UDID]).await;
    assert_eq!(code, 3, "a refused session exits 3; stdout: {out}");
    assert!(
        err.contains("refused the lockdown session"),
        "the refusal must be named, got: {err}"
    );
}

/// A trust prompt nobody answers is bounded by the binary's own
/// deadline, not by the peer's silence.
#[tokio::test]
async fn an_unanswered_trust_prompt_times_out() {
    let config = BenchConfig {
        pair_outcome: PairOutcome::NeverAnswered,
        ..BenchConfig::single(UDID, "Sleepy iPad")
    };
    let bench = Bench::spawn(config).await.expect("bench spawns");

    let started = std::time::Instant::now();
    let (code, out, err) = cli(bench.address(), &["device", "pair", UDID, "--timeout", "2"]).await;
    assert_eq!(code, 3, "a timed-out pair exits 3; stdout: {out}");
    assert!(
        err.contains("trust prompt timed out"),
        "the timeout must be reported as such, got: {err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the 2 s deadline must end the attempt, took {:?}",
        started.elapsed()
    );
}

/// "Don't Trust" on the device is a rejection, reported as such.
#[tokio::test]
async fn a_denied_trust_prompt_reports_rejection() {
    let config = BenchConfig {
        pair_outcome: PairOutcome::Denied,
        ..BenchConfig::single(UDID, "Wary iPad")
    };
    let bench = Bench::spawn(config).await.expect("bench spawns");

    let (code, out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 3, "a rejected pair exits 3; stdout: {out}");
    assert!(
        err.contains("declined the trust prompt"),
        "the rejection must be reported, got: {err}"
    );
}

/// usbmuxd up, nothing plugged in: exit 4 with the message that says
/// the daemon is healthy — the state that previously needed a real
/// daemon running on the host to reproduce.
#[tokio::test]
async fn a_running_daemon_with_no_devices_reports_no_devices() {
    let bench = Bench::spawn(BenchConfig::empty())
        .await
        .expect("bench spawns");

    let (code, out, err) = cli(bench.address(), &["device", "list"]).await;
    assert_eq!(code, 4, "no devices exits 4; stdout: {out}");
    assert!(
        err.contains("no devices connected"),
        "the message must say the daemon lists nothing, got: {err}"
    );
    assert!(
        err.contains("usbmuxd is running"),
        "and that the daemon itself is fine, got: {err}"
    );
}

/// `device syslog` tails the relay to stdout and exits cleanly at
/// EOF. The bench serves scripted lines framed `<line>\n\x00` in two
/// writes, then drops the socket — the same shape a real device's
/// relay produces — so the test pins the wire framing, the tail
/// loop, and the ANDed `--filter` in one run each.
#[tokio::test]
async fn device_syslog_tails_the_relay_and_terminates_at_eof() {
    let mut config = BenchConfig::single(UDID, "Bench iPad");
    config.syslog_lines = vec![
        "Oct 14 13:11:02 Bench-iPad SpringBoard[72]: boot finished".into(),
        "Oct 14 13:11:03 Bench-iPad kernel[0]: usb attach".into(),
        "Oct 14 13:11:04 Bench-iPad SpringBoard[72]: error: display busy".into(),
    ];
    let bench = Bench::spawn(config).await.expect("bench spawns");
    let (code, _out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "pair must exit 0; stderr: {err}");

    // Unfiltered: every line, in order, then EOF → exit 0.
    let (code, out, err) = cli(bench.address(), &["device", "syslog", UDID, "--no-color"]).await;
    assert_eq!(code, 0, "syslog must exit 0 at EOF; stderr: {err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        vec![
            "Oct 14 13:11:02 Bench-iPad SpringBoard[72]: boot finished",
            "Oct 14 13:11:03 Bench-iPad kernel[0]: usb attach",
            "Oct 14 13:11:04 Bench-iPad SpringBoard[72]: error: display busy",
        ],
        "every relay line must reach stdout verbatim"
    );
    assert!(
        bench
            .state()
            .service_names()
            .contains(&"com.apple.syslog_relay".to_string()),
        "the tail must start the syslog relay service, got: {:?}",
        bench.state().service_names()
    );

    // ANDed filters: only the line containing both substrings passes.
    let (code, out, err) = cli(
        bench.address(),
        &[
            "device",
            "syslog",
            UDID,
            "--filter",
            "SpringBoard",
            "--filter",
            "error",
        ],
    )
    .await;
    assert_eq!(code, 0, "filtered syslog must exit 0; stderr: {err}");
    assert_eq!(
        out.trim(),
        "Oct 14 13:11:04 Bench-iPad SpringBoard[72]: error: display busy",
        "only the line matching every --filter may print"
    );
}

/// `device afc ls` lists one AFC level read-only, and with
/// `--recursive` walks the tree. The bench serves a scripted tree
/// on its own service port (40-byte AFC packets, NUL-joined names,
/// key/value stats), so this pins the wire codec, the per-entry
/// stat, and the walk — the layers that previously needed a real
/// device (and were a stub).
#[tokio::test]
async fn device_afc_ls_lists_and_recurses() {
    let mut config = BenchConfig::single(UDID, "Bench iPad");
    let mut tree = std::collections::HashMap::new();
    tree.insert(
        "/var/mobile/Library/Logs/CrashReporter".to_string(),
        vec![
            (
                "DiagnosticLogs-2026-09-30-090011.ipd".to_string(),
                "S_IFREG".to_string(),
                Some(1204),
            ),
            (
                "LastCrashReporter-2026-10-14-101522.ips".to_string(),
                "S_IFREG".to_string(),
                Some(842),
            ),
            ("Archive".to_string(), "S_IFDIR".to_string(), Some(0)),
        ],
    );
    tree.insert(
        "/var/mobile/Library/Logs/CrashReporter/Archive".to_string(),
        vec![("old.ips".to_string(), "S_IFREG".to_string(), Some(77))],
    );
    config.afc_tree = tree;
    let bench = Bench::spawn(config).await.expect("bench spawns");
    let (code, _out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "pair must exit 0; stderr: {err}");

    // Plain listing: one line per entry, `.`/`..` dropped, directory
    // first-class (name only on this level).
    let (code, out, err) = cli(
        bench.address(),
        &[
            "device",
            "afc",
            "ls",
            UDID,
            "/var/mobile/Library/Logs/CrashReporter",
        ],
    )
    .await;
    assert_eq!(code, 0, "afc ls must exit 0; stderr: {err}");
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        vec![
            "/var/mobile/Library/Logs/CrashReporter/DiagnosticLogs-2026-09-30-090011.ipd",
            "/var/mobile/Library/Logs/CrashReporter/LastCrashReporter-2026-10-14-101522.ips",
            "/var/mobile/Library/Logs/CrashReporter/Archive",
        ],
        "one full path per entry, in device order"
    );
    assert!(
        bench
            .state()
            .service_names()
            .contains(&"com.apple.afc".to_string()),
        "the listing must start the AFC service, got: {:?}",
        bench.state().service_names()
    );

    // Recursive + JSON: the subdirectory is descended, and every
    // entry carries its stat.
    let (code, out, err) = cli(
        bench.address(),
        &[
            "device",
            "afc",
            "ls",
            UDID,
            "/var/mobile/Library/Logs/CrashReporter",
            "--recursive",
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "recursive afc ls must exit 0; stderr: {err}");
    let report: serde_json::Value =
        serde_json::from_str(&out).expect("afc --json output must parse");
    assert_eq!(report["path"], "/var/mobile/Library/Logs/CrashReporter");
    assert_eq!(report["recursive"], true);
    let entries = report["entries"].as_array().expect("entries array");
    let paths: Vec<&str> = entries
        .iter()
        .map(|e| e["path"].as_str().expect("entry path"))
        .collect();
    assert!(
        paths.contains(&"/var/mobile/Library/Logs/CrashReporter/Archive/old.ips"),
        "the recursive walk must descend into Archive, got: {paths:?}"
    );
    let archive = entries
        .iter()
        .find(|e| e["name"] == "Archive")
        .expect("Archive entry");
    assert_eq!(archive["kind"], "S_IFDIR", "the stat must annotate kind");
    let diag = entries
        .iter()
        .find(|e| e["path"].as_str().is_some_and(|p| p.ends_with(".ipd")))
        .expect("diagnostic entry");
    assert_eq!(diag["size"], 1204, "the stat must carry st_size");
}

/// `device recovery` sends the lockdown `EnterRecovery` request and
/// exits 0 only after the device acks. The bench lockdownd answers
/// `EnterRecovery` by echoing the request (what the client validates)
/// and then dropping the session, the way a real device reboots into
/// recovery. Without `--yes` the verb must refuse before touching the
/// device — the bench must see no `EnterRecovery`.
#[tokio::test]
async fn device_recovery_requires_yes_and_sends_enter_recovery() {
    let bench = Bench::spawn(BenchConfig::single(UDID, "Bench iPad"))
        .await
        .expect("bench spawns");
    let (code, _out, err) = cli(bench.address(), &["device", "pair", UDID]).await;
    assert_eq!(code, 0, "pair must exit 0; stderr: {err}");

    // Without --yes, no request reaches the device.
    let (code, out, _err) = cli(bench.address(), &["device", "recovery", UDID]).await;
    assert_eq!(code, 2, "recovery without --yes must refuse");
    assert!(
        out.is_empty(),
        "a refused recovery must print nothing to stdout"
    );
    assert!(
        !bench
            .state()
            .lockdown_requests()
            .contains(&"EnterRecovery".to_string()),
        "a refused recovery must send nothing, got: {:?}",
        bench.state().lockdown_requests()
    );

    let (code, out, err) = cli(
        bench.address(),
        &["--json", "device", "recovery", UDID, "--yes"],
    )
    .await;
    assert_eq!(code, 0, "recovery must exit 0; stderr: {err}");
    let report: serde_json::Value = serde_json::from_str(&out).expect("recovery JSON must parse");
    assert_eq!(report["udid"], UDID);
    assert_eq!(report["recovery"], "ok");
    assert!(
        bench
            .state()
            .lockdown_requests()
            .contains(&"EnterRecovery".to_string()),
        "the bench must have seen the EnterRecovery request, got: {:?}",
        bench.state().lockdown_requests()
    );
}

// ───────────────── manual GUI bench (opt-in) ─────────────────

/// Hold a bench open so the **GUI** can be driven against a virtual
/// device — the same device-less validation, but for the screens the
/// CLI never touches (Devices table, Enrollment stepper, Firmware).
///
/// ```sh
/// # terminal 1 — a virtual iPad that trusts this host on Pair:
/// cargo test --test virtual_bench manual_gui_bench -- --ignored --nocapture &
///
/// # terminal 2 — the real GUI against it:
/// USBMUXD_SOCKET_ADDRESS=/tmp/vbench/usbmuxd.sock cargo run
/// ```
///
/// The bench socket lives at `$VBENCH_SOCKET` (default
/// `/tmp/vbench/usbmuxd.sock`) and the device answers Pair after two
/// "dialog pending" rounds, so the Devices screen's Pair button and the
/// Enrollment stepper can both be exercised end to end.
#[cfg(unix)]
#[tokio::test]
#[ignore = "manual: holds a socket open for a human-driven GUI session"]
async fn manual_gui_bench() {
    let dir = std::path::PathBuf::from(
        std::env::var("VBENCH_SOCKET").unwrap_or_else(|_| "/tmp/vbench/usbmuxd.sock".into()),
    );
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).expect("bench socket dir");
    }

    let _bench = Bench::spawn_at(BenchConfig::single(UDID, "Bench iPad"), &dir)
        .await
        .expect("bench spawns");

    println!("virtual device: {UDID} (\"Bench iPad\", iPad7,11, 18.3.2)");
    println!("usbmuxd socket: {}", dir.display());
    println!("pair outcome:   trust dialog pending x2, then accept");
    println!("holding the bench open — ctrl-C to stop");

    // Park until the harness kills the test.
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}
