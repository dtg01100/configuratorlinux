//! `configuratorlinux org <verb>` subcommands.
//!
//! Per `docs/specs/cli-reference.md §org`. Verbs:
//!   * `list`    -- print every org (text or JSON)
//!   * `create`  -- `--name <n> --mdm-url <u> [--notes <text>]` -> org JSON
//!   * `delete`  -- `<uuid> [--yes]`
//!   * `update`  -- `<uuid> [--name <n>] [--mdm-url <u>] [--skip-pane <p>]...`
//!     `[--skip-preset minimal|standard|all] [--no-skip-pane <p>]...`
//!   * `set-wifi` -- `<uuid> (--path <wifi.mobileconfig> | --ssid <s> (--password <p>
//!     | --password-stdin) [--encryption WPA|WPA2|WPA3|WEP|None])`
//!   * `clear-wifi` -- `<uuid>`
//!   * `import`  -- `--from <org.json> | --from-dir <backup-dir> [--yes]`
//!     adopt an org (or a whole backup) from another location
//!   * `export`  -- `<uuid> (--to <path.organization> | --stdout)` produce an
//!     Apple Configurator 2-compatible `.organization` file (or its bytes
//!     on stdout)
//!
//! Exit codes per the CLI reference: 0 success, 1 source not found,
//! 2 validation / unknown UUID, 5 disk error / cert chain error.

use crate::apple_organization_export::{
    export_organization, export_organization_bytes, ExportError,
};
use crate::cli::{first_positional, json_mode, parse_config_dir};
use crate::org::{Org, OrgError, OrgPatch};
use crate::org_store::OrgStore;
use crate::wifi::WifiConfig;
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;
use uuid::Uuid;

/// The usage line for one `org` verb, or the module usage when the verb is
/// unknown.
fn usage_for(verb: &str) -> String {
    let line = match verb {
        "list" => "org list [--json]",
        "create" => {
            "org create --name <n> --mdm-url <u> [--address <a>] [--phone <p>] [--email <e>] [--notes <text>] [--json]"
        }
        "delete" => "org delete <uuid> --yes [--json]",
        "update" => "org update <uuid> [--name <n>] [--mdm-url <u>] [--address <a>] [--phone <p>] [--email <e>] [--skip-pane <p>]… [--skip-preset minimal|standard|all] [--no-skip-pane <p>]… [--mdm-unremovable|--no-mdm-unremovable] [--json]",
        "set-wifi" => "org set-wifi <uuid> --path <wifi.mobileconfig> [--json]  |  org set-wifi <uuid> --ssid <ssid> (--password <password> | --password-stdin) [--encryption WPA|WPA2|WPA3|WEP|None] [--json]",
        "clear-wifi" => "org clear-wifi <uuid> [--json]",
        "import" => {
            "org import (--from <org.json|.organization> | --from-dir <dir> | --from-ios-enroll [<dir>]) [--yes] [--json]"
        }
        "export" => "org export <uuid> (--to <path.organization> | --stdout) [--json]",
        _ => {
            return "usage: configuratorlinux org <list|create|delete|update|set-wifi|clear-wifi|import|export> [flags]"
                .to_string()
        }
    };
    format!("usage: configuratorlinux {line}")
}

/// The flags one `org` verb accepts, per `docs/specs/cli-reference.md §org`.
///
/// Checked before the verb runs so a typo cannot reach the store: `org
/// list --bogus` exited 0 having ignored the flag, and `org create --name
/// Acme --mdm-url … --adress "1 Main St"` created the org with the address
/// silently dropped — data loss that looked like success.
///
/// `--notes` is listed because the reference documents it as accepted for
/// CLI compatibility; `run_create` now says on stderr that it is not
/// persisted rather than dropping it in silence.
fn known_flags(verb: &str) -> Option<&'static [&'static str]> {
    Some(match verb {
        "list" => &["--json"],
        "create" => &[
            "--name",
            "--mdm-url",
            "--address",
            "--phone",
            "--email",
            "--notes",
            "--json",
        ],
        "delete" => &["--yes", "--json"],
        "update" => &[
            "--name",
            "--mdm-url",
            "--address",
            "--phone",
            "--email",
            "--skip-pane",
            "--skip-preset",
            "--no-skip-pane",
            "--mdm-unremovable",
            "--no-mdm-unremovable",
            "--json",
        ],
        "set-wifi" => &[
            "--path",
            "--ssid",
            "--password",
            "--password-stdin",
            "--encryption",
            "--json",
        ],
        "clear-wifi" => &["--json"],
        "import" => &[
            "--from",
            "--from-dir",
            "--from-ios-enroll",
            "--yes",
            "--json",
        ],
        "export" => &["--to", "--stdout", "--json"],
        _ => return None,
    })
}

/// Top-level dispatch from `main.rs`: `configuratorlinux org <verb> [...]`.
pub fn run(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let verb = args.first().map(String::as_str).unwrap_or("");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    // `-h` / `--help` prints usage and must not run the verb — there is no
    // clap parser to do this for us, and `org create --help` used to create
    // an org (it ignores unknown flags).
    if verb == "-h" || verb == "--help" || crate::cli::help_requested(&rest) {
        println!("{}", usage_for(verb));
        return ExitCode::SUCCESS;
    }
    // Flags are checked before dispatch for the same reason: an unknown one
    // must not reach a verb that writes. Only verbs with a table are
    // checked, so the unknown-verb usage path below is unchanged.
    if let Some(known) = known_flags(verb) {
        let name = format!("org {verb}");
        if crate::cli::reject_unknown_flags(&name, &rest, known, &usage_for(verb)) {
            return ExitCode::from(2);
        }
    }
    match verb {
        "list" => run_list(&rest, default_config_dir),
        "create" => run_create(&rest, default_config_dir),
        "delete" => run_delete(&rest, default_config_dir),
        "update" => run_update(&rest, default_config_dir),
        "set-wifi" => run_set_wifi(&rest, default_config_dir),
        "clear-wifi" => run_clear_wifi(&rest, default_config_dir),
        "import" => run_import(&rest, default_config_dir),
        "export" => run_export(&rest, default_config_dir),
        _ => {
            eprintln!(
                "usage: configuratorlinux org <list|create|delete|update|set-wifi|clear-wifi|import|export> [flags]"
            );
            eprintln!("       configuratorlinux org create --name <n> --mdm-url <u>");
            eprintln!("       configuratorlinux org delete <uuid> --yes");
            eprintln!("       configuratorlinux org set-wifi <uuid> --path <wifi.mobileconfig>");
            eprintln!("       configuratorlinux org clear-wifi <uuid>");
            eprintln!("       configuratorlinux org import --from <org.json> | --from-dir <dir>");
            eprintln!(
                "       configuratorlinux org export <uuid> (--to <path.organization> | --stdout)"
            );
            ExitCode::from(2)
        }
    }
}

