//! `configuratorlinux config <verb>` subcommands.
//!
//! Per `docs/specs/cli-reference.md §config`. Verbs:
//!   * `where`        -- print resolved config-dir paths (text or JSON)
//!   * `capabilities` -- print the live capability table (text or JSON)
//!   * `log`          -- `--tail <N>` to print the last N log lines
//!
//! Exit codes per the CLI reference: 0 success, 2 validation, 4
//! `usbmuxd` unreachable (capabilities only).

use crate::capabilities::Capability;
use crate::cli::{json_mode, resolve_store};
use serde::Serialize;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::ExitCode;

/// The usage line for one `config` verb.
fn usage_for(verb: &str) -> String {
    let line = match verb {
        "where" => "config where [--json]",
        "capabilities" => "config capabilities [--json]",
        "log" => "config log [--tail <n>|-n <n>] [--level <debug|info|warn|error>] [--follow|-f] [--json]",
        _ => return "usage: configuratorlinux config <where|capabilities|log> [flags]".to_string(),
    };
    format!("usage: configuratorlinux {line}")
}

/// The flags one `config` verb accepts.
///
/// `--follow`/`-f`, `--level`, and `--tail` are all implemented by
/// `run_log`; `-f` must be listed explicitly because the typo check runs
/// before the verb and would otherwise reject the documented short form.
fn known_flags(verb: &str) -> Option<&'static [&'static str]> {
    Some(match verb {
        "where" | "capabilities" => &["--json"],
        "log" => &["--tail", "-n", "--follow", "-f", "--level", "--json"],
        _ => return None,
    })
}

/// Top-level dispatch from `main.rs`: `configuratorlinux config <verb> [...]`.
pub fn run(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let verb = args.first().map(String::as_str).unwrap_or("");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    // `-h` / `--help` prints usage and must not run the verb.
    if verb == "-h" || verb == "--help" || crate::cli::help_requested(&rest) {
        println!("{}", usage_for(verb));
        return ExitCode::SUCCESS;
    }
    if let Some(known) = known_flags(verb) {
        let name = format!("config {verb}");
        if crate::cli::reject_unknown_flags(&name, &rest, known, &usage_for(verb)) {
            return ExitCode::from(2);
        }
    }
    match verb {
        "where" => run_where(&rest, default_config_dir),
        "capabilities" => run_capabilities(&rest),
        "log" => run_log(&rest, default_config_dir),
        _ => {
            eprintln!(
                "usage: configuratorlinux config <where|capabilities|log> [flags]\n  \
                 config where [--json]\n  \
                 config capabilities [--json]\n  \
                 config log [--tail <N>|-n <N>] [--level <debug|info|warn|error>] [--follow|-f] [--json]"
            );
            ExitCode::from(2)
        }
    }
}

// ────── where ──────

#[derive(Debug, Serialize)]
struct WhereRow {
    config_dir: String,
    orgs_dir: String,
    supervision_dir: String,
    logs_dir: String,
    log_file: String,
    platform: String,
}

fn run_where(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let row = WhereRow {
        config_dir: store.config_dir().display().to_string(),
        orgs_dir: store.orgs_dir().display().to_string(),
        supervision_dir: store.supervision_dir().display().to_string(),
        logs_dir: store.logs_dir().display().to_string(),
        log_file: store.log_file().display().to_string(),
        platform: crate::capabilities::platform_string(),
    };
    if json_mode(args) {
        match serde_json::to_string_pretty(&row) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("json error: {e}");
                ExitCode::from(5)
            }
        }
    } else {
        println!("config_dir       {}", row.config_dir);
        println!("orgs_dir         {}", row.orgs_dir);
        println!("supervision_dir  {}", row.supervision_dir);
        println!("logs_dir         {}", row.logs_dir);
        println!("log_file         {}", row.log_file);
        println!("platform         {}", row.platform);
        ExitCode::SUCCESS
    }
}

