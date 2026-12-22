//! Device-side adapters over the `idevice` crate.
//!
//! Public surface (re-exported for callers + tests):
//!   - [`Idevice`] / `MockIdevice` (test-only) / [`ProdIdevice`] — trait abstraction
//!   - [`list_devices`] — enumerate connected devices
//!   - [`DeviceInfo`] / [`fetch`] — read every documented lockdown key
//!   - [`DeviceSummary`] — one row of the GUI table
//!   - `run_cli` — CLI dispatch
//!
//! Architecture: `Idevice` is dyn-compatible (sync methods). The async
//! lockdown layer is behind `LockdownHandle` (Arc<dyn AsyncLockdown>) so
//! callers can hold `&dyn Idevice` for cheap enumeration while still getting
//! `async get_value()` per device.

pub mod activation;
pub mod afc;
pub mod idevice_impl;
pub mod idevice_trait;
pub mod info;
pub mod list;
pub mod mobile_config;
pub mod pairing;
pub mod pairing_certs;
pub mod syslog;

// Re-exports for the public device API consumed outside this module.
// Every name here has a caller; tests that need the mock or a low-level
// type import it from its defining module directly.
pub use idevice_impl::ProdIdevice;
#[cfg(test)]
pub use idevice_trait::LockdownHandle;
pub use idevice_trait::{AsyncLockdown, DeviceError, Idevice};
pub use info::{fetch as fetch_device_info, DeviceInfo};
pub use list::list_devices;
pub use mobile_config::SERVICE_NAME as MOBILE_CONFIG_SERVICE_NAME;

use serde::Serialize;

/// Default deadline for the CLI's `device pair` trust prompt. The
/// GUI is more generous (see [`pairing::TRUST_TIMEOUT`]) because it
/// can show a spinner while the operator walks over to the device.
const CLI_PAIR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Upper bound for `--timeout`: one day, matching `enroll run`. The pairing
/// loop adds the value to an `Instant`, so an absurd timeout overflows the
/// deadline (a panic) instead of waiting.
const MAX_PAIR_TIMEOUT_SECS: u64 = 86_400;

/// Parse `--timeout <seconds>` out of a device subcommand's args.
///
/// Both `--timeout 5` and `--timeout=5` work; a present flag without a
/// usable number, zero, or more than a day is an error, not "use the
/// default".
fn parse_timeout(args: &[String]) -> Result<Option<std::time::Duration>, String> {
    let Some(raw) = crate::cli::find_value(args, "--timeout")? else {
        return Ok(None);
    };
    let secs: u64 = raw
        .parse()
        .map_err(|_| format!("invalid --timeout {raw:?}: expected an integer of at least 1"))?;
    if secs < 1 {
        return Err(format!("invalid --timeout {raw:?}: must be at least 1"));
    }
    if secs > MAX_PAIR_TIMEOUT_SECS {
        return Err(format!(
            "invalid --timeout {secs}: must be at most {MAX_PAIR_TIMEOUT_SECS} seconds (24 h)"
        ));
    }
    Ok(Some(std::time::Duration::from_secs(secs)))
}

/// The `<udid>` argument of `device pair`/`reset`/`info`. Flags and their
/// values are skipped (single-dash ones included), so the UDID may come
/// before or after `--timeout` / `--json`.
fn pair_udid(args: &[String]) -> Option<String> {
    crate::cli::first_positional(args.get(1..).unwrap_or(&[]), &["--timeout", "--filter"])
}

/// The `<udid>` and `<path>` of `device afc ls`. The sub-verb `ls` is
/// positional too and must be skipped with the flags; both arguments
/// may appear before or after `--json`/`--recursive`.
fn afc_args(args: &[String]) -> Option<(String, String)> {
    let rest = args.get(1..).unwrap_or(&[]);
    let mut iter = rest.iter();
    let mut positionals = Vec::new();
    while let Some(a) = iter.next() {
        if a.starts_with('-') {
            let name = crate::cli::flag_name(a);
            if name == "--config-dir" && name == a {
                iter.next();
            }
            continue;
        }
        positionals.push(a.clone());
    }
    // sub-verb (`ls`), udid, path.
    if positionals.len() >= 3 {
        Some((positionals[1].clone(), positionals[2].clone()))
    } else {
        None
    }
}

