//! `configuratorlinux enroll <verb>` subcommands.
//!
//! Per `docs/specs/cli-reference.md §enroll`. Phase 3 verbs:
//!   * `init`     -- `--org <uuid>` -> generate supervision cert chain
//!   * `validate` -- `--org <uuid>` -> dry-run checks (no device touches)
//!
//! Phase 4 will add `run`, `status`, `activate`, `re-enroll`.

use crate::cli::{json_mode, parse_uuid_flag, resolve_store};
use crate::device::fetch_device_info;
use crate::device::idevice_trait::Idevice;
use crate::device::mobile_config::SERVICE_NAME as MOBILE_CONFIG_SERVICE_NAME;
use crate::device::ProdIdevice;
use crate::enrollment::{self, EnrollmentError, StepStatus};
use crate::keychain::{generate_chain, KeyType, KeychainOpts};
use crate::org::SupervisionChain;
use chrono::Utc;
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// Build the single-threaded runtime the one-shot verbs drive their device
/// work on, or the message to print when it cannot start.
fn current_thread_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime init: {e}"))
}

/// The usage line for one `enroll` verb, or the module usage when the verb is
/// unknown.
fn usage_for(verb: &str) -> String {
    let line = match verb {
        "init" => {
            "enroll init --org <uuid> [--root-validity-years <n>] [--intermediate-validity-years <n>] [--key-type rsa-2048|ecdsa-p256] [--json]"
        }
        "validate" => "enroll validate --org <uuid> [--check-mdm|--no-check-mdm] [--json]",
        "run" => "enroll run --org <uuid> --udid <udid> [--timeout <secs>] [--mdm-only] [--no-verify] [--yes] [--fail-on-mdm-error] [--json]",
        "status" => "enroll status --udid <udid> [--json]",
        "activate" => "enroll activate --udid <udid> [--json]",
        "re-enroll" => "enroll re-enroll --udid <udid> --yes [--json]",
        _ => {
            return "usage: configuratorlinux enroll <init|validate|run|status|activate|re-enroll> [flags]"
                .to_string()
        }
    };
    format!("usage: configuratorlinux {line}")
}

/// The flags one `enroll` verb accepts, per `docs/specs/cli-reference.md
/// §enroll`.
///
/// Checked before the verb runs, so a typo cannot reach the store or the
/// device. `--yes` on `run` skips the confirmation prompt `run_enroll`
/// shows before it touches the device (the same shape the destructive
/// verbs use: no `--yes`, no run).
///
/// `--intermediate-validity-years` caps the single supervision cert's
/// validity (see [`run_init`]); it must stay in the table now that it
/// does something — silently dropping it would rotate the chain at the
/// wrong lifetime.
fn known_flags(verb: &str) -> Option<&'static [&'static str]> {
    Some(match verb {
        "init" => &[
            "--org",
            "--root-validity-years",
            "--intermediate-validity-years",
            "--key-type",
            "--json",
        ],
        "validate" => &["--org", "--check-mdm", "--no-check-mdm", "--json"],
        "run" => &[
            "--org",
            "--udid",
            "--timeout",
            "--mdm-only",
            "--no-verify",
            "--yes",
            "--fail-on-mdm-error",
            "--json",
        ],
        "status" => &["--udid", "--json"],
        "activate" => &["--udid", "--json"],
        "re-enroll" => &["--udid", "--yes", "--json"],
        _ => return None,
    })
}

pub fn run(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let verb = args.first().map(String::as_str).unwrap_or("");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    // `-h` / `--help` prints usage and must not run the verb (there is no
    // clap parser doing this for us).
    if verb == "-h" || verb == "--help" || crate::cli::help_requested(&rest) {
        println!("{}", usage_for(verb));
        return ExitCode::SUCCESS;
    }
    // Unknown flags are rejected before dispatch, which is what stops a typo
    // from having a side effect: `enroll init --org <uuid> --key-typ
    // ecdsa-p256` silently fell back to the rsa-2048 default and rotated the
    // supervision chain with the wrong key type — a destructive, and
    // irreversible, response to a misspelling.
    if let Some(known) = known_flags(verb) {
        let name = format!("enroll {verb}");
        if crate::cli::reject_unknown_flags(&name, &rest, known, &usage_for(verb)) {
            return ExitCode::from(2);
        }
    }
    match verb {
        "init" => run_init(&rest, default_config_dir),
        "validate" => run_validate(&rest, default_config_dir),
        "run" => run_enroll(&rest, default_config_dir),
        "status" => run_status(&rest),
        "activate" => run_activate(&rest),
        "re-enroll" => run_re_enroll(&rest),
        _ => {
            eprintln!(
                "usage: configuratorlinux enroll <init|validate|run|status|activate|re-enroll> [flags]\n  \
                 enroll init --org <uuid>\n  \
                 enroll validate --org <uuid>\n  \
                 enroll run --org <uuid> --udid <udid> [--timeout <secs>]\n  \
                 enroll status --udid <udid>\n  \
                 enroll activate --udid <udid>\n  \
                 enroll re-enroll --udid <udid> --yes"
            );
            ExitCode::from(2)
        }
    }
}

/// Parse an integer flag, rejecting a missing value, non-numeric text, and
/// values below 1.
///
/// The old version silently fell back to `default` for `--timeout abc` and
/// clamped `--timeout 0`, so a script that meant "wait a minute" instead got
/// the 30-second default — or a timeout it never chose. Both flags feed
/// irreversible device work or the lifetime of the supervision identity, so a
/// malformed value is a usage error (exit 2), not something to paper over.
fn parse_int_flag(args: &[String], flag: &str, default: i64) -> Result<i64, String> {
    let Some(raw) = crate::cli::find_value(args, flag)? else {
        return Ok(default);
    };
    let value: i64 = raw
        .parse()
        .map_err(|_| format!("invalid {flag} {raw:?}: expected an integer of at least 1"))?;
    if value < 1 {
        return Err(format!("invalid {flag} {raw:?}: must be at least 1"));
    }
    Ok(value)
}

/// Upper bound for `--root-validity-years`.
///
/// `365 * years` has to stay inside `chrono::Duration`, and
/// `Utc::now() + validity` has to stay inside `time::OffsetDateTime`'s
/// year range (the cert builder's clock). 200 keeps both comfortably in
/// range — still far longer than any supervision identity needs — and
/// turns an absurd value into a usage error instead of a panic deep in
/// chrono during cert generation.
const MAX_VALIDITY_YEARS: i64 = 200;
/// Apple Configurator 2's default: 20 years.
const DEFAULT_VALIDITY_YEARS: i64 = 20;

/// Parse and range-check a validity flag (`--root-validity-years`, and
/// `--intermediate-validity-years` when present).
///
/// Both integer flags with a fixed ceiling are range-checked per flag
/// rather than in [`parse_int_flag`]: a validity that overflows the cert
/// clock is refused here, and [`parse_timeout_secs`] refuses a timeout
/// whose deadline would overflow. `parse_int_flag` only enforces "an
/// integer of at least 1".
///
/// `flag`/`default` are parameters so the intermediate cap shares the
/// exact ceiling and error shape as the root value.
fn parse_validity_flag(args: &[String], flag: &str, default: i64) -> Result<i64, String> {
    let years = parse_int_flag(args, flag, default)?;
    if years > MAX_VALIDITY_YEARS {
        return Err(format!(
            "invalid {flag} {years}: must be at most {MAX_VALIDITY_YEARS}"
        ));
    }
    Ok(years)
}