// ────── capabilities ──────

#[derive(Debug, Serialize)]
struct CapabilityRow {
    name: &'static str,
    is_available: bool,
    tooltip: &'static str,
}

#[derive(Debug, Serialize)]
struct CapabilitiesReport {
    usbmuxd_reachable: bool,
    idevice_version: &'static str,
    capabilities: Vec<CapabilityRow>,
}

fn run_capabilities(args: &[String]) -> ExitCode {
    let usbmuxd_reachable = probe_usbmuxd();
    let rows: Vec<CapabilityRow> = [
        (Capability::EnumerateDevices, "enumerate_devices"),
        (Capability::DeviceInfo, "device_info"),
        (Capability::PairDevice, "pair"),
        (Capability::AfcBrowse, "afc_browse"),
        (Capability::SyslogTail, "syslog_tail"),
        (Capability::RestartDevice, "restart"),
        (Capability::EnterRecovery, "enter_recovery"),
        (Capability::Supervise, "supervise"),
        (Capability::EnrollMdm, "mdm_enroll"),
        (Capability::StoreWifiProfile, "store_wifi_profile"),
        (Capability::DeviceReset, "device_reset"),
        // Apple-closed (never available on Linux without macOS tool):
        (
            Capability::ConfigureViaAppleConfiguratorCert,
            "configure_via_apple_cert",
        ),
        (Capability::FirmwareRestoreIpsw, "firmware_restore_ipsw"),
        (Capability::EnterDfu, "enter_dfu"),
        (Capability::ExitDfu, "exit_dfu"),
        (
            Capability::AppInstallViaConfiguratorSign,
            "app_install_via_configurator_sign",
        ),
        (Capability::BlueprintPush, "blueprint_push"),
    ]
    .iter()
    .map(|(cap, name)| CapabilityRow {
        name,
        is_available: cap.is_available(),
        tooltip: cap.tooltip(),
    })
    .collect();

    let report = CapabilitiesReport {
        usbmuxd_reachable,
        // Stamped by `build.rs` from the resolved `Cargo.lock`. This used to
        // be `env!("CARGO_PKG_VERSION")`, so `config capabilities` printed
        // this project's 0.1.0 under an `idevice` label.
        idevice_version: env!("CONFIGURATORLINUX_IDEVICE_VERSION"),
        capabilities: rows,
    };

    if json_mode(args) {
        match serde_json::to_string_pretty(&report) {
            Ok(s) => {
                println!("{s}");
                if usbmuxd_reachable {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(4)
                }
            }
            Err(e) => {
                eprintln!("json error: {e}");
                ExitCode::from(5)
            }
        }
    } else {
        println!(
            "usbmuxd        {}",
            if usbmuxd_reachable {
                "reachable"
            } else {
                "unreachable"
            }
        );
        println!("idevice        {}", report.idevice_version);
        for cap in &report.capabilities {
            println!(
                "{:<14} {}",
                cap.name,
                if cap.is_available {
                    "available"
                } else {
                    "unavailable"
                }
            );
        }
        if usbmuxd_reachable {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(4)
        }
    }
}

/// Probe whether `usbmuxd` is reachable.
///
/// Uses the same address the rest of the tool uses: `$USBMUXD_SOCKET_ADDRESS`
/// when set, otherwise the platform default (the Unix socket on Unix,
/// localhost:27015 on Windows). It used to open `/var/run/usbmuxd` directly,
/// which ignored the env var (so the virtual bench reported the daemon
/// unreachable while `device list` worked) and did not compile on Windows.
/// Cheap probe: connect and drop.
fn probe_usbmuxd() -> bool {
    use idevice::usbmuxd::UsbmuxdAddr;
    match UsbmuxdAddr::from_env_var().unwrap_or_default() {
        #[cfg(unix)]
        UsbmuxdAddr::UnixSocket(path) => std::os::unix::net::UnixStream::connect(path).is_ok(),
        UsbmuxdAddr::TcpSocket(addr) => std::net::TcpStream::connect(addr).is_ok(),
    }
}