/// Flat row for `device list --json`, matching the documented shape in
/// `docs/specs/cli-reference.md` (§device list) rather than the internal
/// `DeviceSummary` nesting.
#[derive(Debug, Serialize)]
struct DeviceListRow {
    udid: String,
    device_name: Option<String>,
    product_type: Option<String>,
    product_version: Option<String>,
    state: String,
    is_supervised: Option<bool>,
    model_number: Option<String>,
}

impl DeviceListRow {
    fn from(d: &list::DeviceSummary) -> Self {
        Self {
            udid: d.udid.clone(),
            device_name: d.info.as_ref().and_then(|i| i.device_name.clone()),
            product_type: d.info.as_ref().and_then(|i| i.product_type.clone()),
            product_version: d.info.as_ref().and_then(|i| i.product_version.clone()),
            state: d.state.clone(),
            is_supervised: d.info.as_ref().and_then(|i| i.is_supervised),
            model_number: d.info.as_ref().and_then(|i| i.model_number.clone()),
        }
    }
}

/// The usage line for one `device` verb, or the module usage when the verb is
/// unknown. Used by the `-h`/`--help` gate below.
fn device_usage(verb: &str) -> String {
    let line = match verb {
        "list" => "device list [--json] [-v]",
        "info" => "device info <udid> [--json]",
        "pair" => "device pair <udid> [--timeout <secs>] [--json]",
        "restart" => "device restart <udid> --yes [--json]",
        "recovery" => "device recovery <udid> --yes [--json]",
        "syslog" => "device syslog <udid> [--filter <substring>] [--no-color]",
        "afc" => "device afc ls <udid> <path> [--json] [--recursive]",
        "reset" => "device reset <udid> --yes [--json]",
        _ => {
            return "usage: configuratorlinux device <list|info <udid>|pair <udid>|restart <udid>|recovery <udid>|syslog <udid>|afc ls <udid> <path>|reset <udid>>"
                .to_string()
        }
    };
    format!("usage: configuratorlinux {line}")
}

/// The flags one `device` verb accepts, per `docs/specs/cli-reference.md
/// §device`. Verbs without a table fall through to the "not implemented"
/// usage path unchanged.
fn device_known_flags(verb: &str) -> Option<&'static [&'static str]> {
    Some(match verb {
        "list" => &["--json", "-v", "--verbose"],
        "info" => &["--json"],
        "pair" => &["--json", "--timeout"],
        "restart" => &["--json", "--yes"],
        "recovery" => &["--json", "--yes"],
        "syslog" => &["--filter", "--no-color"],
        "afc" => &["--json", "--recursive"],
        "reset" => &["--json", "--yes"],
        _ => return None,
    })
}

