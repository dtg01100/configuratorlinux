//! configuratorlinux -- Apple Configurator clone for Linux.
//!
//! Entry point. Initializes logging, then either launches the egui app
//! (default) or runs a one-shot CLI subcommand (e.g. `device list`).

// `deny`, not `forbid`: launching a path in the user's default handler on
// Windows is `ShellExecuteW`, which is an `unsafe` extern call. That one call
// site carries a scoped `#[allow(unsafe_code)]` and a SAFETY comment; every
// other module stays unsafe-free, and `forbid` made the Windows build
// impossible to compile at all. (The one other scoped exception is the
// Windows free-space probe in `firmware::preflight`, also SAFETY-commented.)
#![deny(unsafe_code)]
#![warn(missing_debug_implementations)]

use std::path::PathBuf;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;

mod app;
mod apple_legacy_import;
mod apple_organization_export;
mod apple_pkcs12;
mod apple_pkcs12_pure;
mod build_info;
mod capabilities;
mod cli;
mod cloud_config;
mod device;
mod enrollment;
mod firmware;
mod keybag;
mod keychain;
mod logging;
mod open;
mod org;
mod org_store;
mod profile;
mod secret_fs;
mod skip_setup;
#[cfg(test)]
mod testutil;
mod ui;
mod wifi;

use app::App;

/// Global flags that `docs/specs/cli-reference.md` documents *before* the
/// subcommand. Parsing them here (rather than only after the verb) is what
/// makes `configuratorlinux --config-dir DIR org list` work: `main` used to
/// dispatch on `args[1]` alone, so any leading flag was reported as an
/// unknown subcommand.
#[derive(Debug, Default, PartialEq, Eq)]
struct GlobalArgs {
    config_dir: Option<PathBuf>,
    json: bool,
    no_color: bool,
    verbose: bool,
    help: bool,
    version: bool,
}

/// Usage line for a malformed global `--config-dir`.
const GLOBAL_USAGE: &str =
    "usage: configuratorlinux [--config-dir <path>] [--json] [--no-color] [-v] <SUBCOMMAND>";

/// The value of a leading `--config-dir` token, in either spelling.
///
/// Same rules as the per-verb parser (`cli::take_value`): a space-form value
/// that looks like a flag is rejected (it is almost always the next flag), and
/// an empty path is refused — silently falling back to the process cwd would
/// read and write `./orgs`/`./logs` instead of the intended store.
fn global_config_dir_value(argv: &[String], index: usize) -> Result<PathBuf, String> {
    let token = argv
        .get(index)
        .ok_or_else(|| "--config-dir expects a path".to_string())?;
    let mut rest = argv[index + 1..].iter();
    let value = crate::cli::take_value(token, "--config-dir", &mut rest)?;
    if value.is_empty() {
        return Err("--config-dir requires a non-empty path".to_string());
    }
    Ok(PathBuf::from(value))
}

/// Consume leading global flags; everything from the first non-flag argument
/// on belongs to the subcommand (which parses its own `--config-dir`/`--json`
/// too, so both positions work).
fn parse_global_args(argv: &[String]) -> Result<(GlobalArgs, Vec<String>), String> {
    let mut out = GlobalArgs::default();
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        match a {
            "--config-dir" => {
                let value = global_config_dir_value(argv, i)?;
                out.config_dir = Some(value);
                i += 2;
            }
            _ if a.starts_with("--config-dir=") => {
                let value = global_config_dir_value(argv, i)?;
                out.config_dir = Some(value);
                i += 1;
            }
            "--json" => {
                out.json = true;
                i += 1;
            }
            "--no-color" => {
                out.no_color = true;
                i += 1;
            }
            "-v" | "--verbose" => {
                out.verbose = true;
                i += 1;
            }
            "-h" | "--help" => {
                out.help = true;
                i += 1;
            }
            "-V" | "--version" => {
                out.version = true;
                i += 1;
            }
            _ => break,
        }
    }
    Ok((out, argv[i..].to_vec()))
}