fn parse_validity_years(args: &[String]) -> Result<i64, String> {
    parse_validity_flag(args, "--root-validity-years", DEFAULT_VALIDITY_YEARS)
}

/// [`parse_validity_years`] for `--intermediate-validity-years`: `None`
/// when the flag is absent (no cap), `Some(years)` when present. Using
/// `find_value` directly (via [`parse_int_flag`]'s absence default)
/// keeps "absent" distinct from "present at the default", which the
/// cap/refusal logic in [`run_init`] depends on.
fn parse_intermediate_validity_years(args: &[String]) -> Result<Option<i64>, String> {
    if !has_value_flag(args, "--intermediate-validity-years") {
        return Ok(None);
    }
    // Present: parse with the same ceiling. (parse_int_flag's default is
    // unreachable — the flag is present — but must be *some* value.)
    Ok(Some(parse_validity_flag(
        args,
        "--intermediate-validity-years",
        DEFAULT_VALIDITY_YEARS,
    )?))
}

/// Upper bound for `--timeout`: one day. The runtime turns the value into a
/// `Duration` and adds it to an `Instant`, so an absurd value overflows the
/// deadline instead of just waiting "forever" — a longer enrollment is a
/// stuck one, not a slow one.
const MAX_TIMEOUT_SECS: i64 = 86_400;

/// Parse and range-check `--timeout`, returning the `u64` the runtime wants.
fn parse_timeout_secs(args: &[String]) -> Result<u64, String> {
    let secs = parse_int_flag(args, "--timeout", 30)?;
    if secs > MAX_TIMEOUT_SECS {
        return Err(format!(
            "invalid --timeout {secs}: must be at most {MAX_TIMEOUT_SECS} seconds (24 h)"
        ));
    }
    // `secs >= 1` and `<= MAX_TIMEOUT_SECS`, so the cast is exact.
    Ok(secs as u64)
}

fn parse_string_flag(args: &[String], flag: &str) -> Result<Option<String>, String> {
    crate::cli::find_value(args, flag)
}

/// True when a value-taking `flag` was passed, in either the
/// `--flag value` or `--flag=value` spelling.
fn has_value_flag(args: &[String], flag: &str) -> bool {
    let prefixed = format!("{flag}=");
    args.iter().any(|a| a == flag || a.starts_with(&prefixed))
}

/// True only for the exact token: a boolean switch must not accept
/// `--flag=false` as if it were the flag itself.
fn has_switch(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

// ────── enroll init ──────

#[derive(Debug, Serialize)]
struct InitResult {
    org_id: String,
    root_path: String,
    intermediate_path: String,
    root_fingerprint_sha256: String,
    intermediate_fingerprint_sha256: String,
    root_not_after: String,
    intermediate_not_after: String,
}

fn run_init(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let id = match parse_uuid_flag(args, "--org") {
        Ok(Some(u)) => u,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll init --org <uuid>");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("init"));
            return ExitCode::from(2);
        }
    };
    // The supervision identity is a single self-signed cert (Apple's
    // format), so there is no separate intermediate to give its own
    // validity: --root-validity-years (default 20) governs it, and
    // --intermediate-validity-years, when given, caps it — the cert is
    // valid for min(root, intermediate) years. A cap above the root
    // value would claim a lifetime the single cert does not have, so
    // it is refused rather than silently widened.
    let root_years = match parse_validity_years(args) {
        Ok(years) => years,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("init"));
            return ExitCode::from(2);
        }
    };
    let intermediate_years = match parse_intermediate_validity_years(args) {
        Ok(years) => years,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("init"));
            return ExitCode::from(2);
        }
    };
    let validity_years = match intermediate_years {
        Some(cap) if cap > root_years => {
            eprintln!(
                "error: --intermediate-validity-years {cap} exceeds \
                 --root-validity-years {root_years}: the supervision identity \
                 is one self-signed cert, so its validity cannot exceed the \
                 root value"
            );
            eprintln!("{}", usage_for("init"));
            return ExitCode::from(2);
        }
        Some(cap) => cap,
        None => root_years,
    };
    // --key-type <rsa-2048|ecdsa-p256>; default rsa-2048.
    let key_type = match parse_string_flag(args, "--key-type") {
        Ok(Some(s)) => match s.parse::<KeyType>() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        },
        Ok(None) => KeyType::Rsa2048,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("init"));
            return ExitCode::from(2);
        }
    };

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    // Not `store.get`: that validates the chain that this call is about to
    // replace, and refuses to load an org whose key is missing or whose
    // fingerprints drifted — the state a re-run exists to repair.
    let org = match store.get_for_chain_rotation(id) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let previous_root_fp = org
        .supervision_chain
        .as_ref()
        .map(|c| c.root_fingerprint_sha256.clone());
    // `save_with_new_chain` takes the org by value; keep what the output
    // below still needs.
    let org_id = org.id;
    let org_name = org.name.clone();
    let opts = KeychainOpts {
        validity: chrono::Duration::days(365 * validity_years),
        org_name: org.name.clone(),
        org_id: org.id,
        key_type,
    };
    // Generate into a private staging directory, then install through
    // `save_with_new_chain`, which parks the previous chain, renames the new
    // one in, and only then rewrites the JSON.
    //
    // The old code did the reverse: `remove_dir_all` on the live chain, then
    // `generate_chain` into the canonical directory, then `store.update` —
    // whose re-load re-hashed the *new* cert files against the *old*
    // fingerprints still recorded in the JSON. Every rotation therefore
    // exited 5 having already destroyed the supervision identity the
    // devices were enrolled under, with no backup.
    let staging = match store.chain_staging_dir(org.id) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: cannot prepare the chain staging directory: {e}");
            return ExitCode::from(5);
        }
    };
    let artifacts = match generate_chain(&staging, opts) {
        Ok(a) => a,
        Err(e) => {
            remove_chain_staging(&staging);
            eprintln!("error: cert generation failed: {e}");
            return ExitCode::from(5);
        }
    };
    let (key_pem, root_pem, intermediate_pem) = match crate::keychain::read_chain_pems(&artifacts) {
        Ok(pems) => pems,
        Err(e) => {
            remove_chain_staging(&staging);
            eprintln!("error: cannot read back the generated chain: {e}");
            return ExitCode::from(5);
        }
    };
    let sup_dir = store.supervision_dir_for(org.id);
    let chain = SupervisionChain {
        root_path: sup_dir.join("root.pem"),
        intermediate_path: sup_dir.join("intermediate.pem"),
        intermediate_key_path: sup_dir.join("intermediate.key"),
        root_fingerprint_sha256: artifacts.root_fingerprint_sha256.clone(),
        intermediate_fingerprint_sha256: artifacts.intermediate_fingerprint_sha256.clone(),
        root_not_after: artifacts.root_not_after,
        intermediate_not_after: artifacts.intermediate_not_after,
    };
    let mut org = org;
    org.supervision_chain = Some(chain.clone());
    if let Err(e) = store.save_with_new_chain(org, &key_pem, &root_pem, &intermediate_pem) {
        // The store rolled the previous chain back; the org JSON still
        // describes it. Nothing the operator had is lost.
        remove_chain_staging(&staging);
        eprintln!("error: failed to save supervision_chain to org JSON: {e}");
        return ExitCode::from(5);
    }
    remove_chain_staging(&staging);

    if json_mode(args) {
        let result = InitResult {
            org_id: org_id.hyphenated().to_string(),
            root_path: chain.root_path.display().to_string(),
            intermediate_path: chain.intermediate_path.display().to_string(),
            root_fingerprint_sha256: chain.root_fingerprint_sha256.clone(),
            intermediate_fingerprint_sha256: chain.intermediate_fingerprint_sha256.clone(),
            root_not_after: chain.root_not_after.to_rfc3339(),
            intermediate_not_after: chain.intermediate_not_after.to_rfc3339(),
        };
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
    } else {
        println!("Generating cert for {}…", org_name);
        println!(
            "  ✓ self-signed cert ({}y, {}) — fingerprint {}",
            validity_years,
            key_type.as_str(),
            short_fp(&chain.root_fingerprint_sha256)
        );
        if let Some(old) = previous_root_fp.as_deref() {
            // Devices enrolled under the old identity must re-enroll; the
            // operator needs to see that this was a rotation, not a no-op.
            println!(
                "  ✓ rotated the supervision chain ({} → {})",
                short_fp(old),
                short_fp(&chain.root_fingerprint_sha256)
            );
        }
        println!("✓ chain ready");
    }
    tracing::info!("enroll init: chain ready for {}", org_id.hyphenated());
    ExitCode::SUCCESS
}