fn resolve_store(args: &[String], default: Option<PathBuf>) -> Result<OrgStore, String> {
    let dir = match parse_config_dir(args)? {
        Some(p) => p,
        None => match default {
            Some(p) => p,
            None => return OrgStore::from_xdg().map_err(|e| e.to_string()),
        },
    };
    Ok(OrgStore::new(&dir))
}

// ────── list ──────

#[derive(Debug, Serialize)]
struct OrgRow {
    id: String,
    name: String,
    chain: String,
    mdm_url: String,
    /// Optional contact info; rendered into `--json` output when
    /// present, omitted when not. The CLI text table doesn't
    /// display these (they don't fit a fixed-width column) but
    /// shell pipelines can still pick them up via `--json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
}

impl OrgRow {
    fn from_org(o: &Org) -> Self {
        Self {
            id: o.id.hyphenated().to_string(),
            name: o.name.clone(),
            chain: if o.supervision_chain.is_some() {
                "ready".into()
            } else {
                "not-generated".into()
            },
            mdm_url: o.mdm_url.to_string(),
            address: o.address.clone(),
            phone: o.phone.clone(),
            email: o.email.clone(),
        }
    }
}

fn run_list(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let orgs = match store.list() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(5);
        }
    };

    if json_mode(args) {
        let rows: Vec<OrgRow> = orgs.iter().map(OrgRow::from_org).collect();
        match serde_json::to_string_pretty(&rows) {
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
        match render_org_list_text(&orgs) {
            Ok(s) => {
                print!("{s}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("render error: {e}");
                ExitCode::from(5)
            }
        }
    }
}

pub fn render_org_list_text(orgs: &[Org]) -> Result<String, OrgError> {
    let mut out = String::new();
    out.push_str(&format!(
        "{:<36}  {:<22}  {:<14}  {}\n",
        "UUID", "NAME", "CHAIN", "MDM URL"
    ));
    for o in orgs {
        let chain = if o.supervision_chain.is_some() {
            "ready"
        } else {
            "not-generated"
        };
        out.push_str(&format!(
            "{:<36}  {:<22}  {:<14}  {}\n",
            o.id.hyphenated(),
            truncate(&o.name, 22),
            chain,
            o.mdm_url,
        ));
    }
    Ok(out)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

// ────── create ──────

fn run_create(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let mut name: Option<String> = None;
    let mut mdm_url: Option<String> = None;
    let mut address: Option<String> = None;
    let mut phone: Option<String> = None;
    let mut email: Option<String> = None;
    let mut notes: Option<String> = None;
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        let flag = crate::cli::flag_name(a);
        let taken = match flag {
            "--name" => crate::cli::take_value(a, flag, &mut iter).map(|v| name = Some(v)),
            "--mdm-url" => crate::cli::take_value(a, flag, &mut iter).map(|v| mdm_url = Some(v)),
            "--address" => crate::cli::take_value(a, flag, &mut iter).map(|v| address = Some(v)),
            "--phone" => crate::cli::take_value(a, flag, &mut iter).map(|v| phone = Some(v)),
            "--email" => crate::cli::take_value(a, flag, &mut iter).map(|v| email = Some(v)),
            "--notes" => crate::cli::take_value(a, flag, &mut iter).map(|v| notes = Some(v)),
            _ => Ok(()),
        };
        if let Err(e) = taken {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("create"));
            return ExitCode::from(2);
        }
    }
    // Documented as accepted for CLI compatibility but not persisted: the
    // org JSON has no notes field. Saying so is the difference between a
    // dropped flag and a silent one — the operator otherwise believes the
    // text was stored.
    if notes.as_deref().is_some_and(|n| !n.is_empty()) {
        eprintln!("note: --notes is accepted for compatibility but not persisted (no org field)");
    }
    let name = match name {
        Some(n) if !n.is_empty() => n,
        _ => {
            eprintln!("error: --name <n> is required");
            return ExitCode::from(2);
        }
    };
    let mdm_url_raw = match mdm_url {
        Some(u) if !u.is_empty() => u,
        _ => {
            eprintln!("error: --mdm-url <u> is required");
            return ExitCode::from(2);
        }
    };
    let mdm_url = match url::Url::parse(&mdm_url_raw) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: invalid MDM URL {mdm_url_raw:?}: {e}");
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
    match store.create_with_contact(&name, &mdm_url, address, phone, email) {
        Ok(org) => {
            if json_mode(args) {
                let row = OrgRow::from_org(&org);
                println!("{}", serde_json::to_string_pretty(&row).unwrap());
            } else {
                println!("✓ created org {}", org.id.hyphenated());
                println!(
                    "Next: run `configuratorlinux enroll init --org {}`",
                    org.id.hyphenated()
                );
            }
            tracing::info!("org create: {} ({})", org.name, org.id.hyphenated());
            ExitCode::SUCCESS
        }
        Err(e) => {
            let code = match &e {
                OrgError::EmptyName
                | OrgError::InvalidMdmUrlScheme(_)
                | OrgError::NonUuidV4(_)
                | OrgError::Invalid(_)
                | OrgError::InvalidWifi(_) => 2,
                _ => 5,
            };
            eprintln!("error: {e}");
            ExitCode::from(code)
        }
    }
}

// ────── delete ──────

fn run_delete(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let uuid_str = match first_positional(args, &[]) {
        Some(s) => s,
        None => {
            eprintln!("usage: configuratorlinux org delete <uuid> [--yes]");
            return ExitCode::from(2);
        }
    };
    let id: Uuid = match Uuid::parse_str(&uuid_str) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: bad UUID {uuid_str:?}: {e}");
            return ExitCode::from(2);
        }
    };
    let yes = args.iter().any(|a| a == "--yes");
    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let org = match store.get(id) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    if !yes {
        eprintln!(
            "About to delete org {} ({}) and its supervision chain.",
            org.name,
            org.id.hyphenated()
        );
        eprintln!("Pass --yes to confirm.");
        return ExitCode::from(2);
    }
    match store.delete(id) {
        Ok(()) => {
            if json_mode(args) {
                println!("{{\"id\": \"{}\", \"deleted\": true}}", org.id.hyphenated());
            } else {
                println!("Deleting org {} ({})", org.name, org.id.hyphenated());
                println!("  ✓ removed org JSON");
                // Only claim the chain when the org actually had one and
                // the store removed it — the old code printed this
                // unconditionally over a private key that was still there.
                if org.supervision_chain.is_some() {
                    println!("  ✓ removed supervision chain");
                } else {
                    println!("  (no supervision chain to remove)");
                }
                println!("⚠ Devices supervised under this org are now orphaned.");
            }
            tracing::info!("org delete: {} ({})", org.name, org.id.hyphenated());
            ExitCode::SUCCESS
        }
        Err(e) => {
            // The store removes the chain before the JSON, so a failure
            // here means the org is still listed (and still retryable) —
            // say that instead of printing checkmarks.
            eprintln!("error: {e}");
            eprintln!("nothing was reported as removed; fix the cause and re-run");
            ExitCode::from(5)
        }
    }
}