/// `version + commit hash`, as the CLI reference promises. The hash comes
/// from `build.rs`; a build outside a git checkout (a tarball, a packaged
/// binary) reports `unknown` rather than inventing one.
fn version_line() -> String {
    let hash = option_env!("CONFIGURATORLINUX_GIT_HASH").unwrap_or("unknown");
    format!("configuratorlinux {} ({hash})", env!("CARGO_PKG_VERSION"))
}

/// Install the logging stack.
///
/// Two layers: a human one on **stderr** and, when the config dir is known, a
/// plain one on the log file `config log` reads. The stderr choice matters —
/// tracing defaults to stdout, so a `-v --json` run used to interleave log
/// lines with the JSON document a script was parsing.
///
/// The layers have different floors. The file records `info` (the audit trail
/// `config log` is for); the console stays at `warn` unless `-v` or `RUST_LOG`
/// asks for more, so a normal command is as quiet as it was before the log
/// file existed.
fn init_logging(verbose: bool, log_file: Option<logging::LogFile>) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;

    // `-v` is documented as RUST_LOG=debug; an explicit RUST_LOG still wins.
    let (console_directive, file_directive) = match std::env::var("RUST_LOG").ok() {
        Some(explicit) => (explicit.clone(), explicit),
        None if verbose => ("debug".to_string(), "debug".to_string()),
        None => ("warn".to_string(), "info,idevice=warn".to_string()),
    };
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .compact()
        .with_writer(std::io::stderr)
        .with_filter(EnvFilter::new(console_directive));

    match log_file {
        Some(file) => tracing_subscriber::registry()
            .with(stderr_layer)
            .with(
                tracing_subscriber::fmt::layer()
                    .with_target(false)
                    .compact()
                    .with_ansi(false)
                    .with_writer(file)
                    .with_filter(EnvFilter::new(file_directive)),
            )
            .init(),
        None => tracing_subscriber::registry().with(stderr_layer).init(),
    }
}

/// What to call this run in the log: an allowlisted command plus its verb,
/// never a positional or flag value.
fn invocation_label(rest: &[String]) -> String {
    const VERBS: &[(&str, &[&str])] = &[
        (
            "device",
            &[
                "list",
                "info",
                "pair",
                "restart",
                "recovery",
                "syslog",
                "afc",
                "reset",
            ],
        ),
        (
            "org",
            &[
                "list",
                "create",
                "delete",
                "update",
                "set-wifi",
                "clear-wifi",
                "import",
                "export",
            ],
        ),
        (
            "enroll",
            &[
                "init",
                "validate",
                "run",
                "status",
                "activate",
                "re-enroll",
            ],
        ),
        ("profile", &["build"]),
        ("config", &["where", "capabilities", "log"]),
    ];
    let Some(command) = rest.first().map(String::as_str) else {
        return "gui".to_string();
    };
    let Some(verbs) = VERBS
        .iter()
        .find(|(name, _)| *name == command)
        .map(|(_, verbs)| *verbs)
    else {
        return "gui".to_string();
    };
    match rest.get(1).map(String::as_str) {
        Some(verb) if verbs.contains(&verb) => format!("{command} {verb}"),
        _ => command.to_string(),
    }
}

/// `config log` only reads the log file. Opening the writer first would
/// rotate a large log before the command could read it (and append a line
/// that changes the tail it was asked for).
fn is_read_only_log_command(rest: &[String]) -> bool {
    matches!(rest, [command, verb, ..] if command.as_str() == "config" && verb.as_str() == "log")
}