fn short_fp(fp: &str) -> String {
    // Slice by `char`, not byte: the fingerprint comes from the org JSON,
    // and `&fp[..8]` panics when byte 8 lands inside a multi-byte char in
    // a corrupt/hand-edited file. Real fingerprints are ASCII hex, so this
    // is only about never panicking on input we did not produce.
    let head: String = fp.chars().take(8).collect();
    if fp.chars().count() >= 8 {
        format!("{head}…")
    } else {
        head
    }
}

/// Remove a chain staging directory (`supervision/.<uuid>.gen-*`).
///
/// Best-effort: the chain is already installed by this point, so a leftover
/// 0700 directory is untidy, not dangerous — but it holds a key nobody
/// references, so say so rather than deleting it silently.
fn remove_chain_staging(dir: &std::path::Path) {
    if let Err(e) = std::fs::remove_dir_all(dir) {
        eprintln!(
            "warning: could not remove the chain staging directory {}: {e}",
            dir.display()
        );
    }
}

// ────── enroll validate ──────

#[derive(Debug, Serialize)]
struct ValidateCheck {
    name: String,
    passed: bool,
    detail: String,
}

#[derive(Debug, Serialize)]
struct ValidateReport {
    org_id: String,
    all_passed: bool,
    checks: Vec<ValidateCheck>,
}

fn run_validate(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let id = match parse_uuid_flag(args, "--org") {
        Ok(Some(u)) => u,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll validate --org <uuid>");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("validate"));
            return ExitCode::from(2);
        }
    };
    let check_mdm = args.iter().any(|a| a == "--check-mdm");
    let no_check_mdm = args.iter().any(|a| a == "--no-check-mdm");
    if check_mdm && no_check_mdm {
        eprintln!("error: --check-mdm and --no-check-mdm are mutually exclusive");
        eprintln!("{}", usage_for("validate"));
        return ExitCode::from(2);
    }

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let org = match store.get_for_validation(id) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    let mut checks: Vec<ValidateCheck> = Vec::new();
    checks.push(ValidateCheck {
        name: "Org present".into(),
        passed: true,
        detail: org.name.clone(),
    });
    let chain_present = org.supervision_chain.is_some();
    checks.push(ValidateCheck {
        name: "Supervision chain present".into(),
        passed: chain_present,
        detail: if chain_present {
            "yes".into()
        } else {
            "no — run `enroll init`".into()
        },
    });
    if let Some(chain) = &org.supervision_chain {
        let root_exists = chain.root_path.exists();
        checks.push(ValidateCheck {
            name: "Root cert on disk".into(),
            passed: root_exists,
            detail: chain.root_path.display().to_string(),
        });
        if root_exists {
            let fp_match = match pem::parse(std::fs::read(&chain.root_path).unwrap_or_default()) {
                Ok(p) => {
                    // Same value-comparison as `Org::load`: an imported org
                    // may spell the fingerprint uppercase or colon-separated.
                    crate::org::normalize_fingerprint(&crate::org::fingerprint_sha256(p.contents()))
                        == crate::org::normalize_fingerprint(&chain.root_fingerprint_sha256)
                }
                Err(_) => false,
            };
            checks.push(ValidateCheck {
                name: "Root cert fingerprint matches".into(),
                passed: fp_match,
                detail: if fp_match {
                    short_fp(&chain.root_fingerprint_sha256)
                } else {
                    "mismatch".into()
                },
            });
        }
        let int_exists = chain.intermediate_path.exists();
        checks.push(ValidateCheck {
            name: "Intermediate cert on disk".into(),
            passed: int_exists,
            detail: chain.intermediate_path.display().to_string(),
        });
        if int_exists {
            let fp_match =
                match pem::parse(std::fs::read(&chain.intermediate_path).unwrap_or_default()) {
                    Ok(p) => {
                        crate::org::normalize_fingerprint(&crate::org::fingerprint_sha256(
                            p.contents(),
                        )) == crate::org::normalize_fingerprint(
                            &chain.intermediate_fingerprint_sha256,
                        )
                    }
                    Err(_) => false,
                };
            checks.push(ValidateCheck {
                name: "Intermediate cert fingerprint matches".into(),
                passed: fp_match,
                detail: if fp_match {
                    short_fp(&chain.intermediate_fingerprint_sha256)
                } else {
                    "mismatch".into()
                },
            });
            let now = Utc::now();
            let days = (chain.intermediate_not_after - now).num_days();
            let valid_until = chain.intermediate_not_after.format("%Y-%m-%d").to_string();
            checks.push(ValidateCheck {
                name: "Intermediate cert validity".into(),
                passed: chain.intermediate_not_after > now,
                detail: format!("valid until {valid_until} ({days} days)"),
            });
        }
    }

    let mdm_reachable = if check_mdm && !no_check_mdm {
        probe_https(&org.mdm_url)
    } else {
        None
    };
    checks.push(ValidateCheck {
        name: "MDM URL".into(),
        passed: mdm_reachable.unwrap_or(true),
        detail: match (mdm_reachable, no_check_mdm) {
            (Some(true), _) => format!("{} — reachable", org.mdm_url),
            (Some(false), _) => format!("{} — unreachable", org.mdm_url),
            (None, true) => format!("{} — skipped (--no-check-mdm)", org.mdm_url),
            (None, false) => format!("{} — not probed (pass --check-mdm to test)", org.mdm_url),
        },
    });

    let all_passed = checks.iter().all(|c| c.passed);

    if json_mode(args) {
        let report = ValidateReport {
            org_id: org.id.hyphenated().to_string(),
            all_passed,
            checks,
        };
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        for c in &checks {
            let mark = if c.passed { "✓" } else { "✗" };
            println!("{mark} {} ({})", c.name, c.detail);
        }
    }

    if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(5)
    }
}