// ────── update ──────

fn run_update(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    // Value-taking flags whose value must not be mistaken for the UUID.
    const VALUE_FLAGS: &[&str] = &[
        "--name",
        "--mdm-url",
        "--address",
        "--phone",
        "--email",
        "--skip-pane",
        "--skip-preset",
        "--no-skip-pane",
    ];
    let uuid_str = match first_positional(args, VALUE_FLAGS) {
        Some(s) => s,
        None => {
            eprintln!("usage: configuratorlinux org update <uuid> [flags]");
            return ExitCode::from(2);
        }
    };
    let id: Uuid = match Uuid::parse_str(&uuid_str) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: bad UUID {uuid_str:?}: {e}");
            return ExitCode::from(2);
        }
    };

    let mut patch = OrgPatch::default();
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        let flag = crate::cli::flag_name(a);
        let taken: Result<(), String> = match flag {
            "--name" => crate::cli::take_value(a, flag, &mut iter).map(|v| patch.name = Some(v)),
            "--mdm-url" => {
                crate::cli::take_value(a, flag, &mut iter).and_then(|v| match url::Url::parse(&v) {
                    Ok(u) => {
                        patch.mdm_url = Some(u);
                        Ok(())
                    }
                    Err(e) => Err(format!("invalid --mdm-url {v:?}: {e}")),
                })
            }
            "--address" | "--phone" | "--email" => {
                crate::cli::take_value(a, flag, &mut iter).map(|v| {
                    // The reference documents an empty string as "clear this
                    // field": that must reach the store as `Some(None)`, not
                    // be dropped like a typo. Before this arm existed the
                    // flags were in `known_flags` and the usage line but
                    // silently discarded.
                    let value = if v.is_empty() { None } else { Some(v) };
                    match flag {
                        "--address" => patch.address = Some(value),
                        "--phone" => patch.phone = Some(value),
                        _ => patch.email = Some(value),
                    }
                })
            }
            "--skip-pane" => crate::cli::take_value(a, flag, &mut iter).map(|v| {
                // Defer resolution against the current org until after we
                // re-load it (see below).
                patch.skip_setup_panes.get_or_insert_with(Vec::new).push(v);
            }),
            "--skip-preset" => crate::cli::take_value(a, flag, &mut iter).map(|v| {
                patch
                    .skip_setup_panes
                    .get_or_insert_with(Vec::new)
                    .push(format!("@{v}"));
            }),
            "--no-skip-pane" => crate::cli::take_value(a, flag, &mut iter).map(|v| {
                // Sentinel "-pane" encoding so we know to remove after
                // we read the current state.
                patch
                    .skip_setup_panes
                    .get_or_insert_with(Vec::new)
                    .push(format!("-{v}"));
            }),
            "--mdm-unremovable" => {
                patch.mdm_unremovable = Some(true);
                Ok(())
            }
            "--no-mdm-unremovable" => {
                patch.mdm_unremovable = Some(false);
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(e) = taken {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("update"));
            return ExitCode::from(2);
        }
    }

    // Resolve --skip-pane / --no-skip-pane against the current org.
    if let Some(mixed) = patch.skip_setup_panes.take() {
        let store = match resolve_store(args, default_config_dir.clone()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
        let current = match store.get(id) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("error: {e}");
                return ExitCode::from(2);
            }
        };
        let mut panes = current.skip_setup_panes.clone();
        for entry in mixed {
            if let Some(preset_name) = entry.strip_prefix('@') {
                let Some(preset) = crate::skip_setup::preset(preset_name) else {
                    eprintln!(
                        "error: unknown --skip-preset {preset_name:?} (use minimal, standard, or all)"
                    );
                    return ExitCode::from(2);
                };
                for pane in preset {
                    if !panes.iter().any(|p| p == pane) {
                        panes.push((*pane).to_string());
                    }
                }
            } else if let Some(removing) = entry.strip_prefix('-') {
                panes.retain(|p| p != removing);
            } else if !panes.contains(&entry) {
                panes.push(entry);
            }
        }
        if let Some(unknown) = panes
            .iter()
            .find(|pane| crate::skip_setup::map(pane).is_err())
        {
            eprintln!("error: unknown skip pane {unknown:?}");
            return ExitCode::from(2);
        }
        patch.skip_setup_panes = Some(panes);
    }

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    match store.update(id, patch) {
        Ok(org) => {
            if json_mode(args) {
                let row = OrgRow::from_org(&org);
                println!("{}", serde_json::to_string_pretty(&row).unwrap());
            } else {
                println!("✓ updated org {} ({})", org.name, org.id.hyphenated());
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            let code = match &e {
                OrgError::EmptyName
                | OrgError::InvalidMdmUrlScheme(_)
                | OrgError::NonUuidV4(_)
                | OrgError::Invalid(_)
                | OrgError::InvalidWifi(_) => 2,
                _ => 5,
            };
            eprintln!("error: {e}");
            ExitCode::from(code)
        }
    }
}

// ────── set-wifi / clear-wifi ──────

#[derive(Debug, Serialize)]
struct WifiRow {
    org_id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encryption: Option<String>,
    profile_bytes: usize,
}

fn wifi_row(org: &Org, config: &WifiConfig) -> Result<WifiRow, crate::wifi::WifiError> {
    Ok(WifiRow {
        org_id: org.id.hyphenated().to_string(),
        name: org.name.clone(),
        ssid: config.ssid.clone(),
        encryption: config.encryption.clone(),
        profile_bytes: config.profile_bytes()?.len(),
    })
}

fn parse_org_uuid(args: &[String], verb: &str, value_flags: &[&str]) -> Result<Uuid, ExitCode> {
    let Some(raw) = first_positional(args, value_flags) else {
        eprintln!("usage: configuratorlinux org {verb} <uuid> [flags]");
        return Err(ExitCode::from(2));
    };
    Uuid::parse_str(&raw).map_err(|error| {
        eprintln!("error: bad UUID {raw:?}: {error}");
        ExitCode::from(2)
    })
}