/// The config dir a run should use: the global flag, the verb's own
/// `--config-dir`, then the platform default. Logging resolves it the same
/// way the verbs do, so the file lands where `config log` will look.
fn resolve_config_dir(
    global: Option<&PathBuf>,
    rest: &[String],
) -> Result<Option<PathBuf>, String> {
    let dir = match global {
        Some(dir) => Some(dir.clone()),
        None => cli::parse_config_dir(rest)?,
    };
    if let Some(dir) = &dir {
        // Both spellings are validated here as well: the global reader and the
        // verb parser are separate, and an empty path must never reach logging
        // or the store (it would silently mean the process cwd).
        if dir.as_os_str().is_empty() {
            return Err("--config-dir requires a non-empty path".to_string());
        }
        return Ok(Some(dir.clone()));
    }
    Ok(org_store::OrgStore::from_xdg()
        .ok()
        .map(|store| store.config_dir().to_path_buf()))
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (global, rest) = match parse_global_args(&argv) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{GLOBAL_USAGE}");
            return ExitCode::from(2);
        }
    };

    install_crypto_provider();

    if global.version {
        println!("{}", version_line());
        return ExitCode::SUCCESS;
    }
    if global.help {
        print_help();
        return ExitCode::SUCCESS;
    }

    let config_dir = match resolve_config_dir(global.config_dir.as_ref(), &rest) {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{GLOBAL_USAGE}");
            return ExitCode::from(2);
        }
    };
    let log_file = if is_read_only_log_command(&rest) {
        None
    } else {
        config_dir.as_deref().and_then(|dir| {
            let path = org_store::OrgStore::new(dir).log_file();
            match logging::LogFile::open(&path) {
                Ok(file) => Some(file),
                Err(e) => {
                    // An unwritable log must not stop the command.
                    eprintln!("warning: cannot write {}: {e}", path.display());
                    None
                }
            }
        })
    };
    init_logging(global.verbose, log_file);
    match config_dir.as_deref() {
        Some(dir) => tracing::info!(
            "{}: {} (config {})",
            version_line(),
            invocation_label(&rest),
            dir.display()
        ),
        None => tracing::info!("{}: {}", version_line(), invocation_label(&rest)),
    }

    let Some(command) = rest.first().cloned() else {
        return run_gui(global.config_dir);
    };
    // The subcommand's own arguments, plus `--json` when it was given
    // globally. `--config-dir` is threaded through the `default_config_dir`
    // parameter each CLI module already takes.
    let mut forwarded: Vec<String> = rest.iter().skip(1).cloned().collect();
    if global.json {
        forwarded.push("--json".into());
    }

    match command.as_str() {
        "device" => {
            // `-v` also means "include serial + WiFi MAC" for `device list`
            // (see cli-reference §device list); forward the global spelling.
            if global.verbose {
                forwarded.push("-v".into());
            }
            match device::run_cli(&forwarded) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: {e}");
                    cli_exit_code_for_device(&e)
                }
            }
        }
        "org" => cli::org::run(&forwarded, global.config_dir),
        "enroll" => cli::enroll::run(&forwarded, global.config_dir),
        "profile" => cli::profile::run(&forwarded, global.config_dir),
        "config" => cli::config::run(&forwarded, global.config_dir),
        other => {
            eprintln!("unknown subcommand: {other}");
            print_help();
            ExitCode::from(2)
        }
    }
}