/// Walk one AFC tree. The root must list; a subdirectory that refuses is
/// reported on stderr and the walk continues elsewhere.
async fn walk_afc(
    lk: &idevice_trait::LockdownHandle,
    path: &str,
    recursive: bool,
) -> Result<Vec<serde_json::Value>, DeviceError> {
    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut stack: Vec<(String, bool)> = vec![(path.to_string(), true)];
    while let Some((dir, is_root)) = stack.pop() {
        let entries = match lk.afc_list(&dir).await {
            Ok(entries) => entries,
            Err(e) if !is_root => {
                eprintln!("warning: cannot list {dir}: {e}");
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in &entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let child = if dir.ends_with('/') {
                format!("{dir}{}", entry.name)
            } else {
                format!("{dir}/{}", entry.name)
            };
            rows.push(serde_json::json!({
                "path": child,
                "name": entry.name,
                "kind": entry.kind,
                "size": entry.size,
                "link_target": entry.link_target,
            }));
            if recursive && entry.is_dir() {
                stack.push((child, false));
            }
        }
    }
    Ok(rows)
}

/// One-shot CLI dispatch used by `main` when the user runs
/// `configuratorlinux device <subcommand>`.
pub fn run_cli(args: &[String]) -> Result<(), DeviceError> {
    // `configuratorlinux device` with no verb must print usage, not panic on
    // `args[1..]`.
    let rest = args.get(1..).unwrap_or(&[]);
    // `-h` / `--help` must print usage, not run the verb: `device list --help`
    // used to enumerate devices and exit 0.
    let verb = args.first().map(String::as_str).unwrap_or("");
    if verb == "-h" || verb == "--help" || crate::cli::help_requested(rest) {
        println!("{}", device_usage(verb));
        return Ok(());
    }
    // A missing verb is a usage error, not a successful no-op (`device
    // --help` above stays exit 0). Handle it explicitly rather than relying
    // on the unknown-verb arm so `main` can never see `Ok(())` for this.
    if verb.is_empty() {
        eprintln!("{}", device_usage(""));
        std::process::exit(2);
    }
    // An unknown flag is a usage error, and it has to be caught before the
    // verb runs: `device pair <udid>` with a typo'd `--timout` silently used
    // the 60 s default, which on a slow debug build is the difference between
    // a successful pairing and a "the trust prompt timed out" report.
    if let Some(known) = device_known_flags(verb) {
        let name = format!("device {verb}");
        if crate::cli::reject_unknown_flags(&name, rest, known, &device_usage(verb)) {
            // `run_cli` reports through its `Result`, but a usage error is a
            // process exit code here — the same way the missing-UDID paths
            // below report theirs.
            std::process::exit(2);
        }
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(DeviceError::Io)?;

    // Use the production Idevice impl. Tests for run_cli go through `list_devices` /
    // `fetch_device_info` directly with a MockIdevice.
    let dev = ProdIdevice::new();

    match args.first().map(String::as_str) {
        Some("list") => {
            // An enumeration failure is not an empty list: exit 4 with the
            // reason ("start usbmuxd" was printed for a daemon that was
            // running but refusing this user).
            let devices = match list_devices(&dev) {
                Ok(d) => d,
                Err(e @ DeviceError::PermissionDenied(_)) => {
                    eprintln!(
                        "hint: usbmuxd is running but this user may not open its socket — \
                         add the user to the group that owns /var/run/usbmuxd, or install \
                         assets/linux/99-apple-device.rules"
                    );
                    return Err(e);
                }
                Err(e) => return Err(e),
            };
            if devices.is_empty() {
                // usbmuxd answered and listed nothing: the daemon is fine,
                // there is just no device attached.
                eprintln!("(no devices connected — usbmuxd is running and lists no iOS device)");
                std::process::exit(4);
            }
            if args.iter().any(|a| a == "--json") {
                // The documented shape (cli-reference §device list) is flat,
                // not the internal `DeviceSummary` nesting.
                let rows: Vec<DeviceListRow> = devices.iter().map(DeviceListRow::from).collect();
                match serde_json::to_string_pretty(&rows) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("error: cannot render JSON: {e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            let verbose = args.iter().any(|a| a == "-v" || a == "--verbose");
            for d in &devices {
                let (product, ios) = d
                    .info
                    .as_ref()
                    .map(|i| {
                        (
                            i.product_type.as_deref().unwrap_or("?").to_string(),
                            i.product_version.as_deref().unwrap_or("?").to_string(),
                        )
                    })
                    .unwrap_or_else(|| ("?".into(), "?".into()));
                if verbose {
                    // Documented as "include serial + WiFi MAC + UDID full".
                    let serial = d
                        .info
                        .as_ref()
                        .and_then(|i| i.serial_number.clone())
                        .unwrap_or_else(|| "—".into());
                    let wifi = d
                        .info
                        .as_ref()
                        .and_then(|i| i.wifi_mac_address.clone())
                        .unwrap_or_else(|| "—".into());
                    println!(
                        "{udid}\t{state}\t{product}\t{ios}\t{serial}\t{wifi}",
                        udid = d.udid,
                        state = d.state,
                        product = product,
                        ios = ios,
                    );
                } else {
                    println!(
                        "{udid}\t{state}\t{product}\t{ios}",
                        udid = d.udid,
                        state = d.state,
                        product = product,
                        ios = ios,
                    );
                }
            }
        }
        Some("info") => {
            let udid = match crate::cli::first_positional(&args[1..], &[]) {
                Some(u) => u,
                None => {
                    eprintln!("{}", device_usage("info"));
                    std::process::exit(2);
                }
            };
            let lk = dev.lockdown(&udid)?;
            let info = rt.block_on(async { fetch_device_info(&lk).await })?;
            if args.iter().any(|a| a == "--json") {
                match serde_json::to_string_pretty(&info) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("error: cannot render JSON: {e}");
                        std::process::exit(1);
                    }
                }
            } else {
                println!("{info}");
            }
        }
        Some("pair") => {
            let udid = pair_udid(args).unwrap_or_default();
            if udid.is_empty() {
                return Err(DeviceError::DeviceNotFound("<no udid provided>".into()));
            }
            let timeout = match parse_timeout(args) {
                Ok(Some(t)) => t,
                Ok(None) => CLI_PAIR_TIMEOUT,
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(2);
                }
            };
            // Blocks while the device shows its "Trust This Computer?"
            // prompt; the operator taps Trust on the device itself.
            rt.block_on(pairing::pair_device_with_timeout(&udid, timeout))
                .map_err(|e| {
                    if matches!(e, DeviceError::PairingTimeout) {
                        eprintln!(
                            "note: the trust prompt timed out after {}s. \
                             A debug build generates the host key slowly — \
                             retry with --timeout 300.",
                            timeout.as_secs()
                        );
                    }
                    e
                })?;
            tracing::info!("device pair: {udid} paired");
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::json!({ "udid": udid, "paired": true }));
            } else {
                println!("✓ paired {udid}");
            }
        }
        Some("restart") => {
            let udid = pair_udid(args).unwrap_or_default();
            if udid.is_empty() {
                eprintln!("{}", device_usage("restart"));
                std::process::exit(2);
            }
            if !args.iter().any(|a| a == "--yes") {
                eprintln!(
                    "refusing to restart {udid} without --yes: this reboots the device and \
                     interrupts any in-flight enrollment or restore"
                );
                eprintln!("{}", device_usage("restart"));
                std::process::exit(2);
            }
            let res = rt.block_on(async {
                let lk = dev.lockdown(&udid)?;
                let svc = lk.start_service(MOBILE_CONFIG_SERVICE_NAME).await?;
                svc.restart_device().await?;
                Ok::<(), DeviceError>(())
            });
            res?;
            tracing::info!("device restart: {udid} reboot requested");
            if args.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    serde_json::json!({
                        "udid": udid,
                        "restart": "ok",
                    })
                );
            } else {
                println!("✓ restart requested for {udid}");
            }
        }
        Some("recovery") => {
            let udid = pair_udid(args).unwrap_or_default();
            if udid.is_empty() {
                eprintln!("{}", device_usage("recovery"));
                std::process::exit(2);
            }
            if !args.iter().any(|a| a == "--yes") {
                eprintln!(
                    "refusing to send {udid} into recovery without --yes: this reboots the \
                     device into recovery mode and interrupts any in-flight enrollment or \
                     restore"
                );
                eprintln!("{}", device_usage("recovery"));
                std::process::exit(2);
            }
            let res = rt.block_on(async {
                let lk = dev.lockdown(&udid)?;
                lk.enter_recovery().await?;
                Ok::<(), DeviceError>(())
            });
            res?;
            tracing::info!("device recovery: {udid} entering recovery");
            if args.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    serde_json::json!({
                        "udid": udid,
                        "recovery": "ok",
                    })
                );
            } else {
                println!("✓ entering recovery for {udid}");
            }
        }
        Some("afc") => {
            // `device afc ls <udid> <path>` — the sub-verb is the second
            // token, so anything but `ls` (or a missing pair of
            // arguments) is a usage error, never a silent no-op.
            if args.get(1).map(String::as_str) != Some("ls") {
                eprintln!("{}", device_usage("afc"));
                std::process::exit(2);
            }
            let Some((udid, path)) = afc_args(args) else {
                eprintln!("{}", device_usage("afc"));
                std::process::exit(2);
            };
            let json = args.iter().any(|a| a == "--json");
            let recursive = args.iter().any(|a| a == "--recursive");
            let lk = dev.lockdown(&udid)?;
            let rows = rt.block_on(walk_afc(&lk, &path, recursive))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "path": path,
                        "recursive": recursive,
                        "entries": rows,
                    }))
                    .unwrap_or_default()
                );
            } else {
                for row in &rows {
                    println!("{}", row["path"].as_str().unwrap_or_default());
                }
            }
        }
        Some("syslog") => {
            let udid = pair_udid(args).unwrap_or_default();
            if udid.is_empty() {
                eprintln!("{}", device_usage("syslog"));
                std::process::exit(2);
            }
            // Repeatable --filter; a dangling value is a usage error,
            // not "filter on nothing".
            let filters = match crate::cli::find_values(args, "--filter") {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("error: {e}");
                    eprintln!("{}", device_usage("syslog"));
                    std::process::exit(2);
                }
            };
            // `--no-color` is accepted for parity with the documented
            // flags; the tail emits plain text either way (the relay
            // lines carry no colour of their own, and colouring a
            // piped stream would corrupt it).
            let _ = args.iter().any(|a| a == "--no-color");
            let lk = dev.lockdown(&udid)?;
            // Lines stream until Ctrl-C or the relay ends. The tail
            // runs on the CLI runtime (like every other device verb);
            // per-line reads spawn onto the handle's own runtime
            // inside `syslog_next_line`. Each line is flushed as it
            // arrives: a tail that buffers is indistinguishable from
            // a dead one.
            use std::io::Write as _;
            let mut stdout = std::io::stdout().lock();
            let res = rt.block_on(async {
                loop {
                    match lk.syslog_next_line().await {
                        Ok(Some(text)) => {
                            if crate::device::syslog::line_matches(&text, &filters) {
                                let _ = writeln!(stdout, "{text}");
                                let _ = stdout.flush();
                            }
                        }
                        Ok(None) => break Ok::<(), DeviceError>(()),
                        Err(e) => break Err(e),
                    }
                }
            });
            res?
        }
        Some("reset") => {
            let udid = pair_udid(args).unwrap_or_default();
            if udid.is_empty() {
                return Err(DeviceError::DeviceNotFound("<no udid provided>".into()));
            }
            if !args.iter().any(|a| a == "--yes") {
                eprintln!(
                    "refusing to reset {udid} without --yes: this erases all content and \
                     settings (the installed iOS version is kept; no IPSW is flashed)"
                );
                std::process::exit(2);
            }
            let res = rt.block_on(async {
                let lk = dev.lockdown(&udid)?;
                let svc = lk.start_service(MOBILE_CONFIG_SERVICE_NAME).await?;
                svc.erase_device(true, true).await?;
                Ok::<(), DeviceError>(())
            });
            res?;
            tracing::info!("device reset: {udid} erased (iOS kept)");
            if args.iter().any(|a| a == "--json") {
                println!(
                    "{}",
                    serde_json::json!({
                        "udid": udid,
                        "reset": "ok",
                    })
                );
            } else {
                println!("✓ reset requested for {udid} (content erased; iOS kept)");
            }
        }
        _ => {
            eprintln!(
                "usage: configuratorlinux device <list|info <udid>|pair <udid>|restart <udid>|recovery <udid>|syslog <udid>|afc ls <udid> <path>|reset <udid>>"
            );
            std::process::exit(2);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn pair_udid_is_found_before_the_flags() {
        assert_eq!(
            pair_udid(&args(&["pair", "00008120-001234EF12", "--timeout", "30"])),
            Some("00008120-001234EF12".to_string())
        );
    }

    /// `device list --json` is documented with a flat shape; it used to print
    /// the human table regardless of the flag.
    #[test]
    fn device_list_json_rows_carry_the_documented_fields() {
        let mut info = crate::device::info::DeviceInfo::partial("00008110-001234ABCD");
        info.device_name = Some("Acme-iPad".into());
        info.product_type = Some("iPad13,4".into());
        info.product_version = Some("17.5.1".into());
        info.model_number = Some("MP2F3LL/A".into());
        info.is_supervised = Some(true);
        let row = DeviceListRow::from(&crate::device::list::DeviceSummary {
            udid: info.udid.clone(),
            info: Some(info),
            state: "paired".into(),
        });
        let json = serde_json::to_value(&row).unwrap();
        for key in [
            "udid",
            "device_name",
            "product_type",
            "product_version",
            "state",
            "is_supervised",
            "model_number",
        ] {
            assert!(
                json.get(key).is_some(),
                "documented key {key} missing from {json}"
            );
        }
        assert_eq!(json["udid"], "00008110-001234ABCD");
        assert_eq!(json["state"], "paired");
        assert_eq!(json["is_supervised"], true);
    }

    #[test]
    fn pair_udid_is_found_after_the_flags() {
        assert_eq!(
            pair_udid(&args(&["pair", "--timeout", "30", "00008120-001234EF12"])),
            Some("00008120-001234EF12".to_string())
        );
    }

    #[test]
    fn pair_udid_is_none_when_missing() {
        assert_eq!(pair_udid(&args(&["pair", "--json"])), None);
    }

    #[test]
    fn timeout_flag_is_parsed() {
        assert_eq!(
            parse_timeout(&args(&["pair", "--timeout", "45", "udid"])).unwrap(),
            Some(std::time::Duration::from_secs(45))
        );
        assert_eq!(parse_timeout(&args(&["pair", "udid"])).unwrap(), None);
        // The `=` spelling was previously accepted by the unknown-flag gate
        // and then ignored, so pairing silently used the 60 s default.
        assert_eq!(
            parse_timeout(&args(&["pair", "--timeout=5", "udid"])).unwrap(),
            Some(std::time::Duration::from_secs(5))
        );
        assert!(parse_timeout(&args(&["pair", "--timeout"])).is_err());
        assert!(parse_timeout(&args(&["pair", "--timeout", "soon"])).is_err());
        // Zero and values whose deadline would overflow are usage errors,
        // not a zero/immediate or panicking wait.
        assert!(parse_timeout(&args(&["pair", "--timeout", "0"])).is_err());
        assert!(parse_timeout(&args(&["pair", "--timeout=0"])).is_err());
        assert!(parse_timeout(&args(&["pair", "--timeout", "999999"])).is_err());
    }

    #[test]
    fn afc_args_skips_the_config_dir_value_in_both_spellings() {
        assert_eq!(
            afc_args(&args(&[
                "afc",
                "ls",
                "--config-dir",
                "/tmp/cfg",
                "udid-a",
                "/path"
            ])),
            Some(("udid-a".to_string(), "/path".to_string()))
        );
        assert_eq!(
            afc_args(&args(&[
                "afc",
                "--config-dir=/tmp/cfg",
                "ls",
                "udid-a",
                "/path",
                "--json"
            ])),
            Some(("udid-a".to_string(), "/path".to_string()))
        );
    }

    #[test]
    fn pair_udid_skips_single_dash_flags_and_their_values() {
        assert_eq!(
            pair_udid(&args(&["pair", "-v", "--timeout=5", "--json", "udid"])),
            Some("udid".to_string())
        );
    }

    #[tokio::test]
    async fn a_subdirectory_listing_error_does_not_abort_the_recursive_walk() {
        use crate::device::afc::AfcEntry;
        let m = crate::device::idevice_trait::MockIdevice::default();
        let entry = |name: &str, kind: &str| AfcEntry {
            name: name.into(),
            kind: kind.into(),
            size: None,
            link_target: None,
        };
        m.afc_dirs.lock().unwrap().insert(
            "/root".into(),
            vec![entry("good", "S_IFDIR"), entry("bad", "S_IFDIR")],
        );
        m.afc_dirs
            .lock()
            .unwrap()
            .insert("/root/good".into(), vec![entry("file", "S_IFREG")]);
        let lk = m.build_handle("udid", std::collections::HashMap::new());

        let rows = walk_afc(&lk, "/root", true)
            .await
            .expect("a subdir failure must not abort the walk");
        let paths: Vec<&str> = rows.iter().filter_map(|r| r["path"].as_str()).collect();
        assert!(paths.contains(&"/root/good"), "{paths:?}");
        assert!(paths.contains(&"/root/good/file"), "{paths:?}");
        assert!(paths.contains(&"/root/bad"), "{paths:?}");
    }

    #[tokio::test]
    async fn a_root_listing_error_stays_fatal() {
        let m = crate::device::idevice_trait::MockIdevice::default();
        let lk = m.build_handle("udid", std::collections::HashMap::new());
        assert!(walk_afc(&lk, "/missing", true).await.is_err());
    }
}