/// One password line for `--password-stdin`, minus the trailing newline/CR.
///
/// A password given as an argument is visible in `/proc/<pid>/cmdline` and
/// in shell history; this keeps it out of both. Only the line terminator
/// is stripped — spaces are part of the password.
fn read_password_line(mut reader: impl std::io::BufRead) -> std::io::Result<String> {
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn run_set_wifi(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let id = match parse_org_uuid(
        args,
        "set-wifi",
        &["--path", "--ssid", "--password", "--encryption"],
    ) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let mut path: Option<PathBuf> = None;
    let mut ssid: Option<String> = None;
    let mut password: Option<String> = None;
    let mut password_stdin = false;
    let mut encryption = "WPA".to_string();
    let mut encryption_explicit = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let flag = crate::cli::flag_name(arg);
        let taken: Result<(), String> = match flag {
            "--path" => {
                crate::cli::take_value(arg, flag, &mut iter).map(|v| path = Some(PathBuf::from(v)))
            }
            "--ssid" => crate::cli::take_value(arg, flag, &mut iter).map(|v| ssid = Some(v)),
            "--password" => {
                crate::cli::take_value(arg, flag, &mut iter).map(|v| password = Some(v))
            }
            "--password-stdin" => {
                password_stdin = true;
                Ok(())
            }
            "--encryption" => crate::cli::take_value(arg, flag, &mut iter).map(|v| {
                encryption = v;
                encryption_explicit = true;
            }),
            _ => Ok(()),
        };
        if let Err(e) = taken {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("set-wifi"));
            return ExitCode::from(2);
        }
    }
    if path.is_some() && ssid.is_some() {
        eprintln!("error: --path and --ssid are mutually exclusive");
        return ExitCode::from(2);
    }
    if path.is_some() {
        // The profile already carries its credentials; accepting these flags
        // silently made an operator think they had changed them.
        let mut ignored = Vec::new();
        if password.is_some() {
            ignored.push("--password");
        }
        if password_stdin {
            ignored.push("--password-stdin");
        }
        if encryption_explicit {
            ignored.push("--encryption");
        }
        if !ignored.is_empty() {
            eprintln!(
                "error: {} cannot be combined with --path (the profile already carries its credentials)",
                ignored.join(", ")
            );
            return ExitCode::from(2);
        }
    }
    if password.is_some() && password_stdin {
        eprintln!("error: --password and --password-stdin are mutually exclusive");
        return ExitCode::from(2);
    }
    let store = match resolve_store(args, default_config_dir) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let org = match store.get(id) {
        Ok(org) => org,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let config = match (path, ssid) {
        (Some(path), _) => {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) if !bytes.is_empty() => bytes,
                Ok(_) => {
                    eprintln!("error: Wi-Fi profile {} is empty", path.display());
                    return ExitCode::from(2);
                }
                Err(error) => {
                    eprintln!("error: cannot read {}: {error}", path.display());
                    return ExitCode::from(1);
                }
            };
            if plist::from_bytes::<plist::Value>(&bytes).is_ok()
                && !crate::wifi::is_managed_wifi_profile(&bytes)
            {
                eprintln!(
                    "error: {} is a plist but has no com.apple.wifi.managed payload",
                    path.display()
                );
                return ExitCode::from(2);
            }
            WifiConfig::from_profile_bytes(&bytes)
        }
        (None, Some(ssid)) => {
            let password = match (password, password_stdin) {
                (Some(password), false) => password,
                (None, true) => match read_password_line(std::io::stdin().lock()) {
                    Ok(password) => password,
                    Err(error) => {
                        eprintln!("error: cannot read --password-stdin: {error}");
                        return ExitCode::from(1);
                    }
                },
                // Both were passed (refused above) or neither was: fall
                // through to the "password required" validation.
                _ => String::new(),
            };
            match WifiConfig::from_credentials(&org.name, &ssid, &password, &encryption) {
                Ok(config) => config,
                Err(error) => {
                    eprintln!("error: {error}");
                    return ExitCode::from(2);
                }
            }
        }
        (None, None) => {
            eprintln!("usage: {}", usage_for("set-wifi"));
            return ExitCode::from(2);
        }
    };
    if let Err(error) = store.store_wifi(id, &config) {
        eprintln!("error: {error}");
        return ExitCode::from(5);
    }
    if json_mode(args) {
        match wifi_row(&org, &config) {
            Ok(row) => println!("{}", serde_json::to_string_pretty(&row).unwrap()),
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::from(5);
            }
        }
    } else {
        let label = config.display_name();
        let enc = config.encryption.as_deref().unwrap_or("unknown");
        println!("✓ Wi-Fi configured for {} (SSID: {label}, {enc})", org.name);
    }
    ExitCode::SUCCESS
}

fn run_clear_wifi(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let id = match parse_org_uuid(args, "clear-wifi", &[]) {
        Ok(id) => id,
        Err(code) => return code,
    };
    let store = match resolve_store(args, default_config_dir) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    let org = match store.get(id) {
        Ok(org) => org,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(2);
        }
    };
    match store.remove_wifi(id) {
        Ok(removed) => {
            if json_mode(args) {
                println!(
                    "{}",
                    serde_json::json!({
                        "org_id": org.id.hyphenated().to_string(),
                        "name": org.name,
                        "removed": removed,
                    })
                );
            } else if removed {
                println!("✓ Wi-Fi configuration removed from {}", org.name);
            } else {
                println!("— {} had no Wi-Fi configuration", org.name);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(5)
        }
    }
}

// ────── import ──────

/// What an import run brought in. `legacy` is populated only by the
/// `--from-ios-enroll` path, which reports per-directory results
/// (skips and failures) instead of stopping at the first problem.
struct ImportOutcome {
    orgs: Vec<Org>,
    legacy: Option<crate::apple_legacy_import::LegacyStoreImport>,
}