/// Probe the MDM host's TCP endpoint.
///
/// `None` means "not probed": the URL has no host (or the caller did not ask
/// for the probe). Any failure to reach *every* resolved address is
/// `Some(false)` — swallowing a refused connection made `--check-mdm` pass
/// against a dead host. Resolution goes through `ToSocketAddrs`, so a
/// hostname (the normal MDM URL) is handled, not only a literal `host:port`.
fn probe_https(u: &url::Url) -> Option<bool> {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let host = u.host_str()?;
    let port = u.port_or_known_default()?;
    let addrs = match (host, port).to_socket_addrs() {
        Ok(addrs) => addrs,
        // Name resolution failed: the endpoint is unreachable, which is a
        // failed probe rather than "not probed".
        Err(_) => return Some(false),
    };
    for addr in addrs {
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            use std::io::{Read, Write};
            let _ = stream.write_all(b"GET / HTTP/1.0\r\n\r\n");
            let mut buf = [0u8; 1];
            let _ = stream.read(&mut buf);
            return Some(true);
        }
    }
    Some(false)
}

/// Parse `--udid <value>` from a flag list.
fn parse_udid_flag(args: &[String]) -> Result<Option<String>, String> {
    crate::cli::find_value(args, "--udid")
}

// ────── enroll run ──────

#[derive(Debug, Serialize)]
struct EnrollRunReport {
    org_id: String,
    udid: String,
    pair: String,
    push: String,
    wifi: String,
    verify: String,
    mdm_enroll: String,
    /// True when `--mdm-only` skipped the cert/profile push.
    mdm_only: bool,
    /// True when `--no-verify` skipped the supervision poll.
    no_verify: bool,
    elapsed_seconds: f64,
    errors: Vec<String>,
}

impl From<&enrollment::EnrollmentResult> for EnrollRunReport {
    fn from(r: &enrollment::EnrollmentResult) -> Self {
        Self {
            org_id: r.org_id.clone(),
            udid: r.udid.clone(),
            pair: step_str(r.pair).to_string(),
            push: step_str(r.push).to_string(),
            wifi: step_str(r.wifi).to_string(),
            verify: step_str(r.verify).to_string(),
            mdm_enroll: step_str(r.mdm_enroll).to_string(),
            mdm_only: r.mdm_only,
            no_verify: r.no_verify,
            elapsed_seconds: r.elapsed_seconds,
            errors: r.errors.clone(),
        }
    }
}

fn step_str(s: StepStatus) -> &'static str {
    match s {
        StepStatus::Ok => "ok",
        StepStatus::Failed => "failed",
        StepStatus::Warning => "warning",
        StepStatus::Skipped => "skipped",
    }
}

fn pair_step_text(status: StepStatus) -> String {
    match status {
        StepStatus::Ok => "✓ already paired".to_string(),
        StepStatus::Warning => "⚠ pairing needs attention".to_string(),
        StepStatus::Failed => "✗ pairing failed".to_string(),
        StepStatus::Skipped => "— pairing skipped".to_string(),
    }
}

fn push_step_text(status: StepStatus) -> String {
    match status {
        StepStatus::Ok => "✓ push".to_string(),
        StepStatus::Warning => "⚠ push needs attention".to_string(),
        StepStatus::Failed => "✗ push failed".to_string(),
        StepStatus::Skipped => "— push skipped".to_string(),
    }
}

fn mdm_step_text(status: StepStatus) -> String {
    match status {
        StepStatus::Ok => "✓ MDM URL/profile ready".to_string(),
        StepStatus::Warning => "⚠ vendor profile staged for Setup Assistant".to_string(),
        StepStatus::Failed => "✗ MDM profile install/stage failed".to_string(),
        StepStatus::Skipped => "— MDM enrollment skipped".to_string(),
    }
}

/// The `--fail-on-mdm-error` policy: a staged (`Warning`) or failed MDM step
/// becomes exit 4 instead of a successful run with a warning row.
///
/// The step stays out of [`enrollment::EnrollmentResult::is_success`] on
/// purpose — supervision succeeded and the profile may still install at Setup
/// Assistant — so the strict reading is opt-in for scripts.
fn fail_on_mdm_exit(fail_on_mdm_error: bool, status: StepStatus) -> Option<ExitCode> {
    if fail_on_mdm_error && matches!(status, StepStatus::Warning | StepStatus::Failed) {
        Some(ExitCode::from(4))
    } else {
        None
    }
}