fn run_gui(config_dir: Option<PathBuf>) -> ExitCode {
    let options = eframe::NativeOptions::default();
    if let Err(e) = eframe::run_native(
        "configuratorlinux",
        options,
        Box::new(move |cc| {
            // Install the mockup's dark style once, before any screen
            // paints; without this ComboBoxes/nav chips keep egui defaults.
            crate::ui::theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new(config_dir)) as Box<dyn eframe::App>)
        }),
    ) {
        eprintln!("eframe exited with error: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// Install the process-default rustls crypto provider.
///
/// `idevice` has its own `ensure_default_crypto_provider()`, but it is
/// `pub(crate)` — so the host application has to do this itself. Without
/// it, the first HTTPS call made through `reqwest` (which is how
/// `idevice::tss` reaches Apple's signing server) **panics** rather
/// than returning an error:
///
///     thread 'main' panicked at reqwest-0.13.1/src/async_impl/client.rs:2450
///     No provider set
///
/// aws-lc-rs is the backend we already depend on via `idevice`'s `aws-lc`
/// feature — Apple's pairing handshake needs TLS 1.3 cipher suites that
/// ring does not cover — so installing the same provider keeps one
/// implementation in the process rather than two.
///
/// Idempotent: a provider can only be installed once, and a second call is
/// a no-op rather than an error.
///
/// This lives at the crate root, and not inside `main()`, because
/// `reqwest` with the `rustls-no-provider` feature panics when a client
/// is built with no provider set. Anything that builds an HTTP client —
/// the app, a test, a future CLI subcommand — must be able to satisfy
/// that precondition without knowing whether some entry point already
/// did. `crate::firmware::download::client()` calls this.
pub fn install_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_some() {
        return;
    }
    if let Err(e) = rustls::crypto::aws_lc_rs::default_provider().install_default() {
        // Another thread winning the race is fine; anything else means
        // TLS will fail later with a much less obvious message.
        eprintln!("warning: could not install the aws-lc-rs TLS provider: {e:?}");
    }
}

fn cli_exit_code_for_device(e: &device::idevice_trait::DeviceError) -> ExitCode {
    use device::idevice_trait::DeviceError;
    // The matrix is documented in `docs/specs/cli-reference.md §Exit codes`.
    // The two usbmuxd variants share code 4 (system-service error) because
    // the class is the same — the difference the operator needs is in the
    // message, not the code a script branches on.
    match e {
        DeviceError::DeviceNotFound(_) => ExitCode::from(2),
        DeviceError::NotPaired(_) => ExitCode::from(3),
        DeviceError::PairingRejected
        | DeviceError::PairingTimeout
        | DeviceError::SessionRefused(_)
        | DeviceError::RecoveryMode(_) => ExitCode::from(3),
        DeviceError::UsbmuxdUnavailable(_) | DeviceError::PermissionDenied(_) => ExitCode::from(4),
        // Errors from talking to a device that was found: lockdown, the
        // activation/MobileConfig/AFC/syslog services. These are device
        // failures (3), not internal/unexpected ones (1).
        DeviceError::Lockdown(_)
        | DeviceError::MissingKey(_)
        | DeviceError::Activation(_)
        | DeviceError::Afc(_)
        | DeviceError::Syslog(_) => ExitCode::from(3),
        _ => ExitCode::from(1),
    }
}

fn print_help() {
    println!(
        "{}\n\
         \n\
         USAGE:\n  \
             configuratorlinux                  launch the GUI\n  \
             configuratorlinux <SUBCOMMAND>     one-shot CLI (see below)\n\
         \n\
         SUBCOMMANDS:\n  \
             device <list|info|pair|restart|recovery|syslog|afc|reset>\n  \
             org <list|create|delete|update|set-wifi|clear-wifi|import|export>\n  \
             enroll <init|validate|run|status|activate|re-enroll>\n  \
             profile <build>\n  \
             config <where|capabilities|log>\n\
         \n\
         GLOBAL FLAGS (before the subcommand):\n  \
             --config-dir <path>   override the config directory\n  \
             --json                machine-readable output\n  \
             --no-color            strip ANSI colour codes\n  \
             -v, --verbose         debug logging (RUST_LOG=debug)\n  \
             -h, --help            this help; <subcommand> --help for that verb\n  \
             -V, --version         version + commit hash",
        version_line()
    );
}

#[cfg(test)]
mod tests {
    use super::invocation_label;

    fn args(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn invocation_label_never_logs_flag_values() {
        assert_eq!(
            invocation_label(&args(&["org", "--password", "hunter2", "--json"])),
            "org"
        );
        assert_eq!(invocation_label(&args(&["--password", "hunter2"])), "gui");
    }

    #[test]
    fn invocation_label_only_uses_allowlisted_commands_and_verbs() {
        assert_eq!(
            invocation_label(&args(&["org", "set-wifi", "--password", "hunter2"])),
            "org set-wifi"
        );
        assert_eq!(
            invocation_label(&args(&["config", "log", "--tail", "5"])),
            "config log"
        );
        assert_eq!(invocation_label(&args(&["org", "hunter2"])), "org");
        assert_eq!(invocation_label(&args(&[])), "gui");
    }

    #[test]
    fn only_config_log_skips_the_log_writer() {
        assert!(super::is_read_only_log_command(&args(&[
            "config", "log", "--tail", "5"
        ])));
        assert!(!super::is_read_only_log_command(&args(&[
            "config", "where"
        ])));
        assert!(!super::is_read_only_log_command(&args(&["org", "list"])));
    }
}