fn dispatch_import(
    store: &OrgStore,
    from: Option<&std::path::Path>,
    from_dir: Option<&std::path::Path>,
    from_ios_enroll: Option<&std::path::Path>,
    if_exists: crate::org_store::IfExists,
) -> Result<ImportOutcome, OrgError> {
    // Mutually-exclusive arm dispatch. The CLI parser has already
    // rejected any pair-combo, but we re-check here so the function
    // is safe to call directly from tests.
    let provided: Vec<&'static str> = [
        from.is_some().then_some("--from"),
        from_dir.is_some().then_some("--from-dir"),
        from_ios_enroll.is_some().then_some("--from-ios-enroll"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if provided.len() > 1 {
        return Err(OrgError::Invalid(format!(
            "{} are mutually exclusive",
            provided.join(" / ")
        )));
    }
    if let Some(p) = from {
        // Apple Configurator 2 `.organization` files use a separate
        // format from the canonical native Org JSON. Route on the
        // extension so the operator doesn't have to remember a
        // separate flag.
        let orgs = match p.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("organization") => store
                .import_from_apple_organization(p, if_exists)
                .map(|o| vec![o])?,
            _ => store.import_from_file(p, if_exists).map(|o| vec![o])?,
        };
        Ok(ImportOutcome { orgs, legacy: None })
    } else if let Some(d) = from_dir {
        Ok(ImportOutcome {
            orgs: store.import_from_dir(d, if_exists)?,
            legacy: None,
        })
    } else if let Some(p) = from_ios_enroll {
        let report = store.import_from_legacy_ios_enroll_any(p, if_exists)?;
        if report.is_empty() {
            return Err(OrgError::Invalid(format!(
                "no adoptable orgs in {} ({} skipped, {} failed)",
                p.display(),
                report.skipped.len(),
                report.failures.len()
            )));
        }
        Ok(ImportOutcome {
            orgs: report.imported.clone(),
            legacy: Some(report),
        })
    } else {
        Err(OrgError::Invalid(
            "one of --from / --from-dir / --from-ios-enroll is required".into(),
        ))
    }
}

/// Body shape used for both the single-file and directory import paths
/// when the caller asks for `--json` output.
#[derive(Debug, Serialize)]
struct ImportResult {
    imported: Vec<OrgRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overwritten: Vec<String>,
    count: usize,
    /// `true` when the source was an Apple `.organization` file.
    /// Informational; the canonical signal is the `format` field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    apple_organization: bool,
    /// `"native"` for the canonical Org JSON, `"apple-organization"`
    /// for an Apple Configurator 2 export, `"ios-enroll-legacy"` for
    /// a legacy `apple_device_cli/orgs/<name>/` directory.
    #[serde(default)]
    format: String,
    /// Legacy-store directories that were skipped because they carry
    /// no `org.json` (nothing to import — no name, no MDM URL).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<String>,
    /// Legacy-store directories that could not be adopted, with the
    /// reason. A batch import still succeeds when some orgs landed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    failed: Vec<ImportFailureRow>,
    /// Ids derived from the cert because the store recorded no
    /// identity for that org.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    derived_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ImportFailureRow {
    source: String,
    error: String,
}