fn run_enroll(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let org_id = match parse_uuid_flag(args, "--org") {
        Ok(Some(u)) => u,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll run --org <uuid> --udid <udid>");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("run"));
            return ExitCode::from(2);
        }
    };
    let udid = match parse_udid_flag(args) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll run --org <uuid> --udid <udid>");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("run"));
            return ExitCode::from(2);
        }
    };
    if let Some(bad) = args.iter().find(|a| {
        ["--mdm-only=", "--no-verify=", "--yes="]
            .iter()
            .any(|p| a.starts_with(p))
    }) {
        eprintln!("error: {bad:?} is a boolean flag and takes no value");
        eprintln!("{}", usage_for("run"));
        return ExitCode::from(2);
    }
    let timeout_secs: u64 = match parse_timeout_secs(args) {
        Ok(secs) => secs,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("run"));
            return ExitCode::from(2);
        }
    };
    // `--mdm-only` / `--no-verify` narrow the run (see
    // `enrollment::EnrollmentOpts`); the combination is refused because
    // installing profiles on a device whose supervision was never
    // confirmed is the failure both flags exist to avoid.
    let mdm_only = has_switch(args, "--mdm-only");
    let no_verify = has_switch(args, "--no-verify");
    if mdm_only && no_verify {
        eprintln!(
            "error: --mdm-only and --no-verify cannot be combined: skipping the \
             supervision push and its verification would install profiles on a device \
             whose supervision state was never confirmed"
        );
        eprintln!("{}", usage_for("run"));
        return ExitCode::from(2);
    }
    if !has_switch(args, "--yes") {
        // Confirmation prompt: `enroll run` supervises a real device and
        // pushes profiles onto it, so it asks first unless `--yes` was
        // given (the same shape as `device restart|recovery|reset` and
        // `enroll re-enroll`). The org is resolved only for the prompt
        // text; an unknown org falls through to the run itself, which
        // reports OrgNotFound (exit 2) — the prompt must not mask it.
        // EOF on stdin (piped input exhausted, `</dev/null`) is a
        // refusal, not consent: scripts that want an unattended run
        // pass `--yes`.
        let org_label = match resolve_store(args, default_config_dir.clone()) {
            Ok(s) => match s.get(org_id) {
                Ok(org) => org.name.clone(),
                Err(_) => org_id.hyphenated().to_string(),
            },
            Err(_) => org_id.hyphenated().to_string(),
        };
        eprintln!(
            "enroll run: supervise device {udid} under org \"{org_label}\" \
             (push supervision cert, install Wi-Fi/MDM profiles)?"
        );
        eprint!("Proceed? [y/N] ");
        use std::io::Write as _;
        let _ = std::io::stderr().flush();
        let mut answer = String::new();
        match std::io::stdin().read_line(&mut answer) {
            Ok(0) | Err(_) => {
                eprintln!("aborted: no confirmation (refusing to enroll without --yes)");
                return ExitCode::from(2);
            }
            Ok(_) => {
                let a = answer.trim().to_ascii_lowercase();
                if a != "y" && a != "yes" {
                    eprintln!("aborted: not confirmed (use --yes to skip this prompt)");
                    return ExitCode::from(2);
                }
            }
        }
    }
    let fail_on_mdm_error = args.iter().any(|a| a == "--fail-on-mdm-error");

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };

    // Use ProdIdevice; Phase 4's deploy path runs against a real
    // paired device. MockIdevice is reserved for unit tests.
    let dev = ProdIdevice::new();
    let rt = match current_thread_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    tracing::info!("enroll run: org {} device {}", org_id.hyphenated(), udid);
    let result = rt.block_on(enrollment::run_with_opts(
        &dev,
        &store,
        &udid,
        org_id,
        Duration::from_secs(timeout_secs),
        enrollment::EnrollmentOpts {
            mdm_only,
            no_verify,
        },
        &enrollment::RunHooks::default(),
    ));
    match result {
        Ok(r) => {
            tracing::info!("enroll run: {udid} finished (success={})", r.is_success());
            if json_mode(args) {
                let report: EnrollRunReport = (&r).into();
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!("[1/5] Pair                  {}", pair_step_text(r.pair));
                println!("[2/5] Push cert + supervision {}", push_step_text(r.push));
                let wifi_mark = match r.wifi {
                    StepStatus::Ok => "✓ managed Wi-Fi installed".to_string(),
                    StepStatus::Skipped => "— not configured".to_string(),
                    StepStatus::Warning => "⚠ check Wi-Fi profile".to_string(),
                    StepStatus::Failed => "✗ managed Wi-Fi install failed".to_string(),
                };
                println!("[3/5] Wi-Fi                 {wifi_mark}");
                let verify_mark = if matches!(r.verify, StepStatus::Ok) {
                    format!("✓ IsSupervised=true after {:.1}s", r.elapsed_seconds)
                } else if r.no_verify {
                    "— skipped (--no-verify)".to_string()
                } else {
                    "✗ IsSupervised did not flip within timeout".to_string()
                };
                println!("[4/5] Verify supervised     {verify_mark}");
                println!(
                    "[5/5] MDM enroll            {}",
                    mdm_step_text(r.mdm_enroll)
                );
                if r.mdm_only {
                    println!("note: --mdm-only — the cert/profile push was skipped");
                }
                if r.is_success() {
                    println!("✓ enrollment complete");
                } else if !r.errors.is_empty() {
                    println!("⚠ enrollment completed with issues:");
                    for e in &r.errors {
                        println!("  - {e}");
                    }
                } else {
                    println!("✗ enrollment failed");
                }
            }
            if r.is_success() {
                match fail_on_mdm_exit(fail_on_mdm_error, r.mdm_enroll) {
                    Some(code) => {
                        eprintln!(
                            "error: MDM enrollment did not complete ({}); \
                             --fail-on-mdm-error makes that an exit 4",
                            mdm_step_text(r.mdm_enroll)
                        );
                        code
                    }
                    None => ExitCode::SUCCESS,
                }
            } else {
                ExitCode::from(5)
            }
        }
        Err(EnrollmentError::OrgNotFound(id)) => {
            eprintln!("error: org {id} not found");
            ExitCode::from(2)
        }
        // A broken chain or corrupt org file is a state/certificate error.
        Err(e @ EnrollmentError::OrgState(_)) => {
            eprintln!("error: {e}");
            ExitCode::from(5)
        }
        Err(EnrollmentError::ChainNotGenerated) => {
            eprintln!("error: org has no supervision chain; run `enroll init --org <uuid>` first");
            ExitCode::from(5)
        }
        // A cert that exists but has expired is the same class as a missing
        // chain (exit-code table: 5 = certificate/profile error).
        Err(e @ EnrollmentError::ChainExpired(_)) => {
            eprintln!("error: {e}");
            ExitCode::from(5)
        }
        // The device answered, but rejected or failed the MobileConfig
        // exchange: a device error, not an internal one.
        Err(EnrollmentError::Device(e)) => {
            eprintln!("error: {e}");
            ExitCode::from(3)
        }
        Err(EnrollmentError::MobileConfig(e)) => {
            eprintln!("error: {e}");
            ExitCode::from(3)
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(1)
        }
    }
}

// ────── enroll status ──────

#[derive(Debug, Serialize)]
struct EnrollStatusReport {
    udid: String,
    device_name: Option<String>,
    product_type: Option<String>,
    product_version: Option<String>,
    is_supervised: Option<bool>,
    organization_name: Option<String>,
    organization_magic: Option<String>,
    activation_state: Option<String>,
    mdm_enrolled: String,
}

fn cloud_supervision_state(
    cloud: Option<&plist::Dictionary>,
) -> (Option<bool>, Option<String>, Option<String>) {
    match cloud {
        Some(cloud) => (
            cloud.get("IsSupervised").and_then(plist::Value::as_boolean),
            cloud
                .get("OrganizationName")
                .and_then(plist::Value::as_string)
                .map(str::to_string),
            cloud
                .get("OrganizationMagic")
                .and_then(plist::Value::as_string)
                .map(str::to_string),
        ),
        None => (None, None, None),
    }
}

fn run_status(args: &[String]) -> ExitCode {
    let udid = match parse_udid_flag(args) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll status --udid <udid>");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("status"));
            return ExitCode::from(2);
        }
    };
    let dev = ProdIdevice::new();
    let rt = match current_thread_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let info_res: Result<
        (crate::device::DeviceInfo, Option<plist::Dictionary>),
        crate::device::idevice_trait::DeviceError,
    > = rt.block_on(async {
        let lk = dev.lockdown(&udid)?;
        let info = fetch_device_info(&lk).await?;
        // Modern iOS may omit the lockdown supervision keys while the
        // applied cloud configuration reports them. Status uses the same
        // source as enrollment verification, falling back to lockdown if
        // MCInstall is unavailable.
        let cloud = match lk.start_service(MOBILE_CONFIG_SERVICE_NAME).await {
            Ok(svc) => svc.get_cloud_configuration().await.ok().flatten(),
            Err(_) => None,
        };
        Ok((info, cloud))
    });
    match info_res {
        Ok((info, cloud)) => {
            let (cloud_supervised, cloud_name, cloud_magic) =
                cloud_supervision_state(cloud.as_ref());
            let is_supervised = cloud_supervised.or(info.is_supervised);
            let organization_name = cloud_name.or_else(|| info.organization_name.clone());
            let organization_magic = cloud_magic.or_else(|| info.organization_magic.clone());
            let report = EnrollStatusReport {
                udid: info.udid.clone(),
                device_name: info.device_name.clone(),
                product_type: info.product_type.clone(),
                product_version: info.product_version.clone(),
                is_supervised,
                organization_name: organization_name.clone(),
                organization_magic: organization_magic.clone(),
                activation_state: info.activation_state.clone(),
                mdm_enrolled: "unknown (not probed)".into(),
            };
            if json_mode(args) {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "Device           {} ({}, {})",
                    info.device_name.as_deref().unwrap_or("?"),
                    info.product_type.as_deref().unwrap_or("?"),
                    info.product_version.as_deref().unwrap_or("?")
                );
                println!(
                    "ActivationState  {}",
                    info.activation_state.as_deref().unwrap_or("?")
                );
                println!(
                    "IsSupervised     {}",
                    is_supervised
                        .map(|b| b.to_string())
                        .unwrap_or_else(|| "?".into())
                );
                let org = match (organization_name.as_deref(), organization_magic.as_deref()) {
                    (Some(n), Some(m)) => format!("{n} ({m})"),
                    (None, None) => "—".to_string(),
                    (Some(n), None) => n.to_string(),
                    (None, Some(m)) => m.to_string(),
                };
                println!("Organization     {org}");
                println!("MDM enrolled     {}", report.mdm_enrolled);
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(3)
        }
    }
}