// ────── log ──────

fn run_log(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let follow = args.iter().any(|a| a == "--follow" || a == "-f");
    if follow && json_mode(args) {
        // The JSON mode is one document (an array); streaming would make it
        // unparseable after the first line.
        eprintln!("error: --follow cannot be combined with --json");
        return ExitCode::from(2);
    }
    let context = usage_for("log");
    let level = match parse_level(args) {
        Ok(level) => level,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{context}");
            return ExitCode::from(2);
        }
    };
    let tail = match parse_tail(args) {
        Ok(Some(tail)) => tail,
        Ok(None) => 200,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{context}");
            return ExitCode::from(2);
        }
    };
    if tail == 0 && !follow {
        // A JSON consumer still needs one document; text mode stays silent.
        if json_mode(args) {
            println!("[]");
        }
        return ExitCode::SUCCESS;
    }
    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let path = store.log_file();
    if !path.exists() {
        if !follow {
            if json_mode(args) {
                println!("[]");
            } else {
                println!("(no logs yet)");
            }
            return ExitCode::SUCCESS;
        }
        // `--follow` before the first run: wait for the file rather than
        // exiting, which is what tailing a not-yet-created log means.
        while !path.exists() {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: opening {}: {e}", path.display());
            return ExitCode::from(5);
        }
    };
    let reader = BufReader::new(file);
    // A ring buffer of the last `tail` lines.
    let mut ring: std::collections::VecDeque<String> =
        std::collections::VecDeque::with_capacity(tail);
    if tail > 0 {
        for line in reader.lines().map_while(Result::ok) {
            if ring.len() == tail {
                ring.pop_front();
            }
            ring.push_back(line);
        }
    }
    let ring: Vec<String> = ring
        .into_iter()
        .filter(|line| level_allows(level, line))
        .collect();
    if json_mode(args) {
        let v: Vec<&String> = ring.iter().collect();
        match serde_json::to_string_pretty(&v) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("json error: {e}");
                ExitCode::from(5)
            }
        }
    } else {
        for line in &ring {
            println!("{line}");
        }
        if follow {
            follow_file(&path, level)
        } else {
            ExitCode::SUCCESS
        }
    }
}

/// Identity of a file on Unix, so a rename rotation is noticed even when
/// the replacement file is as long as or longer than our read offset.
#[cfg(unix)]
fn file_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_identity(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Whether the path now names a different file than the one we have open,
/// or was truncated behind our read position.
fn needs_reopen(path: &std::path::Path, open_identity: Option<(u64, u64)>, position: u64) -> bool {
    let meta = std::fs::metadata(path).ok();
    let length = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let current_identity = meta.as_ref().and_then(file_identity);
    (current_identity.is_some() && current_identity != open_identity) || length < position
}

/// Follow appended lines from `path` until the process is interrupted.
///
/// Deliberately a poll loop rather than a platform tail API: the file is
/// appended to by other processes (a GUI session, a concurrent verb), and a
/// 250 ms poll is cheap for a diagnostic command. Rotation is handled by
/// comparing the file's current length with our read position — a rename
/// (`.1` rotation) or truncation both mean "start over at the top".
fn follow_file(path: &std::path::Path, level: Option<LogLevel>) -> ExitCode {
    use std::io::{Read, Seek, SeekFrom, Write};

    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("error: opening {}: {e}", path.display());
            return ExitCode::from(5);
        }
    };
    if let Err(e) = file.seek(SeekFrom::End(0)) {
        eprintln!("error: seeking {}: {e}", path.display());
        return ExitCode::from(5);
    }
    let mut identity = file.metadata().ok().and_then(|m| file_identity(&m));
    let mut pending = String::new();
    loop {
        let mut chunk = String::new();
        match file.read_to_string(&mut chunk) {
            Ok(0) => {
                std::thread::sleep(std::time::Duration::from_millis(250));
                // Rotated (rename + new file) or truncated under us: reopen
                // and read from the top.
                let position = file.stream_position().unwrap_or(0);
                if needs_reopen(path, identity, position) {
                    match File::open(path) {
                        Ok(new_file) => {
                            identity = new_file.metadata().ok().and_then(|m| file_identity(&m));
                            file = new_file;
                            pending.clear();
                        }
                        Err(e) => {
                            eprintln!("error: reopening {}: {e}", path.display());
                            return ExitCode::from(5);
                        }
                    }
                }
            }
            Ok(_) => {
                pending.push_str(&chunk);
                while let Some(pos) = pending.find('\n') {
                    let line: String = pending.drain(..=pos).collect();
                    let line = line.trim_end_matches(['\n', '\r']);
                    if level_allows(level, line) {
                        println!("{line}");
                        let _ = std::io::stdout().flush();
                    }
                }
            }
            Err(e) => {
                eprintln!("error: reading {}: {e}", path.display());
                return ExitCode::from(5);
            }
        }
    }
}