fn run_import(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let mut from: Option<PathBuf> = None;
    let mut from_dir: Option<PathBuf> = None;
    // `Some(None)` means the flag was given without a value: use the
    // standard `apple_device_cli` store location.
    let mut from_ios_enroll: Option<Option<PathBuf>> = None;
    let mut yes = false;
    let mut iter = args.iter();
    while let Some(a) = iter.next() {
        let flag = crate::cli::flag_name(a);
        let taken: Result<(), String> = match flag {
            "--from" => {
                crate::cli::take_value(a, flag, &mut iter).map(|v| from = Some(PathBuf::from(v)))
            }
            "--from-dir" => crate::cli::take_value(a, flag, &mut iter)
                .map(|v| from_dir = Some(PathBuf::from(v))),
            "--from-ios-enroll" => {
                // Optional value: `--from-ios-enroll[=<dir>]`. A following
                // flag (or nothing) means "auto-detect the store".
                if let Some(rest) = a.strip_prefix("--from-ios-enroll=") {
                    from_ios_enroll = Some(Some(PathBuf::from(rest)));
                } else {
                    let next = iter.clone().next();
                    from_ios_enroll = match next {
                        Some(v) if !v.starts_with('-') => {
                            iter.next();
                            Some(Some(PathBuf::from(v)))
                        }
                        // Bare flag: auto-detect the ios-enroll store.
                        _ => Some(None),
                    };
                }
                Ok(())
            }
            "--yes" => {
                yes = true;
                Ok(())
            }
            _ => Ok(()),
        };
        if let Err(e) = taken {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("import"));
            return ExitCode::from(2);
        }
    }
    let provided = [
        from.is_some(),
        from_dir.is_some(),
        from_ios_enroll.is_some(),
    ]
    .iter()
    .filter(|x| **x)
    .count();
    if provided == 0 {
        eprintln!(
            "usage: configuratorlinux org import --from <org.json|.organization> | --from-dir <dir> | --from-ios-enroll [<legacy-org-dir|ios-enroll-store>] [--yes] [--json]"
        );
        return ExitCode::from(2);
    }
    if provided > 1 {
        eprintln!("error: --from, --from-dir, and --from-ios-enroll are mutually exclusive");
        return ExitCode::from(2);
    }

    // Resolve the bare `--from-ios-enroll` flag to the standard store.
    let from_ios_enroll: Option<PathBuf> = match from_ios_enroll {
        None => None,
        Some(Some(p)) => Some(p),
        Some(None) => match crate::apple_legacy_import::default_store_root() {
            Some(root) => {
                if !root.is_dir() {
                    eprintln!(
                        "error: no ios-enroll store at {} (pass a path with --from-ios-enroll <dir>)",
                        root.display()
                    );
                    return ExitCode::from(1);
                }
                Some(root)
            }
            None => {
                eprintln!(
                    "error: cannot resolve the ios-enroll store location; pass a path with --from-ios-enroll <dir>"
                );
                return ExitCode::from(2);
            }
        },
    };

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    // Snapshot the existing UUIDs so we can report which ones we
    // overwrote (without that, the operator has no audit trail for
    // the destructive branch).
    let existing: std::collections::HashSet<uuid::Uuid> = match store.list() {
        Ok(orgs) => orgs.into_iter().map(|o| o.id).collect(),
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(5);
        }
    };

    // The overwrite gate lives in the store and runs *before* the first
    // write: an import the operator has not confirmed must not have
    // already replaced the org it was told about. `--yes` is the whole
    // difference between the two policies.
    let if_exists = if yes {
        crate::org_store::IfExists::Replace
    } else {
        crate::org_store::IfExists::Refuse
    };

    let outcome = match dispatch_import(
        &store,
        from.as_deref(),
        from_dir.as_deref(),
        from_ios_enroll.as_deref(),
        if_exists,
    ) {
        Ok(v) => v,
        Err(OrgError::OverwriteRefused(ids)) => {
            eprintln!(
                "About to overwrite {} existing org(s): {}",
                ids.len(),
                ids.iter()
                    .map(|id| id.hyphenated().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            eprintln!("Pass --yes to confirm.");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(import_exit_code(&e));
        }
    };
    let imported: Vec<Org> = outcome.orgs;
    let was_apple = from
        .as_deref()
        .and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .map(|s| s.eq_ignore_ascii_case("organization"))
        .unwrap_or(false);
    let was_legacy_ios_enroll = from_ios_enroll.is_some();
    let format_label = if was_legacy_ios_enroll {
        "ios-enroll-legacy"
    } else if was_apple {
        "apple-organization"
    } else {
        "native"
    };

    // Which of the imported ids were already present — the audit trail
    // for the destructive branch. The gate itself already ran inside the
    // store, before anything was written.
    let overwrites: Vec<String> = imported
        .iter()
        .filter(|o| existing.contains(&o.id))
        .map(|o| o.id.hyphenated().to_string())
        .collect();

    let skipped: Vec<String> = outcome
        .legacy
        .as_ref()
        .map(|l| l.skipped.iter().map(|p| p.display().to_string()).collect())
        .unwrap_or_default();
    let failed: Vec<ImportFailureRow> = outcome
        .legacy
        .as_ref()
        .map(|l| {
            l.failures
                .iter()
                .map(|f| ImportFailureRow {
                    source: f.dir.display().to_string(),
                    error: f.message.clone(),
                })
                .collect()
        })
        .unwrap_or_default();
    let derived_ids: Vec<String> = outcome
        .legacy
        .as_ref()
        .map(|l| {
            l.derived
                .iter()
                .map(|id| id.hyphenated().to_string())
                .collect()
        })
        .unwrap_or_default();

    if json_mode(args) {
        let rows: Vec<OrgRow> = imported.iter().map(OrgRow::from_org).collect();
        let res = ImportResult {
            imported: rows,
            overwritten: overwrites,
            count: imported.len(),
            apple_organization: was_apple,
            format: format_label.into(),
            skipped,
            failed,
            derived_ids,
        };
        match serde_json::to_string_pretty(&res) {
            Ok(s) => {
                println!("{s}");
                // A batch import that adopted at least one org is a
                // success (exit 0); per-directory problems ride in
                // `failed` / `skipped` for the caller to inspect.
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("json error: {e}");
                ExitCode::from(5)
            }
        }
    } else {
        for o in &imported {
            if overwrites
                .iter()
                .any(|u| u == &o.id.hyphenated().to_string())
            {
                if was_legacy_ios_enroll {
                    println!(
                        "↻ overwrote org {} ({}) from legacy ios-enroll dir",
                        o.name,
                        o.id.hyphenated()
                    );
                } else if was_apple {
                    println!(
                        "↻ overwrote org {} ({}) from Apple .organization",
                        o.name,
                        o.id.hyphenated()
                    );
                } else {
                    println!("↻ overwrote org {} ({})", o.name, o.id.hyphenated());
                }
            } else {
                if was_legacy_ios_enroll {
                    println!(
                        "✓ imported org {} ({}) from legacy ios-enroll dir",
                        o.name,
                        o.id.hyphenated()
                    );
                } else if was_apple {
                    println!(
                        "✓ imported org {} ({}) from Apple .organization",
                        o.name,
                        o.id.hyphenated()
                    );
                } else {
                    println!("✓ imported org {} ({})", o.name, o.id.hyphenated());
                }
            }
        }
        // Skips and failures are reported on stderr so stdout stays a
        // clean list of what landed.
        for dir in &skipped {
            eprintln!("– skipped {dir} (no org.json: nothing to name or enroll against)");
        }
        for f in &failed {
            eprintln!("✗ failed {}: {}", f.source, f.error);
        }
        for id in &derived_ids {
            eprintln!(
                "note: org {id} had no recorded identity; its id was derived from the certificate"
            );
        }
        tracing::info!(
            "org import: {} imported, {} skipped, {} failed",
            imported.len(),
            skipped.len(),
            failed.len()
        );
        ExitCode::SUCCESS
    }
}

/// Map an `OrgError` to the CLI exit code matrix for the import command.
/// Kept separate from the other verbs because import introduces a
/// `SourceNotFound` variant that maps to exit 1.
fn import_exit_code(e: &OrgError) -> u8 {
    match e {
        OrgError::SourceNotFound(_) => 1,
        OrgError::Serde(_)
        | OrgError::EmptyName
        | OrgError::InvalidMdmUrlScheme(_)
        | OrgError::NonUuidV4(_)
        | OrgError::OverwriteRefused(_)
        | OrgError::InvalidMdmProfile(_)
        | OrgError::InvalidWifi(_)
        | OrgError::Invalid(_) => 2,
        OrgError::FingerprintMismatch { .. }
        | OrgError::CertFileUnreadable { .. }
        | OrgError::InvalidPem { .. } => 5,
        OrgError::Io(_) => 5,
    }
}

// ────── export ──────

/// JSON body shape for `org export --json`.
#[derive(Debug, Serialize)]
struct ExportOutputJson {
    exported: bool,
    uuid: String,
    path: String,
    size: u64,
    /// Always `"apple-organization"`. Forward-compatibility slot
    /// in case a future variant emits a different shape (e.g. an
    /// MDM-native JSON without the embedded PFX).
    format: String,
}

fn run_export(args: &[String], default_config_dir: Option<PathBuf>) -> ExitCode {
    let uuid_str = match first_positional(args, &["--to"]) {
        Some(s) => s,
        None => {
            eprintln!("usage: configuratorlinux org export <uuid> (--to <path.organization> | --stdout) [--json]");
            return ExitCode::from(2);
        }
    };
    let id: Uuid = match Uuid::parse_str(&uuid_str) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("error: bad UUID {uuid_str:?}: {e}");
            return ExitCode::from(2);
        }
    };
    let to = match crate::cli::find_value(args, "--to") {
        Ok(Some(v)) if !v.is_empty() => Some(PathBuf::from(v)),
        Ok(Some(_)) => {
            eprintln!("error: --to <path.organization> is required");
            return ExitCode::from(2);
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("error: {e}");
            eprintln!("{}", usage_for("export"));
            return ExitCode::from(2);
        }
    };
    let to_stdout = args.iter().any(|a| a == "--stdout");
    // Exactly one destination. Two would leave the bytes with nowhere
    // unambiguous to go; zero used to mean "create nothing, then complain
    // the flag was missing".
    match (to.is_some(), to_stdout) {
        (true, true) => {
            eprintln!("error: --to and --stdout are mutually exclusive");
            eprintln!("{}", usage_for("export"));
            return ExitCode::from(2);
        }
        (false, false) => {
            eprintln!("error: --to <path.organization> or --stdout is required");
            eprintln!("{}", usage_for("export"));
            return ExitCode::from(2);
        }
        _ => {}
    }
    // `--json` and `--stdout` both claim stdout: one document cannot be a
    // metadata object and a binary plist at the same time. Refused rather
    // than quietly picking a winner (same rule as `config log --follow
    // --json`).
    if to_stdout && json_mode(args) {
        eprintln!(
            "error: --stdout and --json are mutually exclusive: the .organization bytes and a \
             JSON document cannot share stdout (drop --json, or write a file with --to)"
        );
        return ExitCode::from(2);
    }

    let store = match resolve_store(args, default_config_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    // On Windows this used to trigger the lazy vendor download
    // on first PKCS#12 use; the pure-Rust PKCS#12 path
    // (apple_pkcs12_pure) makes that unnecessary, so the
    // OpensslRunner probe is gone.
    //
    // `--stdout` goes through `export_organization_bytes` — the same
    // builder `--to` writes from — so the two modes cannot drift in
    // content, and no file is created for a payload that embeds a
    // private key.
    if to_stdout {
        return match export_organization_bytes(id, &store) {
            Ok(file) => {
                use std::io::Write;
                let stdout = std::io::stdout();
                let mut lock = stdout.lock();
                let written = lock.write_all(&file.bytes).and_then(|()| lock.flush());
                if let Err(e) = written {
                    // A closed pipe (`… --stdout | head`) is the operator's
                    // business, not a corrupt export: report it on stderr and
                    // fail with the generic error rather than claiming the
                    // bytes were delivered.
                    eprintln!("error: writing the .organization bytes to stdout failed: {e}");
                    return ExitCode::from(1);
                }
                // stdout carries the payload, so the human summary goes
                // to stderr. That keeps `… --stdout > f.organization` a
                // clean binary file and still tells an interactive
                // operator what happened. The name rides along in the
                // built file, so no second store read is needed.
                eprintln!(
                    "✓ exported org {} ({}) to stdout ({} bytes, {} cert, {} key)",
                    file.org_name,
                    id.hyphenated(),
                    file.bytes.len(),
                    file.cert_count,
                    file.key_count,
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::from(export_exit_code(&e))
            }
        };
    }

    let to = to.expect("the destination checks above leave `--to` when stdout is off");
    match export_organization(id, &store, &to) {
        Ok(res) => {
            if json_mode(args) {
                let out = ExportOutputJson {
                    exported: true,
                    uuid: id.hyphenated().to_string(),
                    path: res.path.display().to_string(),
                    size: res.size_bytes,
                    format: "apple-organization".into(),
                };
                match serde_json::to_string_pretty(&out) {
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
                // `res.org_name` was loaded by the builder that just
                // wrote the file, so the summary needs no second store
                // read (and no guessing at a fallback name).
                println!(
                    "✓ exported org {} ({}) to {} ({} bytes, {} cert, {} key)",
                    res.org_name,
                    id.hyphenated(),
                    res.path.display(),
                    res.size_bytes,
                    res.cert_count,
                    res.key_count,
                );
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(export_exit_code(&e))
        }
    }
}

/// Map an [`ExportError`] onto the CLI exit code matrix.
///
/// By variant, never by matching the message: the previous version did
/// `e.to_string().contains("org lookup failed")`, so rewording one error
/// changed an unknown-UUID export from exit 2 to exit 5 with no test
/// failing.
fn export_exit_code(e: &ExportError) -> u8 {
    match e {
        ExportError::OrgNotFound(_) => 2,
        ExportError::ChainMissing { .. } | ExportError::Io(_) => 5,
        ExportError::Pkcs12(_) | ExportError::Readback(_) => 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, OrgStore) {
        let tmp = tempfile::tempdir().unwrap();
        let s = OrgStore::new(tmp.path());
        (tmp, s)
    }

    #[tokio::test]
    async fn list_text_includes_name_and_uuid() {
        let (_tmp, store) = store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let orgs = store.list().unwrap();
        let out = render_org_list_text(&orgs).unwrap();
        assert!(out.contains("Acme"));
        assert!(out.contains(&org.id.hyphenated().to_string()));
        assert!(out.contains("not-generated"));
    }

    #[tokio::test]
    async fn create_then_json_round_trips() {
        let (_tmp, store) = store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let orgs = store.list().unwrap();
        let rows: Vec<OrgRow> = orgs.iter().map(OrgRow::from_org).collect();
        let json = serde_json::to_string(&rows).unwrap();
        assert!(json.contains("Acme"));
        assert!(json.contains(&org.id.hyphenated().to_string()));
    }

    #[test]
    fn presets_contain_only_known_panes() {
        for name in ["minimal", "standard", "all"] {
            let preset = crate::skip_setup::preset(name).expect("known preset");
            assert!(!preset.is_empty());
            for pane in preset {
                assert!(
                    crate::skip_setup::map(pane).is_ok(),
                    "{name} preset contains unknown pane {pane:?}"
                );
            }
        }
        assert!(crate::skip_setup::preset("unknown").is_none());
    }

    #[tokio::test]
    async fn update_adds_and_removes_skip_panes() {
        let (_tmp, store) = store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let updated = store
            .update(
                org.id,
                OrgPatch {
                    skip_setup_panes: Some(vec!["appleid".into(), "tos".into()]),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(updated.skip_setup_panes.contains(&"appleid".to_string()));
        assert!(updated.skip_setup_panes.contains(&"tos".to_string()));

        let updated2 = store
            .update(
                org.id,
                OrgPatch {
                    skip_setup_panes: Some(
                        updated
                            .skip_setup_panes
                            .iter()
                            .filter(|p| *p != "tos")
                            .cloned()
                            .collect(),
                    ),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!updated2.skip_setup_panes.contains(&"tos".to_string()));
        assert!(updated2.skip_setup_panes.contains(&"appleid".to_string()));
    }

    #[test]
    fn password_stdin_reads_the_line_without_its_terminator() {
        use std::io::Cursor;
        let read = |bytes: &[u8]| read_password_line(Cursor::new(bytes.to_vec())).unwrap();
        assert_eq!(read(b"hunter2\n"), "hunter2");
        // A CRLF pipe (echo from a Windows script) must not leak the CR.
        assert_eq!(read(b"hunter2\r\n"), "hunter2");
        assert_eq!(read(b"hunter2"), "hunter2");
        // Interior spaces are part of the password; only the terminator goes.
        assert_eq!(read(b"two words \n"), "two words ");
        assert_eq!(read(b"\n"), "");
    }

    #[test]
    fn password_and_password_stdin_are_mutually_exclusive() {
        let id = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";
        let args: Vec<String> = [
            id,
            "--ssid",
            "Acme",
            "--password",
            "one",
            "--password-stdin",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // Refused before the store is resolved, so no config dir is needed.
        assert_eq!(run_set_wifi(&args, None), ExitCode::from(2));
    }

    #[test]
    fn set_wifi_and_clear_wifi_round_trip_through_the_cli() {
        let (_tmp, store) = store();
        let org = store
            .create(
                "Acme",
                &url::Url::parse("https://mdm.acme.example.com/mdm").unwrap(),
            )
            .unwrap();
        let dir = store.config_dir().display().to_string();
        let id = org.id.hyphenated().to_string();
        let args = vec![
            id.clone(),
            "--config-dir".to_string(),
            dir.clone(),
            "--ssid".into(),
            "Acme-Corp".into(),
            "--password".into(),
            "secret".into(),
            "--encryption".into(),
            "WPA2".into(),
        ];
        assert_eq!(run_set_wifi(&args, None), ExitCode::SUCCESS);
        let wifi = store.load_wifi(org.id).unwrap().expect("wifi stored");
        assert_eq!(wifi.ssid.as_deref(), Some("Acme-Corp"));
        assert_eq!(wifi.encryption.as_deref(), Some("WPA2"));

        let clear = vec![id, "--config-dir".to_string(), dir];
        assert_eq!(run_clear_wifi(&clear, None), ExitCode::SUCCESS);
        assert!(store.load_wifi(org.id).unwrap().is_none());
    }

    #[test]
    fn import_exit_code_maps_error_variants() {
        // SourceNotFound → 1 (operator gave us a bad path)
        assert_eq!(
            import_exit_code(&OrgError::SourceNotFound(std::path::PathBuf::from("/x"))),
            1
        );
        // Validation / malformed JSON → 2
        assert_eq!(import_exit_code(&OrgError::EmptyName), 2);
        assert_eq!(
            import_exit_code(&OrgError::InvalidMdmUrlScheme("http".into())),
            2
        );
        assert_eq!(import_exit_code(&OrgError::NonUuidV4(uuid::Uuid::nil())), 2);
        assert_eq!(import_exit_code(&OrgError::Invalid("nope".into())), 2);
        // Serde errors carry the message through Display, but the
        // matching is variant-level so we have to use a JSON-shaped
        // input. Just assert the variant maps to 2 via a string
        // deserialization round-trip on a known-bad input.
        let bad: Result<Org, _> = serde_json::from_str("not json");
        if let Err(e) = bad {
            assert_eq!(import_exit_code(&OrgError::Serde(e)), 2);
        }
        // Chain errors → 5
        assert_eq!(
            import_exit_code(&OrgError::FingerprintMismatch {
                expected: "a".into(),
                actual: "b".into()
            }),
            5
        );
        assert_eq!(
            import_exit_code(&OrgError::InvalidPem {
                path: std::path::PathBuf::from("/x"),
                message: "bad".into()
            }),
            5
        );
        // IO → 5
        let io_err = std::io::Error::other("boom");
        assert_eq!(import_exit_code(&OrgError::Io(io_err)), 5);
        // An unconfirmed overwrite is an operator error → 2.
        assert_eq!(
            import_exit_code(&OrgError::OverwriteRefused(vec![uuid::Uuid::nil()])),
            2
        );
    }

    #[test]
    fn export_exit_code_maps_error_variants() {
        // By variant, never by message text: rewording an error must not
        // change a script's exit code.
        assert_eq!(
            export_exit_code(&ExportError::OrgNotFound(uuid::Uuid::nil())),
            2
        );
        assert_eq!(
            export_exit_code(&ExportError::ChainMissing {
                details: "no chain".into()
            }),
            5
        );
        assert_eq!(
            export_exit_code(&ExportError::Io(std::io::Error::other("disk"))),
            5
        );
        assert_eq!(export_exit_code(&ExportError::Pkcs12("bad".into())), 5);
        assert_eq!(export_exit_code(&ExportError::Readback("bad".into())), 5);
    }

    /// Write a chain-less org JSON under `<root>/orgs/`, the shape an
    /// `--from` import reads.
    fn write_org(root: &std::path::Path, id: uuid::Uuid, name: &str) -> std::path::PathBuf {
        let org = Org {
            id,
            name: name.into(),
            mdm_url: url::Url::parse("https://mdm.example.com/mdm").unwrap(),
            supervision_chain: None,
            skip_setup_panes: vec![],
            mdm_unremovable: false,
            address: None,
            phone: None,
            email: None,
            mdm_profile_base64: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        let path = root.join("orgs").join(format!("{id}.json"));
        org.save(&path).unwrap();
        path
    }

    #[test]
    fn an_unconfirmed_import_exits_2_and_leaves_the_org_alone() {
        // P0-1 at the CLI surface. The old code called `dispatch_import`
        // (which replaces the org and its chain) and only afterwards
        // compared against a snapshot and exited 2 "Pass --yes to
        // confirm" — having already overwritten what it refused.
        let dest = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap();
        write_org(dest.path(), id, "LIVE ORG");
        let src_json = write_org(source.path(), id, "FROM BACKUP");

        let code = run_import(
            &[
                "--from".into(),
                src_json.display().to_string(),
                "--config-dir".into(),
                dest.path().display().to_string(),
            ],
            None,
        );

        assert_eq!(code, ExitCode::from(2), "an unconfirmed overwrite exits 2");
        let store = OrgStore::new(dest.path());
        assert_eq!(
            store.get(id).unwrap().name,
            "LIVE ORG",
            "the refused import must not have overwritten the org"
        );
    }

    #[test]
    fn a_confirmed_import_replaces_the_org() {
        // The other half of the gate: `--yes` must still import, or the
        // fix would be a refusal rather than a confirmation.
        let dest = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::parse_str("7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f").unwrap();
        write_org(dest.path(), id, "LIVE ORG");
        let src_json = write_org(source.path(), id, "FROM BACKUP");

        let code = run_import(
            &[
                "--from".into(),
                src_json.display().to_string(),
                "--config-dir".into(),
                dest.path().display().to_string(),
                "--yes".into(),
            ],
            None,
        );

        assert_eq!(code, ExitCode::SUCCESS);
        let store = OrgStore::new(dest.path());
        assert_eq!(store.get(id).unwrap().name, "FROM BACKUP");
    }

    #[test]
    fn import_with_no_source_arg_returns_usage_error() {
        // No --from or --from-dir → exit 2 (user error).
        let code = run_import(&[], None);
        assert_eq!(code, ExitCode::from(2));
    }

    #[test]
    fn import_with_both_source_args_returns_error() {
        // --from and --from-dir are mutually exclusive → exit 2.
        let code = run_import(
            &[
                "--from".into(),
                "/tmp/a.json".into(),
                "--from-dir".into(),
                "/tmp/b".into(),
            ],
            None,
        );
        assert_eq!(code, ExitCode::from(2));
    }
}