// ────── enroll activate ──────

fn run_activate(args: &[String]) -> ExitCode {
    let udid = match parse_udid_flag(args) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll activate --udid <udid>");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("activate"));
            return ExitCode::from(2);
        }
    };
    let dev = ProdIdevice::new();
    let rt = match current_thread_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let res = rt.block_on(async {
        let lk = dev.lockdown(&udid)?;
        lk.ensure_activated().await
    });
    match res {
        Ok(true) => {
            if json_mode(args) {
                println!(
                    "{}",
                    serde_json::json!({
                        "udid": udid,
                        "activation": "activated",
                    })
                );
            } else {
                println!("✓ activation complete");
            }
            ExitCode::SUCCESS
        }
        Ok(false) => {
            eprintln!("error: device already activated");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(3)
        }
    }
}

// ────── enroll re-enroll ──────

fn run_re_enroll(args: &[String]) -> ExitCode {
    let udid = match parse_udid_flag(args) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("usage: configuratorlinux enroll re-enroll --udid <udid> --yes");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("re-enroll"));
            return ExitCode::from(2);
        }
    };
    let yes = args.iter().any(|a| a == "--yes");
    // Unconditional: `--json` changes the output format, not the safety
    // policy. The guard used to be `!yes && !json_mode`, so
    // `enroll re-enroll --json` sent EraseDevice with no confirmation at all.
    if !yes {
        eprintln!(
            "refusing to re-enroll {udid} without --yes: this asks the device to ERASE all \
             content and settings (MobileConfigService EraseDevice), which is a factory reset."
        );
        return ExitCode::from(2);
    }
    let dev = ProdIdevice::new();
    let rt = match current_thread_runtime() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };
    let res = rt.block_on(async {
        let lk = dev.lockdown(&udid)?;
        let svc = lk.start_service(MOBILE_CONFIG_SERVICE_NAME).await?;
        svc.erase_device(true, true).await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    });
    match res {
        Ok(()) => {
            if json_mode(args) {
                println!(
                    "{}",
                    serde_json::json!({
                        "udid": udid,
                        "erase": "ok",
                    })
                );
            } else {
                println!("Requesting EraseDevice on {udid} (all content and settings)…");
                println!("✓ erase requested; the device will reboot to Setup Assistant");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(3)
        }
    }
}