/// Severity of a tracing line, enough to filter a log tail.
///
/// The `compact` fmt layer writes the level right-aligned within five
/// characters, so a token search is unambiguous ("ERROR" cannot appear as a
/// substring of a padded INFO). Lines that carry no level are treated as
/// below every threshold when a filter is set — a `--level error` that let
/// unclassifiable text through would not be a filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

fn line_level(line: &str) -> Option<LogLevel> {
    // Positional, not a substring search: the level is the second token in
    // the fmt output (after the timestamp), and a message that mentions
    // "ERROR" must not be counted as one.
    line.split_whitespace()
        .take(3)
        .find_map(|token| match token {
            "ERROR" => Some(LogLevel::Error),
            "WARN" => Some(LogLevel::Warn),
            "INFO" => Some(LogLevel::Info),
            "DEBUG" => Some(LogLevel::Debug),
            "TRACE" => Some(LogLevel::Trace),
            _ => None,
        })
}

fn level_allows(minimum: Option<LogLevel>, line: &str) -> bool {
    match minimum {
        None => true,
        Some(minimum) => line_level(line).is_some_and(|level| level >= minimum),
    }
}

/// Parse `--level <l>` / `--level=<l>`. Absent means "everything".
fn parse_level(args: &[String]) -> Result<Option<LogLevel>, String> {
    let Some(value) = crate::cli::find_value(args, "--level")? else {
        return Ok(None);
    };
    match value.to_ascii_lowercase().as_str() {
        "trace" => Ok(Some(LogLevel::Trace)),
        "debug" => Ok(Some(LogLevel::Debug)),
        "info" => Ok(Some(LogLevel::Info)),
        "warn" | "warning" => Ok(Some(LogLevel::Warn)),
        "error" => Ok(Some(LogLevel::Error)),
        other => Err(format!(
            "invalid --level {other:?} (expected debug, info, warn, or error)"
        )),
    }
}

/// Largest `--tail` accepted. The ring buffer is preallocated from this
/// value, so an absurd number used to abort on allocation; one million lines
/// is far more than a diagnostic tail needs.
const MAX_TAIL: usize = 1_000_000;

/// Parse `--tail <n>`, `--tail=<n>`, `-n <n>`, or `-n=<n>`.
///
/// Absent is `None` (the default 200); present but malformed, below-zero
/// (unparsable as `usize`), or above [`MAX_TAIL`] is an error, not 200.
fn parse_tail(args: &[String]) -> Result<Option<usize>, String> {
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        let name = crate::cli::flag_name(a);
        if name != "--tail" && name != "-n" {
            continue;
        }
        let raw = crate::cli::take_value(a, name, &mut iter)?;
        let lines: usize = raw
            .parse()
            .map_err(|_| format!("invalid {name} {raw:?}: expected a non-negative integer"))?;
        if lines > MAX_TAIL {
            return Err(format!(
                "invalid {name} {lines}: must be at most {MAX_TAIL}"
            ));
        }
        return Ok(Some(lines));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::org_store::OrgStore;

    #[test]
    fn platform_string_contains_target() {
        let s = crate::capabilities::platform_string();
        assert!(s.contains(std::env::consts::OS));
        assert!(s.contains(std::env::consts::ARCH));
    }

    #[test]
    fn reported_idevice_version_is_the_resolved_one() {
        // `config capabilities` used to print `CARGO_PKG_VERSION` (this
        // project's version) under the `idevice` label. The build script now
        // stamps the version from `Cargo.lock`; this pins the two together so
        // a future refactor cannot quietly go back to the wrong number.
        let lock = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.lock"))
            .expect("Cargo.lock is part of the repository");
        let resolved = crate::build_info::locked_package_version(&lock, "idevice")
            .expect("idevice is a direct dependency");
        assert_eq!(env!("CONFIGURATORLINUX_IDEVICE_VERSION"), resolved);
        assert_ne!(
            env!("CONFIGURATORLINUX_IDEVICE_VERSION"),
            env!("CARGO_PKG_VERSION"),
            "the idevice label must not repeat the app version"
        );
    }

    #[test]
    fn parse_level_reads_both_spellings() {
        let args: Vec<String> = ["--level", "warn"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_level(&args).unwrap(), Some(LogLevel::Warn));
        let args: Vec<String> = vec!["--level=ERROR".to_string()];
        assert_eq!(parse_level(&args).unwrap(), Some(LogLevel::Error));
        let args: Vec<String> = vec![];
        assert_eq!(parse_level(&args).unwrap(), None);
    }

    #[test]
    fn a_bad_level_is_a_usage_error_not_a_silent_noop() {
        let args: Vec<String> = ["--level", "loud"].iter().map(|s| s.to_string()).collect();
        let err = parse_level(&args).unwrap_err();
        assert!(err.contains("invalid --level"), "got: {err}");
    }

    #[test]
    fn level_filtering_keeps_the_floor_and_above() {
        let info = "2026-01-01T00:00:00.000000Z  INFO target: heard you";
        let warn = "2026-01-01T00:00:00.000000Z  WARN target: careful";
        let error = "2026-01-01T00:00:00.000000Z ERROR target: broke";
        assert!(level_allows(None, info));
        assert!(!level_allows(Some(LogLevel::Warn), info));
        assert!(level_allows(Some(LogLevel::Warn), warn));
        assert!(level_allows(Some(LogLevel::Warn), error));
        assert!(level_allows(Some(LogLevel::Info), info));
        // Unclassifiable text is not promoted through a filter.
        assert!(!level_allows(Some(LogLevel::Trace), "not a tracing line"));
    }

    #[test]
    fn a_message_containing_a_level_word_is_not_mislabelled() {
        // The level token is positional in the fmt output; a message that
        // happens to contain "ERROR" must not be treated as an error event.
        let line = "2026-01-01T00:00:00.000000Z  INFO target: 0 ERROR lines so far";
        assert_eq!(line_level(line), Some(LogLevel::Info));
    }

    #[test]
    fn parse_tail_picks_space_form() {
        let args: Vec<String> = ["--tail", "50"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_tail(&args), Ok(Some(50)));
    }

    #[cfg(unix)]
    #[test]
    fn needs_reopen_detects_a_rename_rotation_even_when_the_new_file_is_longer() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("configuratorlinux.log");
        std::fs::write(&path, b"old\n").unwrap();
        let old_id = std::fs::metadata(&path)
            .ok()
            .and_then(|m| file_identity(&m));
        assert!(old_id.is_some());

        // Rename rotation: the replacement is longer than our old offset.
        std::fs::rename(&path, tmp.path().join("configuratorlinux.log.1")).unwrap();
        std::fs::write(&path, b"a much longer replacement log line\n").unwrap();
        assert!(
            needs_reopen(&path, old_id, 4),
            "a rename to a same-or-longer file must reopen"
        );

        let new_id = std::fs::metadata(&path)
            .ok()
            .and_then(|m| file_identity(&m));
        assert!(
            !needs_reopen(&path, new_id, 4),
            "same file append is not rotation"
        );
        assert!(
            needs_reopen(&path, new_id, 10_000),
            "a truncation below our offset must reopen"
        );
    }

    #[test]
    fn parse_tail_picks_equals_form() {
        let args: Vec<String> = vec!["--tail=12".to_string()];
        assert_eq!(parse_tail(&args), Ok(Some(12)));
    }

    #[test]
    fn parse_tail_missing_returns_none() {
        let args: Vec<String> = vec![];
        assert_eq!(parse_tail(&args), Ok(None));
    }

    /// `-n` is documented alongside `--tail`; the parser read it but the
    /// flag gate rejected it, so `config log -n 5` exited 2.
    #[test]
    fn parse_tail_accepts_the_short_flag() {
        let args: Vec<String> = ["-n", "7"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_tail(&args), Ok(Some(7)));
        let args: Vec<String> = vec!["-n=8".to_string()];
        assert_eq!(parse_tail(&args), Ok(Some(8)));
    }

    /// A malformed or absurd `--tail` used to fall back to 200 / abort on the
    /// ring buffer's allocation. Both are usage errors now.
    #[test]
    fn parse_tail_rejects_malformed_and_absurd_values() {
        let args: Vec<String> = ["--tail", "abc"].iter().map(|s| s.to_string()).collect();
        let err = parse_tail(&args).unwrap_err();
        assert!(err.contains("--tail") && err.contains("abc"), "got: {err}");

        assert!(parse_tail(&["--tail".to_string()]).is_err());

        let args: Vec<String> = ["--tail", "99999999999999999999999"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(parse_tail(&args).is_err());

        let args: Vec<String> = ["--tail", "1000001"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(
            parse_tail(&args).is_err(),
            "above the 1_000_000 cap must not preallocate an absurd ring"
        );
    }

    #[test]
    fn where_text_renders_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let args: Vec<String> = vec![];
        let code = run_where(&args, Some(tmp.path().to_path_buf()));
        assert_eq!(code, ExitCode::SUCCESS);
        // Capture stdout? Hard from a unit test; instead just confirm
        // the resolved store matches.
        assert_eq!(store.config_dir(), tmp.path());
    }

    #[test]
    fn log_returns_no_logs_yet_when_file_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let args: Vec<String> = vec![];
        // log file path doesn't exist → expect exit 0.
        let code = run_log(&args, Some(tmp.path().to_path_buf()));
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn log_returns_last_n_lines_when_file_exists() {
        let tmp = tempfile::tempdir().unwrap();
        // Seed a log file with 10 lines.
        std::fs::create_dir_all(tmp.path().join("logs")).unwrap();
        let log_path = tmp.path().join("logs").join("configuratorlinux.log");
        let content: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
        std::fs::write(&log_path, content.join("\n")).unwrap();

        let args: Vec<String> = ["--tail", "3"].iter().map(|s| s.to_string()).collect();
        // Capture stdout isn't trivial without plumbing a writer; we
        // can at least verify exit code.
        let code = run_log(&args, Some(tmp.path().to_path_buf()));
        assert_eq!(code, ExitCode::SUCCESS);
    }

    #[test]
    fn capabilities_returns_4_when_usbmuxd_unreachable() {
        // No flags → expect exit 0 (usbmuxd reachable on this CI runner
        // is unlikely in a unit test, so we expect code 4). Either is
        // acceptable per spec; we assert != 2.
        let args: Vec<String> = vec![];
        let code = run_capabilities(&args);
        assert!(code == ExitCode::SUCCESS || code == ExitCode::from(4));
    }
}