// We avoid pulling in `anyhow::Error` here. The `?`-style error
// chain just uses a `Box<dyn std::error::Error + Send + Sync>` so
// the CLI code stays self-contained.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_on_mdm_error_only_changes_a_staged_or_failed_step() {
        assert!(fail_on_mdm_exit(false, StepStatus::Warning).is_none());
        assert!(fail_on_mdm_exit(false, StepStatus::Failed).is_none());
        assert_eq!(
            fail_on_mdm_exit(true, StepStatus::Warning),
            Some(ExitCode::from(4))
        );
        assert_eq!(
            fail_on_mdm_exit(true, StepStatus::Failed),
            Some(ExitCode::from(4))
        );
        // A successful or deliberately skipped MDM step is not an error.
        assert!(fail_on_mdm_exit(true, StepStatus::Ok).is_none());
        assert!(fail_on_mdm_exit(true, StepStatus::Skipped).is_none());
    }
    use crate::keychain::{generate_chain, KeychainOpts};
    use crate::org::OrgPatch;
    use crate::org_store::OrgStore;
    use tempfile::TempDir;
    use uuid::Uuid;

    fn seed_with_chain(tmp: &TempDir) -> (OrgStore, Uuid) {
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let sup = store.supervision_dir_for(org.id);
        let artifacts = generate_chain(
            &sup,
            KeychainOpts {
                org_name: "Acme".into(),
                org_id: org.id,
                ..Default::default()
            },
        )
        .unwrap();
        store
            .update(
                org.id,
                OrgPatch {
                    supervision_chain: Some(Some(SupervisionChain::from(artifacts))),
                    ..Default::default()
                },
            )
            .unwrap();
        (store, org.id)
    }

    #[tokio::test]
    async fn enroll_init_populates_chain_in_org_json() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();

        let opts = KeychainOpts {
            org_name: "Acme".into(),
            org_id: org.id,
            ..Default::default()
        };
        let sup_dir = store.supervision_dir_for(org.id);
        let artifacts = generate_chain(&sup_dir, opts).unwrap();
        let chain = SupervisionChain::from(artifacts.clone());
        store
            .update(
                org.id,
                OrgPatch {
                    supervision_chain: Some(Some(chain.clone())),
                    ..Default::default()
                },
            )
            .unwrap();

        let reread = store.get(org.id).unwrap();
        let chain = reread.supervision_chain.expect("chain populated");
        assert!(chain.root_path.exists());
        assert!(chain.intermediate_path.exists());
        assert_eq!(chain.intermediate_fingerprint_sha256.len(), 64);
        assert_eq!(chain.root_fingerprint_sha256.len(), 64);
    }

    #[tokio::test]
    async fn enroll_validate_passes_when_chain_present() {
        let tmp = tempfile::tempdir().unwrap();
        let (_store, id) = seed_with_chain(&tmp);
        let store = OrgStore::new(tmp.path());
        let org = store.get(id).unwrap();
        assert!(org.supervision_chain.is_some());
    }

    #[test]
    fn enroll_validate_reports_a_missing_root_cert_as_a_failed_check() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, id) = seed_with_chain(&tmp);
        std::fs::remove_file(store.supervision_dir_for(id).join("root.pem")).unwrap();
        let args = vec!["--org".to_string(), id.to_string()];
        assert_eq!(
            run_validate(&args, Some(tmp.path().to_path_buf())),
            ExitCode::from(5),
            "a missing cert file is a failed check (exit 5), not a load error (exit 2)"
        );
    }

    /// `Org::load` compares fingerprints by value, but `enroll validate` used
    /// raw string equality — so an org imported with uppercase or
    /// colon-separated fingerprints loaded fine and then failed validation
    /// despite an intact cert on disk.
    #[test]
    fn enroll_validate_accepts_a_punctuated_fingerprint() {
        fn punctuated(fingerprint: &str) -> String {
            fingerprint
                .as_bytes()
                .chunks(2)
                .map(|pair| String::from_utf8_lossy(pair).to_uppercase())
                .collect::<Vec<_>>()
                .join(":")
        }

        let tmp = tempfile::tempdir().unwrap();
        let (store, id) = seed_with_chain(&tmp);
        let mut org = store.get(id).unwrap();
        {
            let chain = org.supervision_chain.as_mut().expect("seeded chain");
            chain.root_fingerprint_sha256 = punctuated(&chain.root_fingerprint_sha256);
            chain.intermediate_fingerprint_sha256 =
                punctuated(&chain.intermediate_fingerprint_sha256);
        }
        org.save(&store.orgs_dir().join(format!("{}.json", org.id)))
            .unwrap();
        // `Org::load` (and therefore the store) already normalizes; this pins
        // the two paths to the same comparison.
        assert!(store.get(id).is_ok());

        let args = vec!["--org".to_string(), id.to_string()];
        assert_eq!(
            run_validate(&args, Some(tmp.path().to_path_buf())),
            ExitCode::SUCCESS,
            "an uppercase, colon-separated fingerprint must still match the cert"
        );
    }

    /// A cert with under 24h left is still valid: `num_days()` truncates to 0
    /// and used to reject it while the certificate is still in force.
    #[test]
    fn enroll_validate_accepts_a_chain_expiring_in_twelve_hours() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, id) = seed_with_chain(&tmp);
        let mut org = store.get(id).unwrap();
        org.supervision_chain
            .as_mut()
            .unwrap()
            .intermediate_not_after = Utc::now() + chrono::Duration::hours(12);
        org.save(&store.orgs_dir().join(format!("{}.json", org.id)))
            .unwrap();
        let args = vec!["--org".to_string(), id.to_string()];
        assert_eq!(
            run_validate(&args, Some(tmp.path().to_path_buf())),
            ExitCode::SUCCESS,
            "a cert expiring in 12h is still valid"
        );
    }

    #[test]
    fn parse_uuid_flag_picks_value() {
        let args = vec![
            "--org".to_string(),
            "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f".into(),
        ];
        let u = parse_uuid_flag(&args, "--org").unwrap().unwrap();
        assert_eq!(
            u.hyphenated().to_string(),
            "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f"
        );
    }

    #[test]
    fn parse_uuid_flag_equals_form() {
        let args = vec!["--org=7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f".into()];
        let u = parse_uuid_flag(&args, "--org").unwrap().unwrap();
        assert_eq!(
            u.hyphenated().to_string(),
            "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f"
        );
    }

    #[test]
    fn parse_uuid_flag_missing_returns_none() {
        let args = vec!["--other".into()];
        assert!(parse_uuid_flag(&args, "--org").unwrap().is_none());
    }

    /// A value flag at the end of the line, or followed by another flag, used
    /// to read as "flag absent" (or swallow the next flag). It is a usage
    /// error now, naming the flag.
    #[test]
    fn a_dangling_value_flag_is_an_error() {
        let args = vec!["--key-type".to_string()];
        let err = parse_string_flag(&args, "--key-type").unwrap_err();
        assert!(err.contains("--key-type"), "got: {err}");

        let args = vec!["--org".to_string(), "--json".to_string()];
        let err = parse_uuid_flag(&args, "--org").unwrap_err();
        assert!(err.contains("--org"), "got: {err}");

        let args = vec!["--udid".to_string(), "--yes".to_string()];
        let err = parse_udid_flag(&args).unwrap_err();
        assert!(err.contains("--udid"), "got: {err}");
    }

    /// The old probe returned `None` (reported as "not probed", a pass) for a
    /// hostname, because `"mdm.example.com:443".parse::<SocketAddr>()` always
    /// failed. A closed local port must be a *failed* probe.
    #[test]
    fn an_unreachable_mdm_endpoint_is_a_failed_probe() {
        let url = url::Url::parse("http://127.0.0.1:1/mdm").unwrap();
        assert_eq!(probe_https(&url), Some(false));
        // No host at all is the only "not probed" case.
        let url = url::Url::parse("file:///tmp/x").unwrap();
        assert_eq!(probe_https(&url), None);
    }

    #[test]
    fn parse_int_flag_uses_default() {
        let args = vec![];
        assert_eq!(
            parse_int_flag(&args, "--root-validity-years", 10).unwrap(),
            10
        );
        let args = vec!["--root-validity-years".into(), "5".into()];
        assert_eq!(
            parse_int_flag(&args, "--root-validity-years", 10).unwrap(),
            5
        );
    }

    /// A malformed or below-one value used to fall back to the default (or be
    /// clamped), so `--timeout abc` silently waited 30 s and `--timeout 0`
    /// became 1. Both must now be usage errors naming the flag and value.
    #[test]
    fn parse_int_flag_rejects_malformed_and_below_one() {
        let args = vec!["--timeout".to_string(), "abc".to_string()];
        let err = parse_int_flag(&args, "--timeout", 30).unwrap_err();
        assert!(
            err.contains("--timeout") && err.contains("abc"),
            "the error must name the flag and value, got: {err}"
        );

        let args = vec!["--timeout".to_string(), "0".to_string()];
        assert!(
            parse_int_flag(&args, "--timeout", 30).is_err(),
            "--timeout 0 must not be clamped to 1"
        );

        // A missing value is not "use the default" either.
        let args = vec!["--timeout".to_string()];
        assert!(parse_int_flag(&args, "--timeout", 30).is_err());

        // The `--flag=value` spelling goes through the same validation.
        let args = vec!["--root-validity-years=nope".to_string()];
        assert!(parse_int_flag(&args, "--root-validity-years", 20).is_err());
    }

    #[test]
    fn pair_step_text_reflects_the_step_status() {
        assert_eq!(pair_step_text(StepStatus::Ok), "✓ already paired");
        assert!(pair_step_text(StepStatus::Warning).starts_with('⚠'));
        assert!(pair_step_text(StepStatus::Failed).starts_with('✗'));
        assert!(pair_step_text(StepStatus::Skipped).starts_with('—'));
    }

    #[test]
    fn cloud_supervision_state_fills_the_keys_lockdown_omits() {
        let cloud = plist::Dictionary::from_iter([
            (String::from("IsSupervised"), plist::Value::Boolean(true)),
            (
                String::from("OrganizationName"),
                plist::Value::String("Acme Corporation".into()),
            ),
            (
                String::from("OrganizationMagic"),
                plist::Value::String("org-uuid".into()),
            ),
        ]);
        assert_eq!(
            cloud_supervision_state(Some(&cloud)),
            (
                Some(true),
                Some("Acme Corporation".to_string()),
                Some("org-uuid".to_string()),
            )
        );
        assert_eq!(cloud_supervision_state(None), (None, None, None));
    }

    #[test]
    fn mdm_step_text_distinguishes_a_staged_profile_from_a_failure() {
        assert!(mdm_step_text(StepStatus::Ok).starts_with('✓'));
        assert!(mdm_step_text(StepStatus::Warning).contains("staged"));
        assert!(mdm_step_text(StepStatus::Failed).starts_with('✗'));
    }

    #[test]
    fn short_fp_truncates() {
        assert_eq!(short_fp("abcdef1234567890"), "abcdef12…");
        assert_eq!(short_fp("short"), "short");
        // A corrupt/hand-edited fingerprint must not panic: byte 8 of this
        // string is inside the 5th two-byte char.
        assert_eq!(short_fp("ééééééééé"), "éééééééé…");
    }

    /// `--root-validity-years` feeds `365 × years` into chrono and then
    /// into the cert clock. Above a sane bound that overflowed and
    /// panicked; it must be a usage error instead.
    #[test]
    fn parse_validity_years_refuses_an_out_of_range_value() {
        let args = vec![
            "--root-validity-years".to_string(),
            MAX_VALIDITY_YEARS.to_string(),
        ];
        assert_eq!(parse_validity_years(&args).unwrap(), MAX_VALIDITY_YEARS);

        for raw in [
            (MAX_VALIDITY_YEARS + 1).to_string(),
            i64::MAX.to_string(),
            "9223372036854775807".to_string(),
        ] {
            let args = vec!["--root-validity-years".to_string(), raw.clone()];
            let err = parse_validity_years(&args)
                .expect_err("a validity that overflows the cert clock must be refused");
            assert!(
                err.contains("--root-validity-years") && err.contains(&raw),
                "the error must name the flag and value, got: {err}"
            );
        }

        assert_eq!(parse_validity_years(&[]).unwrap(), DEFAULT_VALIDITY_YEARS);
    }

    /// `--timeout` becomes an `Instant` deadline; i64::MAX seconds would
    /// overflow it. One day is the cap.
    #[test]
    fn parse_timeout_refuses_an_out_of_range_value() {
        let args = vec!["--timeout".to_string(), MAX_TIMEOUT_SECS.to_string()];
        assert_eq!(parse_timeout_secs(&args).unwrap(), MAX_TIMEOUT_SECS as u64);

        for raw in [(MAX_TIMEOUT_SECS + 1).to_string(), i64::MAX.to_string()] {
            let args = vec!["--timeout".to_string(), raw.clone()];
            let err =
                parse_timeout_secs(&args).expect_err("an overflowing timeout must be refused");
            assert!(
                err.contains("--timeout") && err.contains(&raw),
                "the error must name the flag and value, got: {err}"
            );
        }

        let args = vec!["--timeout".to_string(), "30".to_string()];
        assert_eq!(parse_timeout_secs(&args).unwrap(), 30);
    }

    fn init_args(dir: &std::path::Path, id: Uuid) -> Vec<String> {
        vec![
            "--org".into(),
            id.to_string(),
            // ECDSA keeps the test fast; the rotation path is the same for RSA.
            "--key-type".into(),
            "ecdsa-p256".into(),
            "--config-dir".into(),
            dir.display().to_string(),
        ]
    }

    /// Regression for the audit's P0: `enroll init` removed the live chain
    /// (`remove_dir_all`), generated new certs, then patched the JSON through
    /// `store.update`, whose re-load compared the *new* files on disk to the
    /// *old* fingerprints still in the JSON. Every second init therefore
    /// exited 5 — after destroying the supervision identity the devices were
    /// enrolled under, with no backup and an org that no longer loaded.
    #[test]
    fn a_second_init_rotates_the_chain_and_leaves_a_loadable_org() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Rotate",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        let args = init_args(tmp.path(), org.id);

        assert_eq!(run_init(&args, None), ExitCode::SUCCESS, "first init");
        let first = store
            .get(org.id)
            .expect("the org must load after init")
            .supervision_chain
            .expect("chain recorded");

        assert_eq!(
            run_init(&args, None),
            ExitCode::SUCCESS,
            "rotating an existing chain must not fail"
        );
        let second = store
            .get(org.id)
            .expect("the org must load after a rotation")
            .supervision_chain
            .expect("chain recorded");
        assert_ne!(
            first.root_fingerprint_sha256, second.root_fingerprint_sha256,
            "a rotation must produce a new identity"
        );
        let on_disk = crate::org::fingerprint_sha256(
            pem::parse(std::fs::read(&second.root_path).unwrap())
                .unwrap()
                .contents(),
        );
        assert_eq!(
            second.root_fingerprint_sha256, on_disk,
            "the JSON must describe the cert files that are actually on disk"
        );
        let leftovers: Vec<String> = std::fs::read_dir(store.supervision_dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(
            leftovers.is_empty(),
            "staging/backup directories left behind: {leftovers:?}"
        );
    }

    /// The state the old bug left behind — and the state any operator reaches
    /// by deleting a key — must be repairable by re-running `init`. `store.get`
    /// refuses to load it (that is the point of the fingerprint check), so init
    /// must read the org without validating the chain it is about to replace.
    #[test]
    fn init_repairs_an_org_whose_chain_no_longer_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let store = OrgStore::new(tmp.path());
        let org = store
            .create(
                "Repair",
                &url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            )
            .unwrap();
        let args = init_args(tmp.path(), org.id);
        assert_eq!(run_init(&args, None), ExitCode::SUCCESS, "first init");

        std::fs::remove_file(store.supervision_dir_for(org.id).join("root.pem")).unwrap();
        assert!(
            store.get(org.id).is_err(),
            "precondition: a missing cert file makes the org unloadable"
        );

        assert_eq!(
            run_init(&args, None),
            ExitCode::SUCCESS,
            "init must repair a chain that no longer validates"
        );
        let chain = store
            .get(org.id)
            .expect("repaired org loads")
            .supervision_chain
            .expect("chain recorded");
        assert!(chain.root_path.exists());
        assert!(chain.intermediate_key_path.exists());
    }

    /// The reference documents three `enroll run` flags as accepted-and-ignored
    /// (there is no switch behind them in the orchestrator). They must stay in
    /// the table: rejecting a flag the docs promise to accept breaks exactly
    /// the scripts the docs are written for. `--fail-on-mdm-error` is no longer
    /// a no-op but must stay in the table just the same.
    #[test]
    fn documented_no_op_flags_stay_accepted() {
        let run_flags = known_flags("run").expect("run has a table");
        for flag in ["--mdm-only", "--no-verify", "--yes", "--fail-on-mdm-error"] {
            assert!(
                run_flags.contains(&flag),
                "{flag} is documented as accepted; the table must list it"
            );
        }
        // `init` honours this one as a cap on the single cert (see
        // `run_init`), so it stays in the table — now because dropping
        // it would rotate the chain at the wrong lifetime.
        assert!(known_flags("init")
            .expect("init has a table")
            .contains(&"--intermediate-validity-years"));
    }

    /// A typo in a secondary flag used to be invisible: `--key-typ` fell back
    /// to the rsa-2048 default and rotated the supervision chain.
    #[test]
    fn a_typo_in_a_secondary_flag_is_rejected() {
        let args: Vec<String> = [
            "--org",
            "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f",
            "--key-typ",
            "ecdsa-p256",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            crate::cli::unknown_flag(&args, known_flags("init").unwrap()),
            Some("--key-typ".to_string())
        );
    }
}
